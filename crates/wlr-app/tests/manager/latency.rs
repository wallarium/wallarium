//! CPU-only request timing with the production intake and a fake worker.

use super::{
    control_tests::fake_engine,
    latency::{Outcome, ReplyDelivery},
    tests::Fixture,
    *,
};
use std::sync::Arc;
use wlr_control::{
    framing::{FrameReader, write_frame},
    protocol::{
        Applied, ClientFrame, ClientHello, DesiredConfig, ErrorBody, Event, ManagerSettings,
        OutputAssignments, OutputSet, Reply, Request, ServerFrame, TransactionPhase,
    },
};

fn queue_request(
    server: &mut Server,
    id: u64,
    request: Request,
    queued_for: Duration,
) -> (
    control::Dispatch,
    FrameReader<UnixStream>,
    wlr_platform::StopToken,
) {
    let stop = wlr_platform::StopToken::default();
    let clock = server.latency.clock.clone();
    let hub = match &server.hub {
        Some(hub) => Arc::clone(hub),
        None => Arc::new(control::Hub::new(control::initial_snapshot(server))),
    };
    let front = Arc::new(control::Front::new(
        hub,
        Box::new(|_| Ok(Vec::new())),
        crate::scene_admission::Launcher::absent(),
        stop.clone(),
        clock.clone(),
    ));
    let (sender, receiver) = mpsc::sync_channel(1);
    let queue = ControlSender {
        sender,
        waker: server.waker.clone(),
    };
    let receiver = ControlReceiver {
        receiver,
        max_wait: ControlQueue::MANAGER.max_wait,
        waker: server.waker.clone(),
        clock,
    };
    let (stream, peer) = UnixStream::pair().unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut peer = FrameReader::new(peer);
    front.admit(stream, &queue);
    write_frame(
        peer.get_mut(),
        &ClientFrame::Hello(ClientHello::new("latency-test")),
    )
    .unwrap();
    assert!(matches!(
        peer.read::<ServerFrame>().unwrap(),
        Some(ServerFrame::Hello(_))
    ));
    write_frame(peer.get_mut(), &ClientFrame::Request { id, request }).unwrap();
    let queued = receiver
        .receiver
        .recv_timeout(Duration::from_secs(5))
        .unwrap();
    server.latency.clock.advance(queued_for);
    let dispatch = receiver
        .admit(queued)
        .expect("manual time does not expire the request");
    (dispatch, peer, stop)
}

fn dispatch_offer(server: &mut Server, id: u64, request: Request, queued_for: Duration) -> u64 {
    let (dispatch, mut peer, stop) = queue_request(server, id, request, queued_for);
    // The test can send the accept ahead because it knows the next revision.
    let token = server.revision + 1;
    write_frame(peer.get_mut(), &ClientFrame::Accept { id, token }).unwrap();
    server.dispatch(dispatch, &stop);
    assert_offer(&mut peer, id, token);
    let revision = match peer.read::<ServerFrame>().unwrap() {
        Some(ServerFrame::Result {
            id: reply_id,
            reply: Reply::Accepted { revision, .. },
        }) => {
            assert_eq!(reply_id, id);
            revision
        }
        other => panic!("expected an accepted command, received {other:?}"),
    };
    server.run_accepted_work();
    revision
}

fn assert_offer(peer: &mut FrameReader<UnixStream>, id: u64, token: u64) {
    assert!(matches!(peer.read::<ServerFrame>().unwrap(),
        Some(ServerFrame::Offer { id: offered_id, offer }) if offered_id == id && offer.token == token));
}

fn dispatch_refusal(
    server: &mut Server,
    id: u64,
    request: Request,
    queued_for: Duration,
) -> ErrorBody {
    let (dispatch, mut peer, stop) = queue_request(server, id, request, queued_for);
    server.dispatch(dispatch, &stop);
    match peer.read::<ServerFrame>().unwrap() {
        Some(ServerFrame::Error {
            id: Some(reply_id),
            error,
        }) => {
            assert_eq!(reply_id, id);
            error
        }
        other => panic!("expected a refusal, received {other:?}"),
    }
}

const OUTPUT: &str = "LATENCY";

fn set_assignment(fixture: &Fixture) -> Request {
    let assignment = fixture.assignment(OUTPUT);
    Request::set_assignment(assignment.to_wire()).unwrap()
}

fn remove_assignment() -> Request {
    Request::RemoveAssignment {
        outputs: OutputSet::one(OUTPUT).unwrap(),
    }
}

#[test]
fn received_to_spawn_includes_queue_wait_and_durable_store() {
    let mut fixture = Fixture::new();
    fixture.server.engine = fake_engine(&fixture.root);
    fixture.server.latency.clock = latency::Clock::manual();
    fixture.server.test_delays.persist = Duration::from_millis(200);
    let request = set_assignment(&fixture);
    let revision = dispatch_offer(&mut fixture.server, 21, request, Duration::from_millis(300));

    let worker = &fixture.server.candidates[OUTPUT];
    let (pid, ticket) = (worker.owned.id(), worker.ticket);
    assert!(
        fixture.server.latency.emitted.is_empty(),
        "waits for the child"
    );
    super::tests::run_accepted(&mut fixture.server, remove_assignment()).unwrap();
    // The fake engine exits without retirement receipts.
    let _ = fixture.server.poll();
    let [trace] = fixture.server.latency.emitted.as_slice() else {
        panic!("expected one trace after stopping the child");
    };
    let [worker] = trace.workers.as_slice() else {
        panic!("expected one spawned worker");
    };
    assert_eq!(trace.request_id, 21);
    assert_eq!(trace.kind, "set-assignment");
    assert_eq!(trace.revision, Some(revision));
    assert_eq!(trace.outcome, Outcome::Error);
    assert_eq!(trace.received_ms, 0);
    assert_eq!(trace.dequeued, 300.0);
    assert!(trace.received_to_spawn_ms.unwrap() >= 500.0);
    assert_eq!(trace.received_to_spawn_ms, Some(worker.spawn_enter));
    assert!(trace.dequeued <= trace.accepted.unwrap());
    assert!(trace.accepted.unwrap() <= trace.intent_saved.unwrap());
    assert!(trace.intent_saved.unwrap() <= worker.spawn_enter);
    assert!(worker.spawn_enter <= worker.spawn_return);
    assert!(worker.spawn_return <= worker.hello.unwrap());
    assert_eq!(
        (worker.output.as_str(), worker.pid, worker.request),
        (OUTPUT, pid, ticket.request)
    );
    assert_eq!(
        worker.origin,
        latency::Origin::Launch,
        "no spare was waiting"
    );
    assert_eq!(worker.first_present, None);
}

#[test]
fn mutation_without_a_worker_emits_when_dispatch_returns() {
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment(OUTPUT);
    fixture.install(vec![assignment]);
    fixture.server.latency.clock = latency::Clock::manual();
    // Time spent on the latency clock cannot exhaust the real queue budget.
    let queued_for = ControlQueue::MANAGER.max_wait + Duration::from_secs(1);
    let revision = dispatch_offer(&mut fixture.server, 22, remove_assignment(), queued_for);
    let [trace] = fixture.server.latency.emitted.as_slice() else {
        panic!("expected one trace immediately after the reply");
    };
    assert_eq!(trace.request_id, 22);
    assert_eq!(trace.kind, "remove-assignment");
    assert_eq!(trace.revision, Some(revision));
    assert_eq!(trace.outcome, Outcome::Ok);
    assert!(trace.workers.is_empty());
    assert_eq!(trace.received_to_spawn_ms, None);
}

#[test]
fn worker_without_first_present_times_out_once() {
    let mut fixture = Fixture::new();
    fixture.server.engine = fake_engine(&fixture.root);
    fixture.server.latency.clock = latency::Clock::manual();
    let request = set_assignment(&fixture);
    dispatch_offer(&mut fixture.server, 23, request, Duration::from_millis(300));

    fixture
        .server
        .latency
        .clock
        .advance(Duration::from_millis(59_699));
    fixture.server.poll().unwrap();
    assert!(fixture.server.latency.emitted.is_empty());
    fixture
        .server
        .latency
        .clock
        .advance(Duration::from_millis(1));
    fixture.server.poll().unwrap();
    let [trace] = fixture.server.latency.emitted.as_slice() else {
        panic!("expected one trace at 60 seconds from intake");
    };
    assert_eq!(trace.request_id, 23);
    assert_eq!(trace.outcome, Outcome::Timeout);
    assert_eq!(trace.workers[0].first_present, None);
    fixture
        .server
        .latency
        .clock
        .advance(Duration::from_secs(60));
    fixture.server.poll().unwrap();
    assert_eq!(fixture.server.latency.emitted.len(), 1);
}

#[test]
fn client_gone_after_accept_keeps_transaction_outcome() {
    let mut fixture = Fixture::new();
    let desired = fixture.scene_assignment(OUTPUT);
    let request = Request::set_assignment(desired.to_wire()).unwrap();
    let server = &mut fixture.server;
    server.engine = fake_engine(&fixture.root);
    server.latency.clock = latency::Clock::manual();
    let persist = Duration::from_millis(17_700);
    server.test_delays.persist = persist;

    let id = 26;
    let token = server.revision + 1;
    let (dispatch, mut peer, stop) = queue_request(server, id, request, Duration::ZERO);
    write_frame(peer.get_mut(), &ClientFrame::Accept { id, token }).unwrap();
    server.test_delays.after_intent_saved = Some(Box::new(move || {
        assert_offer(&mut peer, id, token);
        drop(peer);
    }));

    server.dispatch(dispatch, &stop);
    assert_eq!(server.revision, token);
    assert_eq!(server.desired[OUTPUT], desired);
    assert!(server.latency.emitted.is_empty(), "waits for the child");
    server.test_delays.persist = Duration::ZERO;
    server.run_accepted_work();

    // The fake engine only handshakes. Feed its receive buffer the worker
    // receipts that advance the ordinary poll path through confirmation.
    let worker = server.candidates.get_mut(OUTPUT).unwrap();
    let request = worker.ticket.request;
    for event in [
        json!({"event":"configuring","request":request,"sequence":1}),
        json!({"event":"prepared","request":request,"sequence":1,"width":1,"height":1,"rgba_bytes":4}),
        json!({"event":"first-present-submitted","request":request,"sequence":1}),
        json!({"event":"first-present-submitted","request":request,"sequence":1,"confirmation":1}),
    ] {
        write_frame(&mut worker.input, &event).unwrap();
    }
    server.poll().unwrap();

    let [trace] = server.latency.emitted.as_slice() else {
        panic!("expected one trace after the first frame");
    };
    assert_eq!(trace.request_id, id);
    assert_eq!(trace.revision, Some(token));
    assert_eq!(trace.accepted, Some(0.0));
    assert_eq!(trace.outcome, Outcome::Ok);
    assert_eq!(trace.code, None);
    assert_eq!(trace.reply, Some(ReplyDelivery::Lost));
    let intent_saved = trace.intent_saved.unwrap();
    assert!(intent_saved >= persist.as_secs_f64() * 1000.0);
    let [worker] = trace.workers.as_slice() else {
        panic!("expected one spawned worker");
    };
    assert!(worker.ready.unwrap() >= intent_saved);
    assert!(worker.first_present.unwrap() >= worker.ready.unwrap());
    let transaction_events = |server: &Server| {
        server
            .events
            .iter()
            .filter(|event| matches!(event, Event::Transaction { output, .. } if output == OUTPUT))
            .cloned()
            .collect::<Vec<_>>()
    };
    let expected = [Event::Transaction {
        output: OUTPUT.into(),
        phase: TransactionPhase::Committed,
        revision: token,
        applied: Some(Applied::FirstFrame),
        code: None,
        message: None,
    }];
    assert_eq!(transaction_events(server), expected);
    server.poll().unwrap();
    assert_eq!(transaction_events(server), expected);
}

#[test]
fn stale_precondition_behind_slow_change_is_logged_as_conflict() {
    let mut fixture = Fixture::new();
    let base = fixture.scene_assignment(OUTPUT);
    let next = Assignment {
        output: OUTPUT.into(),
        ..fixture.scene_assignment("LATENCY-replacement")
    };
    let expected = base.to_wire();
    let based_on_original = |assignment: &Assignment| Request::SetAssignment {
        assignments: OutputAssignments::new(vec![assignment.to_wire()]).unwrap(),
        wallpapers: Default::default(),
        expected_assignment: Some(BTreeMap::from([(
            OUTPUT.to_owned(),
            Some(expected.clone()),
        )])),
    };
    let first = based_on_original(&next);
    let stale = based_on_original(&base);
    fixture.install(vec![base]);
    let server = &mut fixture.server;
    server.engine = fake_engine(&fixture.root);
    server.latency.clock = latency::Clock::manual();
    server.test_delays.persist = Duration::from_millis(17_700);
    let revision = dispatch_offer(server, 27, first, Duration::ZERO);
    assert_eq!(server.revision, revision);
    assert_eq!(server.desired[OUTPUT], next);

    let queued_for = Duration::from_millis(3425);
    let refusal = dispatch_refusal(server, 28, stale, queued_for);
    assert_eq!(refusal.code, ErrorCode::Conflict);
    assert_eq!(server.revision, revision);
    assert_eq!(server.desired[OUTPUT], next);

    let [trace] = server.latency.emitted.as_slice() else {
        panic!("expected one trace for the refused request");
    };
    assert_eq!(trace.request_id, 28);
    assert_eq!(trace.outcome, Outcome::Error);
    assert_eq!(trace.code, Some(ErrorCode::Conflict));
    assert_eq!(trace.revision, None);
    assert_eq!(trace.accepted, None);
    assert_eq!(trace.reply, Some(ReplyDelivery::Sent));
    assert_eq!(trace.dequeued, queued_for.as_secs_f64() * 1000.0);
}

#[test]
fn two_scene_outputs_reach_spawn_within_a_second_with_slow_analysis() {
    let mut fixture = Fixture::new();
    let first = fixture.scene_assignment(OUTPUT);
    fs::write(
        first.project.join("scene.json"),
        br#"{"general":{"orthogonalprojection":{"width":64,"height":64},"cameraparallax":true},"objects":[]}"#,
    )
    .unwrap();
    let mut second = first.clone();
    second.output = "LATENCY-2".into();
    let server = &mut fixture.server;
    server.engine = fake_engine(&fixture.root);
    // Exercise real Shared planning while launching only unfenced fake workers.
    server.test_shared_planning = true;
    let mut settings = server.desktop.manager();
    settings.shared_processes = false;
    server.desktop.set_manager(settings).unwrap();
    assert!(settings.pointer && first.pointer && second.pointer);
    for name in [&first.output, &second.output] {
        server.state.connection(name, true, Instant::now()).unwrap();
    }
    server.latency.clock = latency::Clock::manual();
    server.test_delays.pointer_analysis = Duration::from_millis(250);
    server.hub = Some(Arc::new(control::Hub::new(control::initial_snapshot(
        server,
    ))));

    // Enabling sharing routes the Apply through the topology commit. Parallax
    // keeps both outputs independent, so the fake engine starts twice.
    let request = Request::Apply {
        config: DesiredConfig {
            assignments: [&first, &second].map(Assignment::to_wire).into(),
            wallpapers: Default::default(),
            manager: Some(ManagerSettings::default()),
        },
        outputs: None,
    };
    dispatch_offer(server, 24, request, Duration::ZERO);
    assert!(server.candidates[&first.output].launched.pointer_enabled);
    assert!(server.candidates[&second.output].launched.pointer_enabled);
    // Both assignments use the same content key. The pre-offer plan fills
    // it once, and both launches and the reply status share that entry.
    assert_eq!(server.test_counts.pointer_analyses.get(), 1);

    server.latency.clock.advance(Duration::from_secs(60));
    server.poll().unwrap();
    let [trace] = server.latency.emitted.as_slice() else {
        panic!("expected one trace for the two worker launches");
    };
    assert_eq!(trace.request_id, 24);
    assert_eq!(trace.accepted, Some(250.0), "analysis precedes the offer");
    assert_eq!(trace.workers.len(), 2);
    assert!(trace.received_to_spawn_ms.unwrap() <= 1_000.0, "{trace:?}");
}

#[test]
fn cached_pointer_error_preserves_shared_refusal() {
    use super::topology::{ProjectFacts, TopologyFacts};
    use crate::{config::shared, project_selection};
    use wlr_control::protocol::SeparateReason;

    let fixture = Fixture::new();
    let assignment = fixture.scene_assignment(OUTPUT);
    fs::write(assignment.project.join("scene.json"), b"{}").unwrap();
    let source = project_selection::resolve_assignment(&assignment).unwrap();
    let direct = shared::shareable(&assignment, &source, true).unwrap_err();
    assert_eq!(direct.code, "unsupported-kind");
    assert!(direct.reason.starts_with("the scene cannot be read: "));

    let server = &fixture.server;
    assert_eq!(
        server.assignment_pointer_use(&assignment),
        crate::pointer_input::PointerUse::Exclusive
    );
    let facts = ProjectFacts::with_running(&server.groups).with_pointer_memo(server);
    assert_eq!(
        facts.shareable(&assignment, true),
        Err(SeparateReason::UnsupportedKind)
    );
    let cached = shared::shareable_with(&assignment, &source, true, || {
        server.pointer_analysis(&assignment, || panic!("expected a cached analysis error"))
    });
    assert_eq!(cached, Err(direct));
    assert_eq!(server.test_counts.pointer_analyses.get(), 1);
}

#[test]
fn one_status_build_per_reply() {
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment(OUTPUT);
    fixture.install(vec![assignment]);
    let server = &mut fixture.server;
    // Use the same Hub for intake and publishing, as in the dispatch loop.
    server.hub = Some(Arc::new(control::Hub::new(control::initial_snapshot(
        server,
    ))));
    server.test_counts.status_builds.set(0);
    let revision = dispatch_offer(server, 25, remove_assignment(), Duration::ZERO);
    assert_eq!(server.test_counts.status_builds.get(), 1);
    assert_eq!(server.hub.as_ref().unwrap().latest().1.revision, revision);
}
