//! Control server over a real Unix socket: the production accept thread,
//! intake, out-of-queue pool, snapshot hub and dispatch (`Server::dispatch`)
//! in front of a CPU-only `Server`. Clients are `wlr_control::client` or raw
//! frames. No GPU or compositor; display and admission workers are test doubles.

use super::control::{Front, Hub, Lister, MAX_SUBSCRIBERS, Publisher, WireCache};
use super::tests::{Fixture, memory_roots};
use super::*;
use std::{
    io::{BufRead, BufReader, Write as _},
    sync::{Arc, Barrier},
};
use wlr_control::{
    client::{Client, ClientError, ClientOptions, Exchange},
    protocol::{
        Assignment as WireAssignment, Capability, ClientFrame, ClientHello, Event, OutputInfo,
        Reply, Request, ServerFrame, Stage as WireStage, Status, Transform,
    },
};

struct Harness {
    socket: PathBuf,
    hub: Arc<Hub>,
    accept: Option<thread::JoinHandle<Result<()>>>,
    dispatch: Option<thread::JoinHandle<Server>>,
    wake: UnixListener,
    accept_stop: wlr_platform::StopToken,
    dispatch_stop: wlr_platform::StopToken,
    /// Every `poll` failure of the dispatch thread, in order (the real loop
    /// shows them as `last_error`).
    poll_errors: Arc<std::sync::Mutex<Vec<String>>>,
}

impl Harness {
    fn start(mut server: Server, socket: PathBuf, queue: ControlQueue, lister: Lister) -> Self {
        let listener = listener(&socket).unwrap();
        let wake = listener.try_clone().unwrap();
        let accept_stop = wlr_platform::StopToken::default();
        let hub = Arc::new(Hub::new(server.wire_status(&mut WireCache::default())));
        // As `serve`: mutating commands publish before they answer.
        server.hub = Some(Arc::clone(&hub));
        let front = Arc::new(Front::new(
            Arc::clone(&hub),
            lister,
            crate::scene_admission::Launcher::scripted(
                socket.parent().unwrap(),
                r#"echo '{"type":"supported"}'"#,
            ),
            accept_stop.clone(),
            server.latency.clock.clone(),
        ));
        let (accept, receiver) = queue
            .spawn(listener, accept_stop.clone(), front, server.waker.clone())
            .unwrap();
        let dispatch_stop = wlr_platform::StopToken::default();
        let stopped = dispatch_stop.clone();
        let mut publisher = Publisher::new(Arc::clone(&hub));
        let poll_errors = Arc::new(std::sync::Mutex::new(Vec::new()));
        let errors = Arc::clone(&poll_errors);
        let dispatch = thread::spawn(move || {
            let mut server = server;
            let stop = wlr_platform::StopToken::default();
            publisher.publish(&mut server);
            while !stopped.is_stopped() {
                if let Ok(Some(dispatch)) = receiver.next_control(Duration::from_millis(5)) {
                    server.dispatch(dispatch, &stop);
                }
                publisher.publish(&mut server);
                if let Err(error) = server.poll() {
                    errors
                        .lock()
                        .expect("poll error list lock")
                        .push(format!("{error:#}"));
                }
                publisher.publish(&mut server);
            }
            server
        });
        Self {
            socket,
            hub,
            accept: Some(accept),
            dispatch: Some(dispatch),
            wake,
            accept_stop,
            dispatch_stop,
            poll_errors,
        }
    }

    fn client(&self) -> Client {
        Client::new(&self.socket, ClientOptions::new("control-test"))
    }

    fn wait_for_output_launch(&self, name: &str) -> Arc<Status> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let (_, status) = self.hub.latest();
            if status
                .outputs
                .iter()
                .any(|output| output.name == name && output.generation.is_some())
            {
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "worker for {name} did not launch"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn finish(mut self) -> Server {
        self.shutdown().expect("dispatch thread returns the server")
    }

    fn shutdown(&mut self) -> Option<Server> {
        self.dispatch_stop.stop();
        self.accept_stop.stop();
        let _ = rustix::net::shutdown(&self.wake, rustix::net::Shutdown::Both);
        if let Some(accept) = self.accept.take() {
            let _ = accept.join();
        }
        self.dispatch
            .take()
            .map(|dispatch| dispatch.join().unwrap())
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        drop(self.shutdown());
    }
}

/// Moves the fixture's server into a harness; `restore` puts it back.
fn serve(fixture: &mut Fixture, queue: ControlQueue, lister: Lister) -> Harness {
    let spare = fixture.root.join(format!(
        "spare-{}",
        NEXT_SPARE.fetch_add(1, Ordering::Relaxed)
    ));
    let placeholder = Server::restore(
        Store::open(&spare).unwrap(),
        &spare,
        crate::desktop_id::DesktopId::for_test(1),
    )
    .unwrap();
    let server = std::mem::replace(&mut fixture.server, placeholder);
    Harness::start(server, fixture.root.join("control.sock"), queue, lister)
}

fn restore(fixture: &mut Fixture, harness: Harness) {
    fixture.server = harness.finish();
}

static NEXT_SPARE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
use std::sync::atomic::Ordering;

fn no_outputs() -> Lister {
    Box::new(|_| Ok(Vec::new()))
}

/// Raw control connection: write frames, read server frames line by line.
struct Raw {
    stream: UnixStream,
    reader: BufReader<UnixStream>,
}

impl Raw {
    fn connect(socket: &Path) -> Self {
        let stream = UnixStream::connect(socket).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let reader = BufReader::new(stream.try_clone().unwrap());
        Self { stream, reader }
    }
    fn hello(socket: &Path) -> Self {
        let mut raw = Self::connect(socket);
        raw.send(&ClientFrame::Hello(ClientHello::new("raw-test")));
        assert!(matches!(raw.frame(), Some(ServerFrame::Hello(_))));
        raw
    }
    fn core(socket: &Path) -> Self {
        let mut raw = Self::connect(socket);
        raw.send(&json!({"hello":{"core":1,"client":"stranger"}}));
        assert!(matches!(raw.frame(), Some(ServerFrame::Hello(_))));
        raw
    }
    fn send<T: serde::Serialize>(&mut self, value: &T) {
        let mut bytes = serde_json::to_vec(value).unwrap();
        bytes.push(b'\n');
        self.stream.write_all(&bytes).unwrap();
    }
    fn line(&mut self) -> Option<String> {
        let mut line = String::new();
        match self.reader.read_line(&mut line) {
            Ok(0) | Err(_) => None,
            Ok(_) => Some(line),
        }
    }
    /// The next frame as a program without our types reads it.
    fn json(&mut self) -> serde_json::Value {
        serde_json::from_str(&self.line().expect("a frame")).unwrap()
    }
    fn frame(&mut self) -> Option<ServerFrame> {
        self.line()
            .map(|line| serde_json::from_str(&line).unwrap_or_else(|e| panic!("{e}: {line}")))
    }
}

fn wire(assignment: &Assignment) -> WireAssignment {
    assignment.to_wire()
}

#[test]
fn handshake_announces_only_implemented_capabilities() {
    let mut fixture = Fixture::new();
    let harness = serve(&mut fixture, ControlQueue::MANAGER, no_outputs());
    let hello = harness.client().hello().unwrap();
    assert_eq!(hello.contract, wlr_control::protocol::Contract::Protocol(3));
    assert!(hello.server.starts_with("wallarium/"));
    for capability in [
        Capability::AssignmentPrecondition,
        Capability::Status,
        Capability::Subscribe,
        Capability::ListOutputs,
        Capability::Inspect,
        Capability::SetAssignment,
        Capability::RemoveAssignment,
        Capability::SetProperty,
        Capability::SelectPreset,
        Capability::ResetProperties,
        Capability::Settings,
        Capability::Fit,
        Capability::PlaybackRate,
        Capability::TransactionTerminal,
        Capability::WallpaperAudio,
    ] {
        assert!(hello.supports(&capability), "{capability}");
    }
    // The raw hello names the capability with its wire spelling.
    let announced = serde_json::to_value(&hello).unwrap().to_string();
    assert!(announced.contains("\"playback-rate\""), "{announced}");
    assert!(
        !hello.supports(&Capability::OutputEvents),
        "output-events must not be announced"
    );
    restore(&mut fixture, harness);
}

#[test]
fn unknown_protocol_version_is_refused_with_the_supported_range() {
    let mut fixture = Fixture::new();
    let harness = serve(&mut fixture, ControlQueue::MANAGER, no_outputs());
    // Decision `protocol/v2-without-groups`: a version 1 client (an older GUI
    // or tray) and a newer one are refused alike, nothing runs.
    for (version, message) in [
        (2, "protocol 2 is not supported"),
        (4, "protocol 4 is not supported"),
    ] {
        let mut raw = Raw::connect(&harness.socket);
        raw.send(&json!({"hello":{"protocol":version,"client":"other"}}));
        let line = raw.line().unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&line).unwrap(),
            json!({"error":{"code":"unsupported-protocol","message":message,
                "supported":{"min":3,"max":3}}})
        );
        assert!(raw.line().is_none(), "connection closes after the refusal");
    }
    // A malformed hello is invalid-request, an unknown field too.
    let mut raw = Raw::connect(&harness.socket);
    raw.send(&json!({"hello":{"protocol":2,"client":"x","extra":true}}));
    match raw.frame() {
        Some(ServerFrame::Error { id: None, error }) => {
            assert_eq!(error.code, ErrorCode::InvalidRequest);
        }
        other => panic!("{other:?}"),
    }
    restore(&mut fixture, harness);
}

/// A command sent before hello gets one refusal and never enters the queue.
#[test]
fn first_frame_without_hello_refuses_stop_and_closes() {
    use wlr_control::protocol::{PROTOCOL_VERSION, ProtocolRange};

    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("A");
    fixture.install(vec![assignment]);
    fixture.server.enabled.insert("A".to_owned());
    // Save the enabled output's runtime marker before the harness starts polling.
    fixture.server.persist(None, true).unwrap();
    let revision = fixture.server.revision;
    let before = fixture.server.store.read().unwrap();
    let harness = serve(&mut fixture, ControlQueue::MANAGER, no_outputs());

    for (line, code) in [
        (
            "{\"command\":\"stop\",\"output\":null}\n",
            ErrorCode::UnsupportedProtocol,
        ),
        (
            "{\"id\":1,\"request\":{\"type\":\"stop\"}}\n",
            ErrorCode::UnsupportedProtocol,
        ),
        ("{}\n", ErrorCode::UnsupportedProtocol),
        ("[1]\n", ErrorCode::InvalidRequest),
        ("{\n", ErrorCode::InvalidRequest),
    ] {
        let mut raw = Raw::connect(&harness.socket);
        raw.stream.write_all(line.as_bytes()).unwrap();
        let Some(ServerFrame::Error { id: None, error }) = raw.frame() else {
            panic!("expected a handshake refusal for {line:?}");
        };
        assert_eq!(error.code, code, "first frame {line:?}: {error:?}");
        if code == ErrorCode::UnsupportedProtocol {
            assert_eq!(
                error.supported,
                Some(ProtocolRange {
                    min: PROTOCOL_VERSION,
                    max: PROTOCOL_VERSION
                })
            );
        }
        let mut extra = String::new();
        assert_eq!(
            raw.reader
                .read_line(&mut extra)
                .expect("manager closed the connection"),
            0,
            "{extra}"
        );
    }

    restore(&mut fixture, harness);
    assert_eq!(
        fixture.server.revision, revision,
        "stop was never dispatched"
    );
    assert!(fixture.server.enabled.contains("A"), "A stays enabled");
    assert_eq!(fixture.server.store.read().unwrap(), before);
}

#[test]
fn status_is_served_from_the_snapshot_while_the_loop_waits_for_accept() {
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("A");
    fixture.install(vec![assignment]);
    let harness = serve(&mut fixture, ControlQueue::MANAGER, no_outputs());
    let client = harness.client();
    let Exchange::Offered(offer) = client
        .begin(Request::Stop {
            outputs: Some(one_output("A")),
        })
        .unwrap()
    else {
        panic!("stop is offer-based");
    };
    // The dispatch loop now waits up to 5 s for this accept.
    let began = Instant::now();
    let Reply::Status(status) = client.request(Request::Status {}).unwrap() else {
        panic!("status result");
    };
    assert!(
        began.elapsed() < Duration::from_secs(2),
        "status waited for the pending accept: {:?}",
        began.elapsed()
    );
    assert_eq!(status.revision, 1);
    assert_eq!(status.outputs[0].name, "A");
    assert!(!status.outputs[0].enabled && status.outputs[0].stage == WireStage::Stopped);
    // list-outputs is out of the queue too.
    let Reply::Outputs { outputs } = client.request(Request::ListOutputs {}).unwrap() else {
        panic!("outputs result");
    };
    assert!(outputs.is_empty());
    offer.decline();
    restore(&mut fixture, harness);
}

#[test]
fn offer_commits_only_on_one_matching_accept() {
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("A");
    fixture.install(vec![assignment]);
    let harness = serve(&mut fixture, ControlQueue::MANAGER, no_outputs());
    // Wrong token: not-accepted, nothing committed.
    let mut raw = Raw::hello(&harness.socket);
    raw.send(&json!({"id":5,"request":{"type":"pause","outputs":["A"]}}));
    assert!(matches!(
        raw.frame(),
        Some(ServerFrame::Result { id: 5, .. })
    ));
    let mut raw = Raw::hello(&harness.socket);
    raw.send(&json!({"id":6,"request":{"type":"stop","outputs":["A"]}}));
    let Some(ServerFrame::Offer { id: 6, offer }) = raw.frame() else {
        panic!("offer");
    };
    assert_eq!(offer.token, 2);
    raw.send(&json!({"id":6,"accept":offer.token + 1}));
    match raw.frame() {
        Some(ServerFrame::Error { id: Some(6), error }) => {
            assert_eq!(error.code, ErrorCode::NotAccepted);
        }
        other => panic!("{other:?}"),
    }
    let Reply::Status(status) = harness.client().request(Request::Status {}).unwrap() else {
        panic!();
    };
    assert_eq!(status.revision, 1, "refused accept changed nothing");
    // Matching accept commits once; a second accept is not read.
    let mut raw = Raw::hello(&harness.socket);
    raw.send(&json!({"id":7,"request":{"type":"stop","outputs":["A"]}}));
    let Some(ServerFrame::Offer { id: 7, offer }) = raw.frame() else {
        panic!("offer");
    };
    raw.send(&json!({"id":7,"accept":offer.token}));
    match raw.frame() {
        Some(ServerFrame::Result {
            id: 7,
            reply: Reply::Accepted { revision, status },
        }) => {
            assert_eq!(revision, 2);
            assert!(!status.outputs[0].enabled);
        }
        other => panic!("{other:?}"),
    }
    let _ = raw.stream.write_all(b"{\"id\":7,\"accept\":2}\n");
    assert!(
        raw.line().is_none(),
        "the connection closes after the result"
    );
    let server = harness.finish();
    assert_eq!(server.revision, 2, "committed exactly once");
    fixture.server = server;
}

#[test]
fn queue_and_pool_refuse_busy_before_execution() {
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("A");
    fixture.install(vec![assignment]);
    let gate = Arc::new(Barrier::new(OUT_OF_QUEUE_PLUS_TEST));
    let lister_gate = Arc::clone(&gate);
    let lister: Lister = Box::new(move |_| {
        lister_gate.wait();
        Ok(Vec::new())
    });
    let queue = ControlQueue {
        capacity: 1,
        max_wait: Duration::from_secs(60),
    };
    let harness = serve(&mut fixture, queue, lister);
    // Dispatch is held by an offer; one more mutating request fills the queue.
    let mut held = Raw::hello(&harness.socket);
    held.send(&json!({"id":1,"request":{"type":"stop","outputs":["A"]}}));
    assert!(matches!(held.frame(), Some(ServerFrame::Offer { .. })));
    let mut queued = Raw::hello(&harness.socket);
    queued.send(&json!({"id":2,"request":{"type":"resume"}}));
    thread::sleep(Duration::from_millis(100));
    let mut refused = Raw::hello(&harness.socket);
    refused.send(&json!({"id":3,"request":{"type":"resume"}}));
    match refused.frame() {
        Some(ServerFrame::Error { id: Some(3), error }) => {
            assert_eq!(error.code, ErrorCode::Busy);
            assert_eq!(error.retry, Some(true));
        }
        other => panic!("{other:?}"),
    }
    // Four out-of-queue requests occupy the pool; the fifth is busy.
    let mut listing: Vec<_> = (0..control::OUT_OF_QUEUE)
        .map(|index| {
            let mut raw = Raw::hello(&harness.socket);
            raw.send(&json!({"id":10 + index,"request":{"type":"list-outputs"}}));
            raw
        })
        .collect();
    thread::sleep(Duration::from_millis(100));
    let mut fifth = Raw::hello(&harness.socket);
    fifth.send(&json!({"id":20,"request":{"type":"status"}}));
    match fifth.frame() {
        Some(ServerFrame::Error {
            id: Some(20),
            error,
        }) => {
            assert_eq!(error.code, ErrorCode::Busy);
        }
        other => panic!("{other:?}"),
    }
    gate.wait();
    for raw in &mut listing {
        assert!(matches!(raw.frame(), Some(ServerFrame::Result { .. })));
    }
    held.send(&json!({"id":1,"accept":2}));
    assert!(matches!(
        held.frame(),
        Some(ServerFrame::Result { id: 1, .. })
    ));
    assert!(matches!(
        queued.frame(),
        Some(ServerFrame::Result { id: 2, .. })
    ));
    restore(&mut fixture, harness);
}
const OUT_OF_QUEUE_PLUS_TEST: usize = control::OUT_OF_QUEUE + 1;

/// A fake engine like [`fake_engine`] that also saves the bootstrap message
/// the manager sends it to `bootstrap-<pid>.json` in `root`.
pub(super) fn recording_engine(root: &Path) -> File {
    let path = root.join("recording-engine");
    fs::write(
        &path,
        format!(
            "#!/usr/bin/python3\n\
             import json, os, socket, sys\n\
             args = sys.argv[1:]\n\
             path = args[args.index('--connect') + 1]\n\
             token = args[args.index('--token') + 1]\n\
             s = socket.socket(socket.AF_UNIX)\n\
             s.connect(path)\n\
             s.sendall((json.dumps({{'token': token, 'pid': os.getpid()}}) + '\\n').encode())\n\
             f = s.makefile('rb')\n\
             first = f.readline()\n\
             out = os.path.join({root:?}, 'bootstrap-%d.json' % os.getpid())\n\
             open(out + '.tmp', 'wb').write(first)\n\
             os.rename(out + '.tmp', out)\n\
             for line in f:\n\
             \x20   if b'\"stop\"' in line:\n\
             \x20       break\n",
            root = root.to_str().unwrap()
        ),
    )
    .unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    File::open(&path).unwrap()
}

/// A fake engine: performs the worker handshake, then idles until stopped.
pub(super) fn fake_engine(root: &Path) -> File {
    let path = root.join("fake-engine");
    fs::write(
        &path,
        "#!/usr/bin/python3\n\
         import json, os, socket, sys\n\
         args = sys.argv[1:]\n\
         path = args[args.index('--connect') + 1]\n\
         token = args[args.index('--token') + 1]\n\
         s = socket.socket(socket.AF_UNIX)\n\
         s.connect(path)\n\
         s.sendall((json.dumps({'token': token, 'pid': os.getpid()}) + '\\n').encode())\n\
         f = s.makefile('rb')\n\
         for line in f:\n\
         \x20   if b'\"stop\"' in line:\n\
         \x20       break\n",
    )
    .unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    File::open(&path).unwrap()
}

#[test]
fn set_and_remove_assignment_replace_and_forget_one_output() {
    let mut fixture = Fixture::new();
    let kept = fixture.assignment("KEEP");
    fixture.install(vec![kept.clone()]);
    fixture.server.engine = fake_engine(&fixture.root);
    let added = fixture.assignment("NEW");
    let harness = serve(&mut fixture, ControlQueue::MANAGER, no_outputs());
    let client = harness.client();
    // Invalid assignment: refused before the queue.
    let mut invalid = wire(&added);
    invalid.fps = Some(1000);
    match client.request(Request::set_assignment(invalid).unwrap()) {
        Err(ClientError::Refused(error)) => assert_eq!(error.code, ErrorCode::InvalidRequest),
        other => panic!("{other:?}"),
    }
    let Reply::Accepted { revision, status } = client
        .request(Request::set_assignment(wire(&added)).unwrap())
        .unwrap()
    else {
        panic!("accepted");
    };
    assert_eq!(revision, 2);
    let names: Vec<_> = status
        .outputs
        .iter()
        .map(|output| output.name.as_str())
        .collect();
    assert_eq!(
        names,
        ["KEEP", "NEW"],
        "set-assignment adds without touching others"
    );
    let new = &status.outputs[1];
    assert_eq!(new.desired.as_ref(), Some(&wire(&added)));
    assert!(new.enabled);
    let launched = harness.wait_for_output_launch("NEW");
    let new = launched.outputs.iter().find(|o| o.name == "NEW").unwrap();
    assert_eq!(new.stage, WireStage::WaitingForOutput);
    assert!(new.generation.is_some());
    // Unknown output.
    match client.request(Request::RemoveAssignment {
        outputs: one_output("GONE"),
    }) {
        Err(ClientError::FailedAfterAccept(error) | ClientError::Refused(error)) => {
            assert_eq!(error.code, ErrorCode::UnknownOutput)
        }
        other => panic!("{other:?}"),
    }
    let Reply::Accepted { revision, status } = client
        .request(Request::RemoveAssignment {
            outputs: one_output("NEW"),
        })
        .unwrap()
    else {
        panic!("accepted");
    };
    assert_eq!(revision, 3);
    let removed = status.outputs.iter().find(|output| output.name == "NEW");
    assert!(removed.is_none_or(|output| output.desired.is_none() && output.confirmed.is_none()));
    let kept_status = status
        .outputs
        .iter()
        .find(|output| output.name == "KEEP")
        .unwrap();
    assert_eq!(kept_status.desired.as_ref(), Some(&wire(&kept)));
    let server = harness.finish();
    let saved: Value = serde_json::from_slice(&server.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(saved["desired"]["assignments"].as_array().unwrap().len(), 1);
    assert_eq!(saved["desired"]["assignments"][0]["output"], "KEEP");
    fixture.server = server;
    // Let the stopped fake worker be reaped before the fixture cleans up.
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline
        && (!fixture.server.candidates.is_empty() || !fixture.server.active.is_empty())
    {
        let _ = fixture.server.poll();
        thread::sleep(Duration::from_millis(20));
    }
}

/// The desired assignment of `output` as a client reads it from status.
fn desired_of(client: &Client, output: &str) -> Option<WireAssignment> {
    let Reply::Status(status) = client.request(Request::Status {}).unwrap() else {
        panic!("status");
    };
    status
        .outputs
        .into_iter()
        .find(|status| status.name == output)
        .and_then(|status| status.desired)
}

/// A `set-assignment` with an optional precondition.
fn set_expecting(
    client: &Client,
    assignment: &WireAssignment,
    expected: Option<Option<&WireAssignment>>,
) -> Result<Reply, ClientError> {
    client.request(Request::SetAssignment {
        assignments: wlr_control::protocol::OutputAssignments::new(vec![assignment.clone()])
            .unwrap(),
        wallpapers: Default::default(),
        expected_assignment: expected.map(|expected| {
            std::collections::BTreeMap::from([(assignment.output.clone(), expected.cloned())])
        }),
    })
}

/// The `conflict` refusal and the current assignment it carries.
fn conflict(result: Result<Reply, ClientError>) -> Option<WireAssignment> {
    match result {
        Err(ClientError::Refused(error)) => {
            assert_eq!(error.code, ErrorCode::Conflict, "{error:?}");
            error.assignment.map(|assignment| *assignment)
        }
        other => panic!("expected conflict, got {other:?}"),
    }
}

/// `expected_assignment` guards a whole-assignment replacement (the GUI
/// saving volume) against a change of the same target made since the client
/// read status (decision `protocol/assignment-precondition`). It compares the target's
/// assignment, not the Store revision: a change of another output and the
/// first-frame write do not conflict; a CLI change of the same output does,
/// and the refusal carries the current assignment and changes nothing. Each
/// output is replaced at most once: a second replacement would wait for the
/// first one's frame (`pending-transaction`).
#[test]
fn set_assignment_expected_assignment_guards_against_a_lost_update() {
    use wlr_control::protocol::{OutputPower, PresentationMode};
    let mut fixture = Fixture::new();
    let gui_target = fixture.assignment("A");
    let other = fixture.assignment("B");
    let mut explicit_pointer = fixture.assignment("C");
    explicit_pointer.pointer = false;
    let divisor = wlr_platform::RefreshDivisor::new(3).unwrap();
    explicit_pointer.fps_mode = wlr_platform::FpsMode::RefreshDivisor(divisor);
    explicit_pointer.fps = divisor.producer_fps();
    explicit_pointer.dependencies = BTreeMap::from([
        ("111".to_owned(), PathBuf::from("/deps/first")),
        ("222".to_owned(), PathBuf::from("/deps/second")),
    ]);
    let kept = fixture.assignment("KEEP");
    fixture.install(vec![
        gui_target.clone(),
        other.clone(),
        explicit_pointer.clone(),
        kept.clone(),
    ]);
    fixture.server.engine = fake_engine(&fixture.root);
    let added = fixture.assignment("NEW");
    let harness = serve(&mut fixture, ControlQueue::MANAGER, no_outputs());
    let client = harness.client();
    assert!(
        client
            .hello()
            .unwrap()
            .supports(&Capability::AssignmentPrecondition)
    );
    // The GUI reads A.
    let base = desired_of(&client, "A").unwrap();
    assert_eq!(base, wire(&gui_target));
    // Another output changes meanwhile.
    let mut other_changed = wire(&other);
    other_changed.fps = Some(20);
    set_expecting(&client, &other_changed, None).unwrap();
    // The first frame of a wallpaper is confirmed: a Store write that leaves
    // desired as it is (the same `persist` as the confirmation in the loop).
    restore(&mut fixture, harness);
    let before = fixture.server.revision;
    let confirmed = Config {
        assignments: fixture.server.desired.values().cloned().collect(),
    };
    fixture.server.persist(Some(&confirmed), true).unwrap();
    assert!(fixture.server.revision > before, "the Store revision moved");
    fs::remove_file(fixture.root.join("control.sock")).unwrap();
    let harness = serve(&mut fixture, ControlQueue::MANAGER, no_outputs());
    let client = harness.client();
    // The GUI saves volume (here: fps) on its base: accepted. A default
    // written out explicitly compares equal to the omitted one, and one
    // omitted equals the one status writes out (`fps`, `audio`).
    let mut gui = base.clone();
    gui.fps = Some(45);
    assert_eq!(base.fps, Some(WireAssignment::DEFAULT_FPS));
    assert!(base.power.is_none());
    let mut explicit = base.clone();
    explicit.presentation_mode = Some(PresentationMode::Source);
    explicit.fps = None;
    explicit.power = Some(OutputPower {
        occluded: Some(OutputPower::DEFAULT_OCCLUDED),
        fullscreen: Some(OutputPower::DEFAULT_FULLSCREEN),
    });
    let Reply::Accepted { .. } = set_expecting(&client, &gui, Some(Some(&explicit))).unwrap()
    else {
        panic!("accepted");
    };
    assert_eq!(desired_of(&client, "A"), Some(gui));

    // The GUI reads KEEP, then the CLI changes KEEP (no precondition: as before).
    let gui_base = desired_of(&client, "KEEP").unwrap();
    let mut cli = gui_base.clone();
    cli.pointer = Some(false);
    set_expecting(&client, &cli, None).unwrap();
    let Reply::Status(status) = client.request(Request::Status {}).unwrap() else {
        panic!("status");
    };
    // The GUI saves on its stale base: refused with the CLI's version.
    let mut stale = gui_base.clone();
    stale.fps = Some(50);
    assert_eq!(
        conflict(set_expecting(&client, &stale, Some(Some(&gui_base)))),
        Some(cli.clone())
    );
    let Reply::Status(after) = client.request(Request::Status {}).unwrap() else {
        panic!("status");
    };
    assert_eq!(after.revision, status.revision, "a conflict saves nothing");
    assert_eq!(
        desired_of(&client, "KEEP"),
        Some(cli.clone()),
        "desired unchanged"
    );
    // Compare a current, explicit pointer opt-out in the precondition.
    let current = desired_of(&client, "C").unwrap();
    assert_eq!(current.pointer, Some(false));
    assert_eq!(current.dependencies.len(), 2);
    let mut changed = current.clone();
    changed.divisor = Some(2);
    // Any explicit fps is invalid alongside a refresh divisor, even the
    // default one: such an expectation never equals what the manager stored.
    let mut invalid = current.clone();
    invalid.fps = Some(WireAssignment::DEFAULT_FPS);
    assert_eq!(
        conflict(set_expecting(&client, &changed, Some(Some(&invalid)))),
        Some(current.clone())
    );
    // The same dependencies in another order are the same assignment.
    let mut reordered = current.clone();
    reordered.dependencies.reverse();
    assert_ne!(reordered.dependencies, current.dependencies);
    let Reply::Accepted { .. } = set_expecting(&client, &changed, Some(Some(&reordered))).unwrap()
    else {
        panic!("accepted");
    };

    // `null`: the client saw no assignment for NEW.
    let Reply::Accepted { .. } = set_expecting(&client, &wire(&added), Some(None)).unwrap() else {
        panic!("accepted");
    };
    assert_eq!(
        conflict(set_expecting(&client, &wire(&added), Some(None))),
        Some(wire(&added)),
        "NEW has an assignment now"
    );
    // An assignment expected where there is none.
    let mut absent = wire(&added);
    absent.output = "NONE".into();
    assert_eq!(
        conflict(set_expecting(&client, &absent, Some(Some(&absent)))),
        None
    );
    client.request(Request::Stop { outputs: None }).unwrap();
    fixture.server = harness.finish();
    // Let the stopped fake workers be reaped before the fixture cleans up.
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline
        && (!fixture.server.candidates.is_empty() || !fixture.server.active.is_empty())
    {
        let _ = fixture.server.poll();
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn subscription_streams_snapshot_changes_and_lagged() {
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("A");
    fixture.install(vec![assignment]);
    let harness = serve(&mut fixture, ControlQueue::MANAGER, no_outputs());
    let client = harness.client();
    let mut events = client.subscribe().unwrap();
    let Some(Ok(Event::Snapshot { seq, status })) = events.next() else {
        panic!("snapshot first");
    };
    assert!(!status.outputs[0].paused.manual);
    client
        .request(Request::Pause {
            outputs: Some(one_output("A")),
        })
        .unwrap();
    // Unrelated refreshes (diagnostics) may come first; the pause arrives as
    // a status-changed with a larger seq.
    let mut last = seq;
    let paused = (0..20).find_map(|_| match events.next() {
        Some(Ok(Event::StatusChanged { seq, status })) => {
            assert!(seq > last, "seq grows");
            last = seq;
            status.outputs[0].paused.manual.then_some(seq)
        }
        other => panic!("expected status-changed, got {other:?}"),
    });
    assert!(paused.is_some(), "status-changed after pause");
    // A subscriber that does not read: its socket fills, its buffer
    // overflows, and the manager keeps publishing without blocking.
    let mut slow = Raw::hello(&harness.socket);
    slow.send(&json!({"id":1,"request":{"type":"subscribe"}}));
    // Registered once its first snapshot arrived; from here it stops reading.
    let Some(ServerFrame::Event(Event::Snapshot { seq: first, .. })) = slow.frame() else {
        panic!("slow subscriber snapshot");
    };
    let (base, _) = harness.hub.latest();
    assert!(base >= first);
    let big = "x".repeat(64 * 1024);
    // The publisher never waits for a subscriber: if it did, this loop would
    // hang on the subscriber that does not read (caught by the nextest
    // timeout), so no wall-clock bound is needed here.
    for index in 0..64 {
        let mut status = Status::clone(&harness.hub.latest().1);
        status.diagnostics = Some(json!({"filler":big,"index":index}));
        assert!(harness.hub.publish(status));
    }
    let (end, _) = harness.hub.latest();
    assert!(end >= base + 64);
    // Read until the subscriber has caught up with the last publication. The
    // writer may notice `lagged` while the burst is still going on, so a
    // snapshot after `lagged` carries the latest status *at that moment*: it
    // only has to be newer than everything before it. The final state then
    // arrives as a later status-changed or snapshot. Waiting on that state,
    // not on timing, keeps the test independent of scheduling.
    let mut seen_lagged = false;
    let mut snapshot_after_lagged = false;
    let mut last_seq = first;
    while last_seq < end {
        match slow.frame() {
            Some(ServerFrame::Event(Event::Snapshot { seq, .. })) => {
                assert!(
                    seq > last_seq,
                    "a fresh snapshot is newer than all before it"
                );
                snapshot_after_lagged |= seen_lagged;
                last_seq = seq;
            }
            Some(ServerFrame::Event(Event::StatusChanged { seq, .. })) => {
                assert!(seq > last_seq, "sequence strictly grows");
                last_seq = seq;
            }
            Some(ServerFrame::Event(Event::Lagged {})) => seen_lagged = true,
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(last_seq, end, "the subscriber reaches the last publication");
    assert!(
        snapshot_after_lagged,
        "lagged is followed by a fresh snapshot"
    );
    assert!(seen_lagged, "overflow produced lagged");
    drop(events);
    restore(&mut fixture, harness);
}

/// The core has a version of its own and only its own requests; the status it
/// carries has the fields promised in `docs/user/control-socket.md`.
#[test]
fn the_core_is_spoken_beside_the_protocol() {
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("A");
    let project = assignment.project.clone();
    fixture.install(vec![assignment]);
    let harness = serve(&mut fixture, ControlQueue::MANAGER, no_outputs());

    let mut raw = Raw::connect(&harness.socket);
    raw.send(&json!({"hello":{"core":2,"client":"from-the-future"}}));
    let Some(ServerFrame::Error { error, .. }) = raw.frame() else {
        panic!("a refusal");
    };
    assert_eq!(error.code, ErrorCode::UnsupportedProtocol);
    assert_eq!(
        error.supported.map(|range| (range.min, range.max)),
        Some((1, 1))
    );

    let refusal = |mut raw: Raw, request: serde_json::Value| {
        raw.send(&json!({"id":1,"request":request}));
        raw.json()["error"]["code"].take()
    };
    let status = json!({"type":"status"});
    assert_eq!(refusal(Raw::core(&harness.socket), status), "not-supported");
    // Programs of one release do not learn of pictures: 0.1.0 refuses a hello
    // that announces what it does not know.
    let pictures = json!({"type":"subscribe","pictures":true});
    assert_eq!(
        refusal(Raw::hello(&harness.socket), pictures),
        "not-supported"
    );

    let mut follower = Raw::core(&harness.socket);
    follower.send(&json!({"id":1,"request":{"type":"subscribe"}}));
    let first = follower.json();
    assert_eq!(first["event"]["type"], "snapshot");
    assert_eq!(
        first["event"]["status"]["outputs"][0]["paused"]["manual"],
        false
    );

    // Nothing promised changes: no event. An event the core does not have
    // stays with the release. What comes next is the pause.
    let mut status = Status::clone(&harness.hub.latest().1);
    status.diagnostics = Some(json!({"measured":1}));
    assert!(harness.hub.publish(status));
    harness.hub.emit(Event::OutputsChanged {
        outputs: Vec::new(),
    });
    let mut raw = Raw::core(&harness.socket);
    raw.send(&json!({"id":1,"request":{"type":"pause","outputs":["A"]}}));
    let state = raw.json()["result"]["status"].take();
    let output = &state["outputs"][0];
    assert_eq!(output["name"], "A");
    assert_eq!(output["desired"], json!({"project":project}));
    assert_eq!(output["paused"], json!({"manual":true}));
    assert_eq!(
        state["wallpapers"][0]["audio"],
        json!({"volume":0,"mute":false})
    );
    let next = follower.json();
    assert_eq!(next["event"]["type"], "status-changed");
    assert_eq!(next["event"]["status"], state);

    // A saved change: offer, accept, result. Only the volume is named.
    let mut raw = Raw::core(&harness.socket);
    raw.send(
        &json!({"id":1,"request":{"type":"set-wallpaper-audio","wallpaper":project,
        "audio":{"volume":40}}}),
    );
    let offer = raw.json();
    raw.send(&json!({"id":1,"accept":offer["offer"]["token"]}));
    let state = raw.json()["result"]["status"].take();
    assert_eq!(
        state["wallpapers"][0]["audio"],
        json!({"volume":40,"mute":false})
    );
    drop(follower);
    restore(&mut fixture, harness);
}

/// The socket is a public contract: strangers that say nothing, read nothing or
/// send garbage lose their own connection. The manager serves the others and
/// their slots come back.
#[test]
fn strangers_on_the_socket_disturb_nobody() {
    let mut fixture = Fixture::new();
    let harness = serve(&mut fixture, ControlQueue::MANAGER, no_outputs());
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&harness.socket), 0o600);
    let client = harness.client();
    let answers = |what: &str| {
        assert!(
            matches!(client.request(Request::Status {}), Ok(Reply::Status(_))),
            "{what}"
        );
    };
    let subscribe = json!({"id":1,"request":{"type":"subscribe","pictures":true}});

    let silent: Vec<_> = (0..4).map(|_| Raw::connect(&harness.socket)).collect();
    answers("silent connections");
    for garbage in ["{}", "\u{1}\u{2}", "[1,2", "\"hello\""] {
        let mut raw = Raw::connect(&harness.socket);
        raw.stream
            .write_all(format!("{garbage}\n").as_bytes())
            .unwrap();
        while raw.line().is_some() {}
        answers(garbage);
    }
    // More subscribers than there are slots, one after another: each sends
    // something it must not, or just leaves.
    for index in 0..2 * MAX_SUBSCRIBERS {
        let mut raw = Raw::core(&harness.socket);
        raw.send(&subscribe);
        assert_eq!(raw.json()["event"]["type"], "snapshot", "{index}");
        if index % 2 == 0 {
            raw.send(&json!({"id":2,"request":{"type":"status"}}));
            while raw.line().is_some() {}
        }
        drop(raw);
        let deadline = Instant::now() + Duration::from_secs(5);
        while harness.hub.pictures_asked().is_some() {
            assert!(Instant::now() < deadline, "the slot is not freed");
            thread::sleep(Duration::from_millis(5));
        }
    }
    answers("after them all");
    drop(silent);
    restore(&mut fixture, harness);
}

#[test]
fn list_outputs_and_inspect_are_typed_results() {
    let mut fixture = Fixture::new();
    let lister: Lister = Box::new(|wait| {
        assert_eq!(wait, Duration::from_secs(2));
        Ok(vec![OutputInfo {
            name: "DP-1".into(),
            description: None,
            make: None,
            model: None,
            logical: None,
            physical: None,
            scale: 1.25,
            refresh_mhz: Some(143_998),
            transform: Transform::Normal,
        }])
    });
    let project = fixture.root.join("web-project");
    fs::create_dir(&project).unwrap();
    fs::write(
        project.join("project.json"),
        br#"{"type":"web","file":"index.html","title":"Page"}"#,
    )
    .unwrap();
    let harness = serve(&mut fixture, ControlQueue::MANAGER, lister);
    let client = harness.client();
    let Reply::Outputs { outputs } = client.request(Request::ListOutputs {}).unwrap() else {
        panic!();
    };
    assert_eq!(outputs[0].scale, 1.25);
    let Reply::Inspect(inspect) = client
        .request(Request::Inspect {
            project: Some(project.clone()),
            output: None,
            dependencies: Vec::new(),
            assets: None,
        })
        .unwrap()
    else {
        panic!();
    };
    assert_eq!(inspect.title.as_deref(), Some("Page"));
    match client.request(Request::Inspect {
        project: Some(fixture.root.join("missing")),
        output: None,
        dependencies: Vec::new(),
        assets: None,
    }) {
        Err(ClientError::Refused(error)) => assert_eq!(error.code, ErrorCode::PreflightFailed),
        other => panic!("{other:?}"),
    }
    restore(&mut fixture, harness);
}

#[test]
fn property_commands_on_a_group_target_are_invalid_requests() {
    let mut fixture = Fixture::new();
    let harness = serve(&mut fixture, ControlQueue::MANAGER, no_outputs());
    let mut raw = Raw::hello(&harness.socket);
    raw.send(
        &json!({"id":9,"request":{"type":"set-property","target":{"group":"desk"},
        "values":{"speed":{"type":"number","value":2}},"mode":"commit"}}),
    );
    match raw.frame() {
        Some(ServerFrame::Error { id: Some(9), error }) => {
            // the protocol has no group targets (decision `protocol/v2-without-groups`).
            assert_eq!(error.code, ErrorCode::InvalidRequest);
        }
        other => panic!("{other:?}"),
    }
    restore(&mut fixture, harness);
}

#[test]
fn apply_carries_power_policies_and_the_manager_section() {
    use crate::config::power::{Action, ManagerPower as StoredManagerPower};
    use wlr_control::client::Exchange;
    use wlr_control::protocol::{
        DesiredConfig, IdlePolicy, ManagerPower, ManagerSettings, OutputPower, PowerMode,
        PowerPolicy,
    };
    let idle = ManagerSettings {
        power: Some(ManagerPower {
            idle: Some(IdlePolicy {
                mode: PowerMode::Pause,
                fps: None,
                after_s: Some(900),
            }),
            locked: None,
            battery: None,
        }),
        shared_processes: None,
        pointer: None,
        audio: None,
        recent: None,
    };
    let stored_idle = StoredManagerPower {
        idle: Action::Pause,
        idle_after_s: 900,
        ..StoredManagerPower::default()
    };
    // One apply per fresh manager: `before` is its machine setting, `manager`
    // the section sent; returns the accepted status.
    let run = |before: StoredManagerPower, manager: Option<ManagerSettings>, accept: bool| {
        let mut fixture = Fixture::new();
        let assignment = fixture.assignment("A");
        fixture.install(vec![assignment.clone()]);
        fixture.server.engine = fake_engine(&fixture.root);
        fixture.server.desktop.set_manager(before).unwrap();
        let harness = serve(&mut fixture, ControlQueue::MANAGER, no_outputs());
        let client = harness.client();
        let mut powered = wire(&assignment);
        powered.power = Some(OutputPower {
            occluded: Some(PowerPolicy {
                mode: PowerMode::Off,
                fps: None,
            }),
            fullscreen: None,
        });
        let request = Request::Apply {
            config: DesiredConfig {
                assignments: vec![powered.clone()],
                wallpapers: Default::default(),
                manager,
            },
            outputs: None,
        };
        let Exchange::Offered(offer) = client.begin(request).unwrap() else {
            panic!("apply is offered");
        };
        let status = if accept {
            let Reply::Accepted { status, .. } = offer.accept().unwrap() else {
                panic!("accepted");
            };
            assert_eq!(
                status.outputs[0].desired.as_ref().unwrap().power,
                powered.power
            );
            status
        } else {
            offer.decline();
            let Reply::Status(status) = client.request(Request::Status {}).unwrap() else {
                panic!("status");
            };
            status
        };
        restore(&mut fixture, harness);
        (status, fixture.server.desktop.manager())
    };
    let defaults = Some(ManagerSettings {
        power: Some(ManagerPower::default()),
        shared_processes: None,
        pointer: None,
        audio: None,
        recent: None,
    });
    let (status, stored) = run(StoredManagerPower::default(), Some(idle.clone()), true);
    assert_eq!(Some(status.settings.clone()), Some(idle.clone()));
    assert_eq!(stored, stored_idle);
    // No display process presents on the output in this fixture: the power
    // effect is absent rather than a misleading `run`.
    assert_ne!(status.outputs[0].stage, WireStage::Active);
    assert_eq!(status.outputs[0].power, None);
    // A declined offer changes nothing, the machine settings included.
    let (status, stored) = run(StoredManagerPower::default(), Some(idle.clone()), false);
    assert_eq!(Some(status.settings.clone()), defaults);
    assert_eq!(stored, StoredManagerPower::default());
    // Without the section the machine settings stay as they are.
    let (_, stored) = run(stored_idle, None, true);
    assert_eq!(stored, stored_idle);
    // An explicit empty section resets them to the defaults.
    let (status, stored) = run(stored_idle, Some(ManagerSettings::default()), true);
    assert_eq!(Some(status.settings.clone()), defaults);
    assert_eq!(stored, StoredManagerPower::default());
}

#[path = "control_properties.rs"]
mod properties;

#[path = "control_shared.rs"]
mod shared;

#[path = "control_install.rs"]
mod install_flow;

#[path = "control_rate.rs"]
mod playback_rate;

#[test]
fn set_settings_commits_on_accept_without_assignments_or_a_transaction() {
    use crate::config::power::{Action, ManagerPower as StoredManagerPower};
    use wlr_control::protocol::{IdlePolicy, ManagerPower, ManagerSettings, PowerMode};
    let idle = ManagerSettings {
        power: Some(ManagerPower {
            idle: Some(IdlePolicy {
                mode: PowerMode::Pause,
                fps: None,
                after_s: Some(900),
            }),
            locked: None,
            battery: None,
        }),
        shared_processes: None,
        pointer: None,
        audio: None,
        recent: None,
    };
    let stored_idle = StoredManagerPower {
        idle: Action::Pause,
        idle_after_s: 900,
        ..StoredManagerPower::default()
    };
    // Empty desired state: apply could not carry the section at all.
    let mut fixture = Fixture::new();
    let harness = serve(&mut fixture, ControlQueue::MANAGER, no_outputs());
    let client = harness.client();
    let Exchange::Offered(offer) = client
        .begin(Request::SetSettings {
            manager: idle.clone(),
        })
        .unwrap()
    else {
        panic!("set-settings is offered");
    };
    offer.decline();
    let Reply::Status(status) = client
        .request(Request::SetSettings {
            manager: idle.clone(),
        })
        .unwrap()
    else {
        panic!("status reply");
    };
    assert_eq!(Some(status.settings.clone()), Some(idle));
    restore(&mut fixture, harness);
    assert_eq!(fixture.server.desktop.manager(), stored_idle);
    let saved: Value =
        serde_json::from_slice(&fixture.server.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(saved["desired"]["manager"], stored_idle.value());

    // Next to a pending activation: no pending-transaction, no restart.
    let mut fixture = Fixture::new();
    fixture.server.engine = fake_engine(&fixture.root);
    let added = fixture.assignment("NEW");
    let harness = serve(&mut fixture, ControlQueue::MANAGER, no_outputs());
    let client = harness.client();
    let Reply::Accepted { .. } = client
        .request(Request::set_assignment(wire(&added)).unwrap())
        .unwrap()
    else {
        panic!("accepted");
    };
    let launched = harness.wait_for_output_launch("NEW");
    let generation = launched.outputs[0].generation;
    assert!(generation.is_some());
    let Reply::Status(status) = client
        .request(Request::SetSettings {
            manager: ManagerSettings::default(),
        })
        .unwrap()
    else {
        panic!("status reply");
    };
    assert_eq!(status.outputs[0].generation, generation, "worker kept");
    assert_ne!(status.outputs[0].stage, WireStage::Stopped);
    // Invalid settings are refused before the offer.
    let mut raw = Raw::hello(&harness.socket);
    raw.send(&json!({"id":5,"request":{"type":"set-settings",
        "manager":{"power":{"idle":{"mode":"pause","after_s":0}}}}}));
    match raw.frame() {
        Some(ServerFrame::Error { id: Some(5), error }) => {
            assert_eq!(error.code, ErrorCode::InvalidRequest, "{}", error.message);
        }
        other => panic!("{other:?}"),
    }
    client.request(Request::Stop { outputs: None }).unwrap();
    fixture.server = harness.finish();
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline
        && (!fixture.server.candidates.is_empty() || !fixture.server.active.is_empty())
    {
        let _ = fixture.server.poll();
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn automute_survives_status_edits_and_store_reopen() {
    use super::tests::run_accepted;
    use wlr_control::protocol::{ManagerAudio, ManagerSettings};

    let mut fixture = Fixture::new();
    fixture
        .server
        .configure_desktop(desktop_policy::Mode::Off)
        .unwrap();
    let set_settings = |server: &mut Server, manager| {
        let ServerFrame::Result {
            reply: Reply::Status(status),
            ..
        } = run_accepted(server, Request::SetSettings { manager }).unwrap()
        else {
            panic!("set-settings returns status");
        };
        status.settings
    };
    let audio = Some(ManagerAudio {
        automute: Some(false),
    });
    let status = set_settings(
        &mut fixture.server,
        ManagerSettings {
            audio,
            ..ManagerSettings::default()
        },
    );
    assert_eq!(status.audio, audio);
    assert!(!fixture.server.desktop.manager().automute);
    let saved = fixture.server.store.read().unwrap().unwrap();
    let saved: Value = serde_json::from_slice(&saved).unwrap();
    assert_eq!(
        saved["desired"]["manager"],
        json!({"power":{},"audio":{"automute":false}})
    );

    // Send back the settings from status with only the Shared option edited.
    let status = set_settings(
        &mut fixture.server,
        ManagerSettings {
            shared_processes: Some(false),
            ..status
        },
    );
    assert_eq!(status.audio, audio);
    assert_eq!(status.shared_processes, Some(false));

    let directory = fixture.server.directory.clone();
    let spare = fixture.root.join("spare");
    fixture.server = Server::restore(
        Store::open(&spare).unwrap(),
        &spare,
        crate::desktop_id::DesktopId::for_test(1),
    )
    .unwrap();
    fixture.server = Server::restore(
        Store::reopen(&directory).unwrap(),
        &directory,
        crate::desktop_id::DesktopId::for_test(1),
    )
    .unwrap();
    fixture.server.memory_roots = memory_roots(&fixture.root);
    assert!(!fixture.server.desktop.manager().automute);
    assert_eq!(
        fixture
            .server
            .wire_status(&mut WireCache::default())
            .settings,
        status
    );
}

/// Quiesce refusals carry typed codes and leave the Store unchanged.
/// A peer that is not the attested service ExecStop (here: a Shared
/// manager without any service epoch, so no peer can be attested) is
/// `not-supported`; an unconfirmed earlier manager is `recovery-required`.
#[test]
fn quiesce_refusals_carry_codes_and_change_nothing() {
    // Shared: the requester cannot be the attested service ExecStop.
    let mut fixture = Fixture::new();
    let (a, b) = (fixture.assignment("A"), fixture.assignment("B"));
    fixture.install(vec![a, b]);
    let mut desired: Value = serde_json::from_slice(
        &Config {
            assignments: fixture.server.desired.values().cloned().collect(),
        }
        .encode()
        .unwrap(),
    )
    .unwrap();
    desired["groups"] = json!([{"id":"desk","members":["A","B"]}]);
    // Groups are the manager's plan, not saved intent (decision
    // `shared/auto-topology`): built the way the plan builds them.
    let shared = Config::parse_shared_v2(&serde_json::to_vec(&desired).unwrap()).unwrap();
    fixture.server.shared_desired = Some(shared);
    assert!(fixture.server.service_epoch.is_none());
    let before = fixture.server.store.read().unwrap();
    let harness = serve(&mut fixture, ControlQueue::MANAGER, no_outputs());
    match harness.client().begin(Request::Quiesce {}).unwrap_err() {
        ClientError::Refused(error) => {
            assert_eq!(error.code, ErrorCode::NotSupported, "{error:?}");
            assert_eq!(
                error.message,
                "Shared quiesce requires attested current service ExecStop"
            );
        }
        other => panic!("{other:?}"),
    }
    restore(&mut fixture, harness);
    assert!(fixture.server.quiesce.is_none());
    assert_eq!(fixture.server.store.read().unwrap(), before);

    // An output failure and a manager-wide diagnostic are eligible. A
    // generation released without proof of its end is recovery-required
    // before the offer.
    let mut fixture = Fixture::new();
    let a = fixture.assignment("A");
    fixture.install(vec![a]);
    fixture
        .server
        .test_stop(
            "A",
            wlr_control::protocol::ProblemCode::CleanupUnconfirmed,
            "earlier output failure",
        )
        .unwrap();
    fixture.server.last_error = Some(wlr_control::protocol::Problem::new(
        wlr_control::protocol::ProblemCode::DesktopPolicyFailed,
        "saving the desktop policy failed",
    ));
    assert!(fixture.server.quiesce_ready(false).unwrap().is_some());
    fixture.server.recovery.mark_shutdown_unclean();
    fixture.server.persist(None, false).unwrap();
    let before = fixture.server.store.read().unwrap();
    let harness = serve(&mut fixture, ControlQueue::MANAGER, no_outputs());
    match harness.client().begin(Request::Quiesce {}).unwrap_err() {
        ClientError::Refused(error) => {
            assert_eq!(error.code, ErrorCode::RecoveryRequired, "{error:?}");
            assert_eq!(error.message, "manager requires recovery before quiesce");
        }
        other => panic!("{other:?}"),
    }
    restore(&mut fixture, harness);
    assert!(fixture.server.quiesce.is_none());
    assert_eq!(fixture.server.store.read().unwrap(), before);
}

/// `fit` and `position`: every refusal is `invalid-request` before the offer,
/// and nothing is saved. Web takes only the default placement, also when a
/// set-assignment only changes the project and keeps the placement.
#[test]
fn placement_refusals_are_invalid_request_before_the_offer() {
    use wlr_control::protocol::{Fit, Position};
    let mut fixture = Fixture::new();
    let mut scene = fixture.assignment("A");
    scene.fit = Fit::Contain;
    fixture.install(vec![scene.clone()]);
    let web = fixture.root.join("web-project");
    fs::create_dir(&web).unwrap();
    fs::write(
        web.join("project.json"),
        br#"{"type":"web","file":"index.html","title":"Page"}"#,
    )
    .unwrap();
    let harness = serve(&mut fixture, ControlQueue::MANAGER, no_outputs());
    let client = harness.client();
    let refused = |assignment: WireAssignment, case: &str| match client
        .request(Request::set_assignment(assignment).unwrap())
    {
        Err(ClientError::Refused(error)) => {
            assert_eq!(
                error.code,
                ErrorCode::InvalidRequest,
                "{case}: {}",
                error.message
            );
            error.message
        }
        other => panic!("{case}: {other:?}"),
    };
    // Position with contain or stretch: the validator, not silently ignored.
    for fit in [Fit::Contain, Fit::Stretch] {
        let mut wire = wire(&scene);
        wire.fit = fit.clone();
        wire.position = Position::new(0.0, 0.0).unwrap();
        let message = refused(wire, fit.name());
        assert!(message.contains("only with fit"), "{message}");
    }
    // Outside 0..1: the frame itself is refused, never clamped.
    let mut raw = Raw::hello(&harness.socket);
    let mut outside = serde_json::to_value(wire(&scene)).unwrap();
    outside["position"] = json!([1.5, 0.5]);
    outside["fit"] = json!("cover");
    raw.send(&json!({"id":7,"request":{"type":"set-assignment","assignments":{"A":outside}}}));
    match raw.frame() {
        Some(ServerFrame::Error { id: Some(7), error }) => {
            assert_eq!(error.code, ErrorCode::InvalidRequest, "{}", error.message);
        }
        other => panic!("{other:?}"),
    }
    // A mode no inspect lists: refused, not read as the default. A refused
    // frame closes the connection, so a fresh one.
    let mut raw = Raw::hello(&harness.socket);
    let mut unknown = serde_json::to_value(wire(&scene)).unwrap();
    unknown["fit"] = json!("fill");
    raw.send(&json!({"id":8,"request":{"type":"set-assignment","assignments":{"A":unknown}}}));
    match raw.frame() {
        Some(ServerFrame::Error { id: Some(8), error }) => {
            assert_eq!(error.code, ErrorCode::InvalidRequest, "{}", error.message);
            assert!(
                error.message.contains("unknown variant"),
                "{}",
                error.message
            );
        }
        other => panic!("{other:?}"),
    }
    // Web with a placement other than the default, and a switch of the
    // project to Web that keeps the saved `contain`.
    for (fit, position) in [
        (Fit::Stretch, Position::CENTER),
        (Fit::Cover, Position::new(0.0, 1.0).unwrap()),
    ] {
        let mut wire = WireAssignment::new("B", &web);
        wire.fit = fit;
        wire.position = position;
        let message = refused(wire, "web");
        assert!(message.contains("web-unsupported"), "{message}");
    }
    let mut switched = wire(&scene);
    switched.project = web.clone();
    let message = refused(switched, "switch to web");
    assert!(message.contains("web-unsupported"), "{message}");
    let server = harness.finish();
    let saved: Value = serde_json::from_slice(&server.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(
        saved["desired"]["assignments"],
        json!([scene.value().unwrap()]),
        "nothing saved"
    );
    fixture.server = server;
}

/// The control request saves the desktop policy mode.
#[test]
fn desktop_policy_request_saves_the_mode() {
    let mut fixture = Fixture::new();
    let harness = serve(&mut fixture, ControlQueue::MANAGER, no_outputs());
    let reply = harness
        .client()
        .request(Request::DesktopPolicy {
            mode: wlr_control::protocol::DesktopMode::Auto,
        })
        .unwrap();
    match reply {
        Reply::Status(status) => assert_eq!(
            status.desktop_policy.mode,
            wlr_control::protocol::DesktopMode::Auto
        ),
        other => panic!("{other:?}"),
    }
    restore(&mut fixture, harness);
    assert_eq!(
        fixture.server.desktop.mode,
        super::desktop_policy::Mode::Auto
    );
}

/// `apply` takes only the current desired version; every older one
/// is `invalid-request` before anything is queued.
#[test]
fn apply_with_an_older_desired_version_is_invalid_request() {
    let mut fixture = Fixture::new();
    let harness = serve(&mut fixture, ControlQueue::MANAGER, no_outputs());
    for version in 1..wlr_control::protocol::DESIRED_VERSION {
        let mut raw = Raw::hello(&harness.socket);
        raw.send(
            &json!({"id":3,"request":{"type":"apply","config":{"version":version,
            "assignments":[{"output":"DP-1","project":"/w/aurora"}]}}}),
        );
        match raw.frame() {
            Some(ServerFrame::Error { error, .. }) => {
                assert_eq!(
                    error.code,
                    ErrorCode::InvalidRequest,
                    "{version}: {error:?}"
                );
            }
            other => panic!("version {version}: {other:?}"),
        }
    }
    restore(&mut fixture, harness);
}

/// A set of one output.
fn one_output(output: &str) -> wlr_control::protocol::OutputSet {
    wlr_control::protocol::OutputSet::one(output).expect("a valid output name")
}

/// Decision `protocol/v2-without-groups`: `forget-output` forgets a
/// disconnected monitor and ends its older debt with `superseded`. One
/// connected output in the set refuses the whole set with `output-connected`,
/// changing nothing (не запускался).
#[test]
fn forget_output_forgets_only_disconnected_monitors() {
    let mut fixture = Fixture::new();
    let kept = fixture.assignment("KEEP");
    fixture.install(vec![kept.clone()]);
    fixture.server.engine = fake_engine(&fixture.root);
    let gone = fixture.assignment("GONE");
    let harness = serve(&mut fixture, ControlQueue::MANAGER, no_outputs());
    let client = harness.client();
    let Reply::Accepted { revision, .. } = client
        .request(Request::set_assignment(wire(&gone)).unwrap())
        .unwrap()
    else {
        panic!("accepted");
    };
    let status = harness.wait_for_output_launch("GONE");
    let waiting = status.outputs.iter().find(|o| o.name == "GONE").unwrap();
    assert!(!waiting.connected, "it waits for its monitor");
    assert!(
        waiting.process.is_none(),
        "a disconnected output has no process"
    );
    let keep = status.outputs.iter().find(|o| o.name == "KEEP").unwrap();
    assert!(keep.connected);
    let mut events = Raw::hello(&harness.socket);
    events.send(&json!({"id":1,"request":{"type":"subscribe"}}));
    assert!(matches!(
        events.frame(),
        Some(ServerFrame::Event(Event::Snapshot { .. }))
    ));
    let forget = |outputs: &[&str]| Request::ForgetOutput {
        outputs: wlr_control::protocol::OutputSet::new(
            outputs.iter().map(|name| (*name).to_owned()).collect(),
        )
        .unwrap(),
    };
    match client.request(forget(&["GONE", "KEEP"])) {
        Err(ClientError::Refused(error)) => {
            assert_eq!(error.code, ErrorCode::OutputConnected, "{error:?}");
            assert!(error.message.contains("KEEP"), "{error:?}");
        }
        other => panic!("{other:?}"),
    }
    let Reply::Status(status) = client.request(Request::Status {}).unwrap() else {
        panic!("status");
    };
    assert_eq!(status.revision, revision, "nothing changed");
    for name in ["GONE", "KEEP"] {
        let output = status.outputs.iter().find(|o| o.name == name).unwrap();
        assert!(output.desired.is_some(), "{name} keeps its assignment");
    }
    let Reply::Accepted {
        revision: forgot,
        status,
    } = client.request(forget(&["GONE"])).unwrap()
    else {
        panic!("accepted");
    };
    assert_eq!(forgot, revision + 1);
    assert!(status.outputs.iter().all(|o| o.name != "GONE"), "forgotten");
    assert!(status.outputs.iter().any(|o| o.name == "KEEP"));
    let ended = std::iter::from_fn(|| events.frame())
        .take(8)
        .find_map(|frame| match frame {
            ServerFrame::Event(event)
                if matches!(&event, Event::Transaction { output, .. } if output == "GONE") =>
            {
                Some(event)
            }
            _ => None,
        });
    assert_eq!(
        ended,
        Some(Event::Transaction {
            output: "GONE".into(),
            phase: wlr_control::protocol::TransactionPhase::Failed,
            revision,
            message: Some(format!("superseded by a newer change (revision {forgot})")),
            code: Some(wlr_control::protocol::RejectedCode::Superseded),
            applied: None,
        })
    );
    // Review K0-4: the stopped worker is reaped without a poll failure. The
    // fake engine exits without a cleanup receipt, so its reap keeps the
    // record with `recovery_required` and the output shows up again.
    let deadline = Instant::now() + Duration::from_secs(20);
    let reappeared = loop {
        let Reply::Status(status) = client.request(Request::Status {}).unwrap() else {
            panic!("status");
        };
        if let Some(output) = status.outputs.into_iter().find(|o| o.name == "GONE") {
            break Some(output);
        }
        if !harness.poll_errors.lock().unwrap().is_empty() || Instant::now() > deadline {
            break None;
        }
        thread::sleep(Duration::from_millis(20));
    };
    // Nothing will prove that end. Forgetting it once more answers for it.
    client
        .request(forget(&["GONE"]))
        .expect("a process that did not end cleanly is no reason to refuse");
    let gone = loop {
        let Reply::Status(status) = client.request(Request::Status {}).unwrap() else {
            panic!("status");
        };
        if status.outputs.iter().all(|output| output.name != "GONE") {
            break true;
        }
        if Instant::now() > deadline {
            break false;
        }
        thread::sleep(Duration::from_millis(20));
    };
    let errors = Arc::clone(&harness.poll_errors);
    let server = harness.finish();
    assert_eq!(*errors.lock().unwrap(), Vec::<String>::new(), "poll failed");
    assert!(gone, "it is not told of any more");
    let reappeared = reappeared.expect("the unacknowledged cleanup is reported");
    assert_eq!(reappeared.stage, WireStage::RecoveryRequired);
    assert_eq!(reappeared.desired, None, "the assignment stays forgotten");
    assert!(!server.desired.contains_key("GONE"));
    assert!(server.rejections.owed("GONE").is_none());
    fixture.server = server;
}

/// `forget-output` keeps the offered revision in its reply and `superseded`
/// message even when the next poll can remove the output's state record
/// (decision `protocol/superseded-change-failed`). (не запускался)
#[test]
fn forget_output_replies_with_the_offered_revision_before_state_cleanup() {
    let mut fixture = Fixture::new();
    let output = "GONE";
    let gone = fixture.assignment(output);
    fixture.install(vec![gone]);
    let server = &mut fixture.server;
    server.seen_outputs.observe(&[], true);
    // An enabled assignment is still owed its first frame, with no process
    // holding the disconnected output: its pause outlasts the test.
    server.enabled.insert(output.into());
    server.test_failed(output, Instant::now() + Duration::from_secs(3600));
    let owed_revision = server.revision;
    server.owe_transactions(&[output.to_owned()].into());
    // Advance the revision and save the runtime marker before polling starts.
    server.persist(None, true).unwrap();

    let harness = serve(&mut fixture, ControlQueue::MANAGER, no_outputs());
    let mut events = Raw::hello(&harness.socket);
    events.send(&json!({"id":1,"request":{"type":"subscribe"}}));
    let Some(ServerFrame::Event(Event::Snapshot { status, .. })) = events.frame() else {
        panic!("subscription snapshot");
    };
    assert!(
        !status
            .outputs
            .iter()
            .find(|entry| entry.name == output)
            .unwrap()
            .connected
    );

    let mut raw = Raw::hello(&harness.socket);
    raw.send(&ClientFrame::Request {
        id: 2,
        request: Request::ForgetOutput {
            outputs: one_output(output),
        },
    });
    let Some(ServerFrame::Offer { id: 2, offer }) = raw.frame() else {
        panic!("forget-output offer");
    };
    let offered_revision = offer.token;
    raw.send(&json!({"id":2,"accept":offered_revision}));
    let Some(ServerFrame::Result {
        id: 2,
        reply: Reply::Accepted { revision, status },
    }) = raw.frame()
    else {
        panic!("forget-output accepted");
    };
    assert_eq!(revision, offered_revision);
    assert_eq!(status.revision, offered_revision);
    assert!(status.outputs.iter().all(|entry| entry.name != output));

    // The harness publishes the command's events before polling and
    // publishing the cleanup revision.
    let mut transactions = Vec::new();
    loop {
        match events.frame() {
            Some(ServerFrame::Event(event @ Event::Transaction { .. })) => transactions.push(event),
            Some(ServerFrame::Event(Event::StatusChanged { status, .. })) => {
                if status.revision > offered_revision {
                    break;
                }
            }
            other => panic!("expected transaction or status-changed, got {other:?}"),
        }
    }
    assert_eq!(
        transactions,
        [Event::Transaction {
            output: output.into(),
            phase: wlr_control::protocol::TransactionPhase::Failed,
            revision: owed_revision,
            message: Some(format!(
                "superseded by a newer change (revision {offered_revision})"
            )),
            code: Some(wlr_control::protocol::RejectedCode::Superseded),
            applied: None,
        }]
    );

    let errors = Arc::clone(&harness.poll_errors);
    let server = harness.finish();
    assert_eq!(*errors.lock().unwrap(), Vec::<String>::new(), "poll failed");
    assert!(!server.state.outputs.contains_key(output));
    assert!(server.forgetting.is_empty());
    assert!(server.rejections.owed(output).is_none());
    fixture.server = server;
}

/// Review K0-4: a wallpaper whose monitor went away waits for it in its
/// active worker. `forget-output` stops that worker; its reap records the
/// outcome in the output's state record, so the record outlives the stop
/// request. Afterwards the worker is gone, `poll` has failed nowhere and
/// the output is in neither status nor state.
#[test]
fn forget_output_reaps_a_waiting_active_worker_without_a_poll_error() {
    let mut fixture = Fixture::new();
    let gone = fixture.assignment("GONE");
    fixture.install(vec![gone]);
    let (mut worker, mut peer) = fixture.cpu_worker("GONE");
    worker.stage = Stage::Waiting;
    let request = worker.ticket.request;
    fixture.server.active.insert("GONE".into(), worker);
    fixture.server.enabled.insert("GONE".into());
    let harness = serve(&mut fixture, ControlQueue::MANAGER, no_outputs());
    let client = harness.client();
    let Reply::Status(status) = client.request(Request::Status {}).unwrap() else {
        panic!("status");
    };
    let output = status.outputs.iter().find(|o| o.name == "GONE").unwrap();
    assert!(!output.connected, "its worker waits for the monitor");
    // The worker acknowledges its retirement, as a real one does on stop.
    peer.write_all(
        format!(
            "{}\n",
            json!({"event":"retired","request":request,"clean":true,"ok":true})
        )
        .as_bytes(),
    )
    .unwrap();
    let Reply::Accepted { status, .. } = client
        .request(Request::ForgetOutput {
            outputs: one_output("GONE"),
        })
        .unwrap()
    else {
        panic!("accepted");
    };
    assert!(status.outputs.iter().all(|o| o.name != "GONE"), "forgotten");
    // The manager closes its end of the worker stream once it reaped it.
    peer.set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    let mut rest = Vec::new();
    std::io::Read::read_to_end(&mut peer, &mut rest).expect("worker reaped");
    let errors = Arc::clone(&harness.poll_errors);
    let server = harness.finish();
    assert_eq!(*errors.lock().unwrap(), Vec::<String>::new(), "poll failed");
    assert_eq!(server.last_error, None);
    assert!(server.active.is_empty() && server.candidates.is_empty());
    assert!(
        !server.state.outputs.contains_key("GONE"),
        "state forgotten"
    );
    assert!(server.forgetting.is_empty());
    fixture.server = server;
}

/// A subscriber learns that the page broke, that its browser comes back and what the closed
/// network refused. A malformed report changes nothing, and another process of the output
/// starts without a word about the old page.
#[test]
fn a_subscriber_is_told_of_the_web_page_of_an_output() {
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("CPU-1");
    fixture.install(vec![assignment]);
    let (mut worker, mut peer) = fixture.cpu_worker("CPU-1");
    worker.stage = Stage::Active;
    let request = worker.ticket.request;
    fixture.server.active.insert("CPU-1".into(), worker);
    fixture.server.enabled.insert("CPU-1".into());
    let harness = serve(&mut fixture, ControlQueue::MANAGER, no_outputs());
    let mut events = Raw::hello(&harness.socket);
    events.send(&json!({"id":1,"request":{"type":"subscribe"}}));
    let Some(ServerFrame::Event(Event::Snapshot { status, .. })) = events.frame() else {
        panic!("subscription snapshot");
    };
    assert_eq!(status.outputs[0].page, None, "nothing to tell of the page");
    let mut last = None;
    for (page, told) in [
        (
            json!({"restarting":false,"problem":{"code":"script-error","file":"js/main.js"}}),
            true,
        ),
        (
            json!({"restarting":false,"problem":{"code":"tired"}}),
            false,
        ),
        (json!("broken"), false),
        (json!(null), false),
        (
            json!({"restarting":true,"problem":{"code":"media-unsupported"},
                "network_blocked":["https://a.example"]}),
            true,
        ),
        (json!({"restarting":false}), true),
    ] {
        let event = json!({"event":"page-status","request":request,"page":page});
        peer.write_all(format!("{event}\n").as_bytes()).unwrap();
        if !told {
            continue;
        }
        let expected = (page != json!({"restarting":false})).then_some(page);
        loop {
            let Some(ServerFrame::Event(Event::StatusChanged { status, .. })) = events.frame()
            else {
                panic!("status-changed");
            };
            let wire = serde_json::to_value(&status.outputs[0]).unwrap();
            let page = wire.get("page").cloned();
            if page == expected {
                break;
            }
            assert_eq!(page, last, "a malformed report changes nothing");
        }
        last = expected;
    }
    let errors = Arc::clone(&harness.poll_errors);
    let mut server = harness.finish();
    assert_eq!(*errors.lock().unwrap(), Vec::<String>::new(), "poll failed");
    let page = |server: &Server| {
        let status = server.wire_status(&mut WireCache::default());
        status.outputs[0].page.clone()
    };
    let broken: wlr_control::protocol::PageStatus =
        serde_json::from_value(json!({"restarting":true})).unwrap();
    let worker = server.active.get_mut("CPU-1").unwrap();
    assert_eq!(worker.stage, Stage::Active, "the wallpaper goes on");
    worker.page = broken.clone();
    assert_eq!(page(&server), Some(broken));
    // The process that failed shows no page any more.
    server.active.get_mut("CPU-1").unwrap().error = Some("gone".into());
    assert_eq!(page(&server), None);
    let old = server.active.remove("CPU-1").unwrap();
    fixture.server = server;
    let (next, _peer) = fixture.cpu_worker("CPU-1");
    fixture.server.active.insert("CPU-1".into(), next);
    assert_eq!(page(&fixture.server), None, "another wallpaper");
    drop(old);
}

/// Decision `manager/output-registry`: `forget-output` removes a seen
/// monitor without an assignment from the registry, saved; a connected
/// one is refused with `output-connected` and stays.
#[test]
fn forget_output_removes_the_registry_entry() {
    let mut fixture = Fixture::new();
    let seen = |name: &str| -> OutputInfo {
        serde_json::from_value(
            json!({"name":name,"model":"U2720Q","scale":1.0,"transform":"normal"}),
        )
        .unwrap()
    };
    // Both seen, only DP-1 connected now.
    fixture
        .server
        .seen_outputs
        .observe(&[seen("DP-1"), seen("HDMI-A-1")], true);
    fixture.server.seen_outputs.observe(&[seen("DP-1")], true);
    fixture.server.save_output_registry().unwrap();
    let harness = serve(&mut fixture, ControlQueue::MANAGER, no_outputs());
    let client = harness.client();
    let forget = |name: &str| Request::ForgetOutput {
        outputs: one_output(name),
    };
    match client.request(forget("DP-1")) {
        Err(ClientError::Refused(error)) => {
            assert_eq!(error.code, ErrorCode::OutputConnected, "{error:?}");
        }
        other => panic!("{other:?}"),
    }
    let Reply::Accepted { status, .. } = client.request(forget("HDMI-A-1")).unwrap() else {
        panic!("accepted");
    };
    let names: Vec<_> = status.outputs.iter().map(|o| o.name.as_str()).collect();
    assert_eq!(names, ["DP-1"]);
    let server = harness.finish();
    let saved = super::output_registry::OutputRegistry::load(&server.store).unwrap();
    assert!(saved.contains("DP-1"));
    assert!(!saved.contains("HDMI-A-1"), "forgotten on disk too");
    fixture.server = server;
}
