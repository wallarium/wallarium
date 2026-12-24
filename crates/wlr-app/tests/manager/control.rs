//! Control server over a real Unix socket: the production accept thread,
//! intake, out-of-queue pool, snapshot hub and dispatch (`Server::dispatch`)
//! in front of a CPU-only `Server`. Clients are `wlr_control::client` or raw
//! frames. No GPU or compositor; display and admission workers are test doubles.

use super::control::{Front, Hub, Lister, MAX_SUBSCRIBERS, Publisher, WireCache};
use super::tests::{Fixture, changes, memory_roots};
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
            server.settings.clone(),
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
    assert_eq!(hello.contract, wlr_control::protocol::Contract::PROTOCOL);
    assert!(hello.server.starts_with("wallarium/"));
    for capability in [
        Capability::Change,
        Capability::Status,
        Capability::Subscribe,
        Capability::ListOutputs,
        Capability::Inspect,
        Capability::Fit,
        Capability::PlaybackRate,
        Capability::TransactionTerminal,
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
        (5, "protocol 5 is not supported"),
    ] {
        let mut raw = Raw::connect(&harness.socket);
        raw.send(&json!({"hello":{"protocol":version,"client":"other"}}));
        let line = raw.line().unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&line).unwrap(),
            json!({"error":{"code":"unsupported-protocol","message":message,
                "supported":{"min":4,"max":4}}})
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
fn a_change_adds_and_removes_one_output() {
    let mut fixture = Fixture::new();
    let kept = fixture.assignment("KEEP");
    fixture.install(vec![kept.clone()]);
    fixture.server.engine = fake_engine(&fixture.root);
    let added = fixture.assignment("NEW");
    changes::follow(&mut fixture.server, &["NEW"]);
    let harness = serve(&mut fixture, ControlQueue::MANAGER, no_outputs());
    let client = harness.client();
    // An invalid value: refused before the queue.
    match client.request(changes::set(&["NEW"], json!({"fps": 1000}))) {
        Err(ClientError::Refused(error)) => {
            assert_eq!(error.code, ErrorCode::ChangeRefused);
            assert_eq!(error.refused[0].key, "monitor.NEW.fps");
        }
        other => panic!("{other:?}"),
    }
    let Reply::Changed {
        revision, status, ..
    } = client.request(changes::choose([&added])).unwrap()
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
        "a choice adds without touching others"
    );
    let new = &status.outputs[1];
    assert_eq!(new.desired.as_ref(), Some(&wire(&added)));
    assert!(new.enabled);
    let launched = harness.wait_for_output_launch("NEW");
    let new = launched.outputs.iter().find(|o| o.name == "NEW").unwrap();
    assert_eq!(new.stage, WireStage::WaitingForOutput);
    assert!(new.generation.is_some());
    // Unknown output.
    match client.request(changes::show_nothing(&["GONE"])) {
        Err(ClientError::Refused(error)) => {
            assert_eq!(error.code, ErrorCode::ChangeRefused);
            assert_eq!(error.refused[0].code, "unknown-monitor");
        }
        other => panic!("{other:?}"),
    }
    let Reply::Changed {
        revision, status, ..
    } = client.request(changes::show_nothing(&["NEW"])).unwrap()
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

/// Two clients that read the same status and change different keys: both changes
/// stay. A change names only what it is about, so nobody writes back what the
/// other one has changed meanwhile.
#[test]
fn changes_of_two_clients_to_one_output_both_stay() {
    let mut fixture = Fixture::new();
    let shown = fixture.assignment("A");
    fixture.install(vec![shown.clone()]);
    fixture.server.engine = fake_engine(&fixture.root);
    changes::follow(&mut fixture.server, &[]);
    let harness = serve(&mut fixture, ControlQueue::MANAGER, no_outputs());
    let mouse = Request::Change(
        serde_json::from_value(json!({
            "wallpapers": [{"wallpaper": shown.project, "set": {"mouse": false}}]
        }))
        .unwrap(),
    );
    for request in [changes::set(&["A"], json!({"fps": 45})), mouse] {
        let reply = harness.client().request(request).unwrap();
        assert!(matches!(reply, Reply::Changed { .. }), "{reply:?}");
    }
    let mut both = wire(&shown);
    both.fps = Some(45);
    both.pointer = Some(false);
    let (_, status) = harness.hub.latest();
    assert_eq!(status.outputs[0].desired, Some(both));
    restore(&mut fixture, harness);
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
    // The service may have published by itself since.
    assert!(
        last_seq >= end,
        "the subscriber reaches the last publication"
    );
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
    changes::follow(&mut fixture.server, &[]);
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
fn a_change_carries_power_rules_of_an_output_and_of_the_service() {
    use crate::config::power::{Action, ManagerPower as StoredManagerPower};
    use wlr_control::client::Exchange;
    use wlr_control::protocol::{
        IdlePolicy, ManagerPower, ManagerSettings, OutputPower, PowerMode, PowerPolicy,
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
    // One change per fresh manager: `before` is its machine setting, `manager`
    // the settings sent; returns the accepted status.
    let run = |before: StoredManagerPower, manager: Option<ManagerSettings>, accept: bool| {
        let mut fixture = Fixture::new();
        let assignment = fixture.assignment("A");
        fixture.install(vec![assignment.clone()]);
        fixture.server.engine = fake_engine(&fixture.root);
        fixture.server.desktop.set_manager(before).unwrap();
        changes::follow(&mut fixture.server, &[]);
        let harness = serve(&mut fixture, ControlQueue::MANAGER, no_outputs());
        let client = harness.client();
        let mut powered = assignment;
        powered.power.occluded = crate::config::power::Action::Off;
        let request = match manager {
            Some(manager) => changes::choose_with(&[powered.clone()], &manager),
            None => changes::choose([&powered]),
        };
        let Exchange::Offered(offer) = client.begin(request).unwrap() else {
            panic!("a change is offered");
        };
        let status = if accept {
            let Reply::Changed { status, .. } = offer.accept().unwrap() else {
                panic!("accepted");
            };
            assert_eq!(
                status.outputs[0].desired.as_ref().unwrap().power,
                Some(OutputPower {
                    occluded: Some(PowerPolicy::OFF),
                    fullscreen: None,
                })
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
    // Without them the machine settings stay as they are.
    let (_, stored) = run(stored_idle, None, true);
    assert_eq!(stored, stored_idle);
    // Each one named without a value goes back to its default.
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
fn settings_of_the_service_commit_on_accept_without_assignments_or_a_transaction() {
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
    // Nothing is shown.
    let mut fixture = Fixture::new();
    changes::follow(&mut fixture.server, &["NEW"]);
    let harness = serve(&mut fixture, ControlQueue::MANAGER, no_outputs());
    let client = harness.client();
    let Exchange::Offered(offer) = client.begin(changes::service(&idle)).unwrap() else {
        panic!("a change is offered");
    };
    offer.decline();
    let Reply::Changed { status, .. } = client.request(changes::service(&idle)).unwrap() else {
        panic!("accepted");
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
    changes::follow(&mut fixture.server, &["NEW"]);
    let harness = serve(&mut fixture, ControlQueue::MANAGER, no_outputs());
    let client = harness.client();
    let Reply::Changed { .. } = client.request(changes::choose([&added])).unwrap() else {
        panic!("accepted");
    };
    let launched = harness.wait_for_output_launch("NEW");
    let generation = launched.outputs[0].generation;
    assert!(generation.is_some());
    let Reply::Changed { status, .. } = client
        .request(changes::service(&ManagerSettings::default()))
        .unwrap()
    else {
        panic!("accepted");
    };
    assert_eq!(status.outputs[0].generation, generation, "worker kept");
    assert_ne!(status.outputs[0].stage, WireStage::Stopped);
    // Invalid settings are refused before the offer.
    let mut raw = Raw::hello(&harness.socket);
    raw.send(&json!({"id":5,"request":{"type":"change","power":{"idle_after":"0s"}}}));
    match raw.frame() {
        Some(ServerFrame::Error { id: Some(5), error }) => {
            assert_eq!(error.code, ErrorCode::ChangeRefused, "{}", error.message);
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
            reply: Reply::Changed { status, .. },
            ..
        } = run_accepted(server, changes::service(&manager)).unwrap()
        else {
            panic!("a change returns the status");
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

/// `fit` and `position`: a value the file does not take is refused before the
/// offer and named, never clamped or read as the default, and nothing is saved.
#[test]
fn a_wrong_placement_is_refused_before_the_offer() {
    use wlr_control::protocol::Fit;
    let mut fixture = Fixture::new();
    let mut scene = fixture.assignment("A");
    scene.fit = Fit::Contain;
    fixture.install(vec![scene.clone()]);
    changes::follow(&mut fixture.server, &[]);
    let harness = serve(&mut fixture, ControlQueue::MANAGER, no_outputs());
    for (key, value) in [("position", json!([1.5, 0.5])), ("fit", json!("fill"))] {
        let request = changes::set(&["A"], json!({key: value}));
        match harness.client().request(request) {
            Err(ClientError::Refused(error)) => {
                assert_eq!(error.code, ErrorCode::ChangeRefused, "{}", error.message);
                assert_eq!(error.refused[0].key, format!("monitor.A.{key}"));
            }
            other => panic!("{key}: {other:?}"),
        }
    }
    let server = harness.finish();
    let saved: Value = serde_json::from_slice(&server.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(
        saved["desired"]["assignments"],
        json!([scene.value().unwrap()]),
        "nothing saved"
    );
    fixture.server = server;
}

/// A page fills its monitor whatever the monitor says about pictures: that
/// stays for the next picture and does not keep the page away.
#[test]
fn a_page_is_shown_on_a_monitor_with_a_placement_for_pictures() {
    use wlr_control::protocol::Fit;
    let mut fixture = Fixture::new();
    let mut scene = fixture.assignment("A");
    scene.fit = Fit::Contain;
    let page = super::Assignment {
        output: "A".into(),
        ..fixture.web_assignment("page")
    };
    fixture.install(vec![scene]);
    fixture.server.engine = fake_engine(&fixture.root);
    let server = &mut fixture.server;
    let request = changes::set(&["A"], json!({"wallpaper": page.project}));
    super::tests::run_accepted(server, request).expect("accepted");
    assert_eq!(server.desired["A"].project, page.project);
    assert_eq!(server.desired["A"].fit, Fit::Cover);
    assert!(changes::text(server).contains("fit = \"contain\""));
}

/// Whether the power rules act at all is a setting like any other.
#[test]
fn a_change_switches_the_power_rules_off_and_on() {
    use wlr_control::protocol::DesktopMode;
    let mut fixture = Fixture::new();
    changes::follow(&mut fixture.server, &[]);
    let harness = serve(&mut fixture, ControlQueue::MANAGER, no_outputs());
    for (automatic, mode) in [(false, DesktopMode::Off), (true, DesktopMode::Auto)] {
        let change = json!({"power": {"automatic": automatic}});
        let change = Request::Change(serde_json::from_value(change).unwrap());
        harness.client().request(change).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while harness.hub.latest().1.desktop_policy.mode != mode {
            assert!(Instant::now() < deadline, "{mode:?} is not in the status");
            thread::sleep(Duration::from_millis(5));
        }
    }
    restore(&mut fixture, harness);
    assert_eq!(
        fixture.server.desktop.mode,
        super::desktop_policy::Mode::Auto
    );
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
    changes::follow(&mut fixture.server, &["GONE"]);
    let harness = serve(&mut fixture, ControlQueue::MANAGER, no_outputs());
    let client = harness.client();
    let Reply::Changed { revision, .. } = client.request(changes::choose([&gone])).unwrap() else {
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
