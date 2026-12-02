//! Control queue and client retry checks over protocol frames and private Unix sockets.

use super::*;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use std::{
    os::unix::fs::DirBuilderExt,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};
use wlr_control::{
    client::{Client, ClientError, ClientOptions},
    framing::{FrameReader, write_frame},
    protocol::{
        ClientFrame, ClientHello, DesktopMode, DesktopPolicyStatus, ErrorBody, Offer, OutputSet,
        PROTOCOL_VERSION, Reply, Request, ServerFrame, ServerHello, Status,
    },
};

const WAIT: Duration = Duration::from_secs(5);
static NEXT: AtomicU64 = AtomicU64::new(0);

struct Dir(PathBuf);

impl Dir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "wlr-control-queue-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        Self(path)
    }

    fn socket(&self) -> PathBuf {
        self.0.join("manager.sock")
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn status(revision: u64) -> Status {
    Status {
        revision,
        durability_unknown: false,
        previous_owner_unconfirmed: false,
        last_error: None,
        desktop_policy: DesktopPolicyStatus {
            mode: DesktopMode::Off,
        },
        outputs: Vec::new(),
        wallpapers: Vec::new(),
        settings: Default::default(),
        installation: wlr_control::protocol::InstallationStatus::default(),
        diagnostics: None,
    }
}

fn reply(id: u64, revision: u64) -> ServerFrame {
    ServerFrame::Result {
        id,
        reply: Reply::Status(status(revision)),
    }
}

fn pause(output: u64) -> Request {
    Request::Pause {
        outputs: Some(OutputSet::new(vec![output.to_string()]).unwrap()),
    }
}

fn output_number(request: &Request) -> u64 {
    let Request::Pause {
        outputs: Some(outputs),
    } = request
    else {
        panic!("expected a pause for a test output: {request:?}");
    };
    outputs.single().unwrap().parse().unwrap()
}

fn client(socket: &Path, retry_budget: Duration) -> Client {
    let mut options = ClientOptions::new("queue-test");
    options.retry_budget = retry_budget;
    Client::new(socket, options)
}

/// Production accept and intake threads, plus a test handler for dequeued mutations.
struct Harness {
    accept: Option<thread::JoinHandle<Result<()>>>,
    dispatch: Option<thread::JoinHandle<()>>,
    wake: UnixListener,
    stop: wlr_platform::StopToken,
    enqueued: crate::wake::Waker,
}

impl Harness {
    fn start(
        socket: &Path,
        queue: ControlQueue,
        mut handle: impl FnMut(&mut UnixStream, u64, Request) + Send + 'static,
    ) -> Self {
        let socket = listener(socket).unwrap();
        let wake = socket.try_clone().unwrap();
        let stop = wlr_platform::StopToken::default();
        let enqueued = crate::wake::Waker::new().unwrap();
        let front = Arc::new(control::Front::new(
            Arc::new(control::Hub::new(status(0))),
            Box::new(|_| Ok(Vec::new())),
            crate::scene_admission::Launcher::absent(),
            stop.clone(),
            latency::Clock::default(),
        ));
        let (accept, receiver) = queue
            .spawn(socket, stop.clone(), front, enqueued.clone())
            .unwrap();
        let stopped = stop.clone();
        let dispatch = thread::spawn(move || {
            while !stopped.is_stopped() {
                match receiver.next_control(Duration::from_millis(5)) {
                    Ok(Some(control::Dispatch {
                        mut stream,
                        incoming: control::Incoming::Request { id, request, .. },
                        ..
                    })) => {
                        handle(&mut stream, id, request);
                    }
                    Ok(Some(_)) => panic!("only mutations of the test output are sent"),
                    Ok(None) | Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                }
            }
        });
        Self {
            accept: Some(accept),
            dispatch: Some(dispatch),
            wake,
            stop,
            enqueued,
        }
    }

    /// A hello only reaches intake. This wake proves the request reached the queue.
    fn wait_enqueued(&self) {
        let timeout = Timespec::try_from(WAIT).unwrap();
        let mut fds = [PollFd::new(&self.enqueued, PollFlags::IN)];
        assert_eq!(
            poll(&mut fds, Some(&timeout)).unwrap(),
            1,
            "request never entered queue"
        );
        self.enqueued.drain();
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.stop.stop();
        let _ = rustix::net::shutdown(&self.wake, rustix::net::Shutdown::Both);
        if let Some(dispatch) = self.dispatch.take() {
            let _ = dispatch.join();
        }
        if let Some(accept) = self.accept.take() {
            let _ = accept.join();
        }
    }
}

fn gated_echo(
    started: mpsc::Sender<()>,
    release: mpsc::Receiver<()>,
    served: Arc<Mutex<Vec<u64>>>,
) -> impl FnMut(&mut UnixStream, u64, Request) + Send + 'static {
    move |stream, id, request| {
        let output = output_number(&request);
        if output == 0 {
            started.send(()).unwrap();
            release.recv_timeout(WAIT).unwrap();
        }
        let mut served = served.lock().expect("test handler never panics");
        let seq = served.len() as u64;
        served.push(output);
        drop(served);
        write_frame(stream, &reply(id, seq)).unwrap();
    }
}

fn raw_request(socket: &Path, id: u64, output: u64) -> FrameReader<UnixStream> {
    let stream = UnixStream::connect(socket).unwrap();
    stream.set_read_timeout(Some(WAIT)).unwrap();
    let mut peer = FrameReader::new(stream);
    write_frame(
        peer.get_mut(),
        &ClientFrame::Hello(ClientHello::new("queue-raw")),
    )
    .unwrap();
    assert!(matches!(peer.read().unwrap(), Some(ServerFrame::Hello(_))));
    write_frame(
        peer.get_mut(),
        &ClientFrame::Request {
            id,
            request: pause(output),
        },
    )
    .unwrap();
    peer
}

fn assert_reply(peer: &mut FrameReader<UnixStream>, expected_id: u64, revision: u64) {
    let frame = peer.read::<ServerFrame>().unwrap();
    let Some(ServerFrame::Result {
        id,
        reply: Reply::Status(status),
    }) = frame
    else {
        panic!("expected status for {expected_id}, got {frame:?}");
    };
    assert_eq!(id, expected_id);
    assert_eq!(status.revision, revision);
}

fn assert_busy(peer: &mut FrameReader<UnixStream>, request_id: u64, reason: &str) {
    let frame = peer.read::<ServerFrame>().unwrap();
    let Some(ServerFrame::Error { id, error }) = frame else {
        panic!("expected busy for {request_id}, got {frame:?}");
    };
    assert_eq!(id, Some(request_id));
    assert_eq!(error.code, ErrorCode::Busy);
    assert!(error.message.contains(reason), "{error:?}");
}

#[test]
fn queued_requests_are_served_one_by_one_in_enqueue_order() {
    let dir = Dir::new();
    let (started, wait_started) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    let served = Arc::new(Mutex::new(Vec::new()));
    let harness = Harness::start(
        &dir.socket(),
        ControlQueue::MANAGER,
        gated_echo(started, gate, Arc::clone(&served)),
    );
    let mut clients = vec![raw_request(&dir.socket(), 1, 0)];
    harness.wait_enqueued();
    wait_started.recv_timeout(WAIT).unwrap();
    for output in 1..=12 {
        clients.push(raw_request(&dir.socket(), output + 1, output));
        harness.wait_enqueued();
    }
    release.send(()).unwrap();
    for (output, client) in clients.iter_mut().enumerate() {
        assert_reply(client, output as u64 + 1, output as u64);
    }
    assert_eq!(*served.lock().unwrap(), (0..=12).collect::<Vec<u64>>());
}

#[test]
fn concurrent_cli_requests_each_get_their_own_reply() {
    let dir = Dir::new();
    let served = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&served);
    let _harness = Harness::start(
        &dir.socket(),
        ControlQueue::MANAGER,
        move |stream, id, request| {
            thread::sleep(Duration::from_millis(20));
            let output = output_number(&request);
            log.lock().unwrap().push(output);
            write_frame(stream, &reply(id, output)).unwrap();
        },
    );
    let client = Arc::new(client(&dir.socket(), CLIENT_RETRY_BUDGET));
    let clients: Vec<_> = (0..12_u64)
        .map(|output| {
            let client = Arc::clone(&client);
            thread::spawn(move || client.request(pause(output)))
        })
        .collect();
    for (output, client) in clients.into_iter().enumerate() {
        let Reply::Status(status) = client.join().unwrap().unwrap() else {
            panic!("pause returns status");
        };
        assert_eq!(status.revision, output as u64);
    }
    let mut served = served.lock().unwrap().clone();
    served.sort_unstable();
    assert_eq!(
        served,
        (0..12).collect::<Vec<u64>>(),
        "each runs exactly once"
    );
}

#[test]
fn full_queue_refuses_explicitly_and_cli_reports_busy() {
    let dir = Dir::new();
    let (started, wait_started) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    let served = Arc::new(Mutex::new(Vec::new()));
    let queue = ControlQueue {
        capacity: 4,
        max_wait: Duration::from_secs(60),
    };
    let harness = Harness::start(
        &dir.socket(),
        queue,
        gated_echo(started, gate, Arc::clone(&served)),
    );
    let mut first = raw_request(&dir.socket(), 1, 0);
    harness.wait_enqueued();
    wait_started.recv_timeout(WAIT).unwrap();
    let mut queued: Vec<_> = (1..=4)
        .map(|output| {
            let peer = raw_request(&dir.socket(), output + 1, output);
            harness.wait_enqueued();
            peer
        })
        .collect();
    for id in 6..=7 {
        assert_busy(&mut raw_request(&dir.socket(), id, id), id, "queue is full");
    }
    let error = client(&dir.socket(), Duration::from_millis(100))
        .request(pause(99))
        .unwrap_err();
    let ClientError::Unavailable { last, .. } = error else {
        panic!("expected exhausted busy retries, got {error:?}");
    };
    assert!(matches!(*last, ClientError::Refused(ref error)
        if error.code == ErrorCode::Busy && error.message.contains("control queue is full")));
    release.send(()).unwrap();
    assert_reply(&mut first, 1, 0);
    for (index, peer) in queued.iter_mut().enumerate() {
        assert_reply(peer, index as u64 + 2, index as u64 + 1);
    }
    assert_eq!(
        *served.lock().unwrap(),
        [0, 1, 2, 3, 4],
        "refused never ran"
    );
}

#[test]
fn request_that_outlived_the_queue_bound_is_refused_before_execution() {
    let dir = Dir::new();
    let (started, wait_started) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    let served = Arc::new(Mutex::new(Vec::new()));
    let queue = ControlQueue {
        capacity: 4,
        max_wait: Duration::from_millis(50),
    };
    let harness = Harness::start(
        &dir.socket(),
        queue,
        gated_echo(started, gate, Arc::clone(&served)),
    );
    let mut first = raw_request(&dir.socket(), 1, 0);
    harness.wait_enqueued();
    wait_started.recv_timeout(WAIT).unwrap();
    let mut late = raw_request(&dir.socket(), 2, 1);
    harness.wait_enqueued();
    thread::sleep(Duration::from_millis(100));
    release.send(()).unwrap();
    assert_reply(&mut first, 1, 0);
    assert_busy(&mut late, 2, "waited too long");
    assert_eq!(*served.lock().unwrap(), [0]);
}

#[test]
fn cli_retries_until_the_socket_appears() {
    let dir = Dir::new();
    let socket = dir.socket();
    let requesting = thread::spawn(move || client(&socket, CLIENT_RETRY_BUDGET).request(pause(1)));
    thread::sleep(Duration::from_millis(150));
    let _harness = Harness::start(
        &dir.socket(),
        ControlQueue::MANAGER,
        |stream, id, request| {
            write_frame(stream, &reply(id, output_number(&request))).unwrap();
        },
    );
    let Reply::Status(status) = requesting.join().unwrap().unwrap() else {
        panic!("pause returns status");
    };
    assert_eq!(status.revision, 1);
}

#[test]
fn missing_socket_ends_with_unavailable_error_and_original_cause() {
    let dir = Dir::new();
    let error = client(&dir.socket(), Duration::from_millis(50))
        .request(pause(1))
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("manager is busy or not responding"),
        "{error:?}"
    );
    let ClientError::Unavailable { last, .. } = error else {
        panic!("expected exhausted connection retries, got {error:?}");
    };
    assert!(matches!(*last, ClientError::Connect { path, source }
        if path == dir.socket() && source.kind() == std::io::ErrorKind::NotFound));
}

/// Accept a connection through hello and read the request for a scripted reply.
fn accept_request(listener: &UnixListener) -> (FrameReader<UnixStream>, u64, Request) {
    let (stream, _) = listener.accept().unwrap();
    stream.set_read_timeout(Some(WAIT)).unwrap();
    let mut peer = FrameReader::new(stream);
    assert!(matches!(peer.read().unwrap(), Some(ClientFrame::Hello(_))));
    write_frame(
        peer.get_mut(),
        &ServerFrame::Hello(ServerHello {
            protocol: PROTOCOL_VERSION,
            server: "queue-script/1".into(),
            capabilities: Vec::new(),
        }),
    )
    .unwrap();
    let Some(ClientFrame::Request { id, request }) = peer.read().unwrap() else {
        panic!("expected request after hello");
    };
    (peer, id, request)
}

fn assert_no_further_connection(listener: &UnixListener) {
    listener.set_nonblocking(true).unwrap();
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock,
        "client reconnected"
    );
}

#[test]
fn offered_command_is_retried_before_the_reply_but_accepted_once() {
    let dir = Dir::new();
    let listener = listener(&dir.socket()).unwrap();
    let socket = dir.socket();
    let requesting = thread::spawn(move || {
        client(&socket, CLIENT_RETRY_BUDGET).request(Request::Stop { outputs: None })
    });
    let (lost, _, request) = accept_request(&listener);
    assert!(matches!(request, Request::Stop { .. }));
    drop(lost);
    let (mut peer, id, request) = accept_request(&listener);
    assert!(matches!(request, Request::Stop { .. }));
    let offer = Offer {
        token: 7,
        meaning: "stop".into(),
    };
    write_frame(peer.get_mut(), &ServerFrame::Offer { id, offer }).unwrap();
    assert!(
        matches!(peer.read().unwrap(), Some(ClientFrame::Accept { id: accepted, token: 7 }) if accepted == id)
    );
    drop(peer);
    assert!(matches!(
        requesting.join().unwrap(),
        Err(ClientError::AcceptedPending { revision: 7, .. })
    ));
    assert_no_further_connection(&listener);
}

#[test]
fn busy_refusal_is_retried_and_executes_once() {
    let dir = Dir::new();
    let listener = listener(&dir.socket()).unwrap();
    let socket = dir.socket();
    let requesting = thread::spawn(move || client(&socket, CLIENT_RETRY_BUDGET).request(pause(1)));
    let (mut peer, id, request) = accept_request(&listener);
    assert_eq!(output_number(&request), 1);
    write_frame(
        peer.get_mut(),
        &ServerFrame::Error {
            id: Some(id),
            error: ErrorBody::new(ErrorCode::Busy, "control queue is full"),
        },
    )
    .unwrap();
    drop(peer);
    let (mut peer, id, request) = accept_request(&listener);
    assert_eq!(output_number(&request), 1);
    write_frame(peer.get_mut(), &reply(id, 1)).unwrap();
    let Reply::Status(status) = requesting.join().unwrap().unwrap() else {
        panic!("pause returns status");
    };
    assert_eq!(status.revision, 1);
    assert_no_further_connection(&listener);
}
