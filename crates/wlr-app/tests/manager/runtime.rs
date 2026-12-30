//! CPU-only state/transport controls. Fake retirement frames are not native proof.

use super::*;
#[cfg(target_os = "linux")]
use std::os::fd::OwnedFd;
use std::{
    io::{BufRead, Write},
    os::{fd::AsFd, unix::fs::symlink},
    sync::atomic::{AtomicU64, Ordering},
};

use wlr_control::{
    framing::{FrameReader, write_frame},
    protocol::{ClientFrame, ClientHello, Event, OutputSet, Request, ServerFrame},
};
use wlr_host_env::memory::Roots;

/// Reads a quiesce offer from a paired client socket.
pub(super) fn read_offer(peer: &mut UnixStream) -> ClientFrame {
    let frame = FrameReader::new(peer).read::<ServerFrame>().unwrap();
    let Some(ServerFrame::Offer { id, offer }) = frame else {
        panic!("expected quiesce offer, received {frame:?}");
    };
    assert_eq!(offer.meaning, "quiesce-request");
    ClientFrame::Accept {
        id,
        token: offer.token,
    }
}

pub(super) fn accept_offer(peer: &mut UnixStream) {
    let accept = read_offer(peer);
    write_frame(peer, &accept).unwrap();
}

/// Runs the manager loop, which has a reason of its own to end in the first pass.
#[cfg(target_os = "linux")]
pub(super) fn run_until_the_loop_ends(server: &mut Server) {
    let (_queue, requests) = std::sync::mpsc::sync_channel(1);
    let receiver = ControlReceiver {
        receiver: requests,
        max_wait: ControlQueue::MANAGER.max_wait,
        waker: server.waker.clone(),
        clock: server.latency.clock.clone(),
    };
    let mut inputs = event_loop::LoopInputs {
        receiver: &receiver,
        signals: None,
        accept: None,
        endpoint: None,
    };
    let hub = std::sync::Arc::new(control::Hub::new(control::initial_snapshot(server)));
    let mut publisher = control::Publisher::new(hub);
    let stop = wlr_platform::StopToken::default();
    let passes = std::sync::atomic::AtomicU64::new(0);
    event_loop::run(server, &mut inputs, &mut publisher, &stop, &passes).unwrap();
    assert_eq!(passes.into_inner(), 1);
}

pub(super) use settings::tests::fixture as changes;

/// Runs a mutating request on a negotiated connection and accepts its offer.
pub(super) fn run_accepted(server: &mut Server, request: Request) -> Result<ServerFrame> {
    let reply = reply_before_poll(server, request);
    server.run_accepted_work();
    reply
}

/// Observes the command reply before the next manager poll.
pub(super) fn reply_before_poll(server: &mut Server, request: Request) -> Result<ServerFrame> {
    let (controller, peer) = UnixStream::pair().unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let client = thread::spawn(move || {
        let mut reader = FrameReader::new(peer);
        while let Some(frame) = reader.read::<ServerFrame>().expect("read command reply") {
            if let ServerFrame::Offer { id, offer } = frame {
                let accept = ClientFrame::Accept {
                    id,
                    token: offer.token,
                };
                write_frame(reader.get_mut(), &accept).unwrap();
            } else {
                return Some(frame);
            }
        }
        None
    });
    let result = dispatch_request(server, &controller, request);
    drop(controller);
    let frame = client.join().unwrap();
    result?;
    match frame.expect("a final reply") {
        ServerFrame::Error { error, .. } => {
            Err(control::Refusal::new(error.code, error.message).into())
        }
        frame => Ok(frame),
    }
}

/// Dispatches the already-negotiated request while a peer controls acceptance.
pub(super) fn dispatch_request(
    server: &mut Server,
    controller: &UnixStream,
    request: Request,
) -> Result<()> {
    if let Request::Change(change) = &request {
        return changes::run_change(server, controller, 7, change);
    }
    if let Request::PreviewProperties { outputs, values } = request {
        dispatch_preview(server, controller, outputs, values);
        return Ok(());
    }
    let mut conn = super::control::ControlConn::for_request(controller, 7, &request);
    server.handle_request(&mut conn, request, &wlr_platform::StopToken::default())
}

/// The intake merges previews, and the loop takes them from there.
fn dispatch_preview(
    server: &mut Server,
    controller: &UnixStream,
    outputs: OutputSet,
    values: BTreeMap<String, wlr_control::protocol::PropertyValue>,
) {
    let previews = std::sync::Arc::new(control::property_control::Previews::default());
    let (sender, receiver) = mpsc::sync_channel(1);
    let queue = ControlSender {
        sender,
        waker: server.waker.clone(),
    };
    previews.coalesce(controller.try_clone().unwrap(), 7, outputs, values, &queue);
    let queued = receiver.try_recv().expect("one preview");
    let dispatch = control::Dispatch {
        stream: queued.stream,
        incoming: queued.incoming,
        since: queued.since,
        dequeued: Instant::now(),
    };
    server.dispatch(dispatch, &wlr_platform::StopToken::default());
}

pub(super) fn outputs(output: Option<&str>) -> Option<OutputSet> {
    output.map(|name| OutputSet::one(name).unwrap())
}

#[path = "children.rs"]
pub(super) mod children;
use children::Children;

static NEXT: AtomicU64 = AtomicU64::new(0);

#[test]
fn worker_argv_keeps_selected_preset_and_explicit_dependencies() {
    let assignment=Config::parse(br#"{"version":11,"assignments":[{"output":"CPU","project":"/chosen/preset","dependencies":[["z","/roots/z"],["a","/roots/a=eq"]]}]}"#).unwrap().assignments.remove(0);
    let args = arguments(&assignment, &Default::default(), &Default::default(), true).unwrap();
    assert_eq!(args[1], "/chosen/preset");
    let dependencies: Vec<_> = args
        .windows(2)
        .filter(|pair| pair[0] == "--dependency")
        .map(|pair| pair[1].as_str())
        .collect();
    assert_eq!(dependencies, ["a=/roots/a=eq", "z=/roots/z"]);
}

#[test]
fn pointer_toggle_worker_args_disable_only_pointer_consumers() {
    let fixture = Fixture::new();
    let mut assignment = fixture.scene_assignment("CPU-1");
    let toggles = |assignment: &Assignment, global| {
        arguments(assignment, &Default::default(), &Default::default(), global)
            .unwrap()
            .windows(2)
            .find(|pair| pair[0] == "--pointer")
            .map(|pair| pair[1].clone())
    };

    assert_eq!(toggles(&assignment, false), None, "calm Scene");
    fs::write(
        assignment.project.join("scene.json"),
        br#"{"general":{"orthogonalprojection":{"width":64,"height":64},"cameraparallax":true},"objects":[]}"#,
    )
    .unwrap();
    assert_eq!(toggles(&assignment, true), None, "reading Scene");
    assert_eq!(toggles(&assignment, false).as_deref(), Some("off"));
    assignment.pointer = false;
    assert_eq!(toggles(&assignment, true).as_deref(), Some("off"));

    fs::write(
        assignment.project.join("project.json"),
        br#"{"type":"web","file":"index.html"}"#,
    )
    .unwrap();
    fs::write(assignment.project.join("index.html"), b"<html></html>").unwrap();
    assert_eq!(toggles(&assignment, true).as_deref(), Some("off"));
    assignment.pointer = true;
    assert_eq!(toggles(&assignment, true), None);
    assert_eq!(toggles(&assignment, false).as_deref(), Some("off"));
}

#[test]
fn pointer_toggle_video_worker_argv_omits_the_switch() {
    let fixture = Fixture::new();
    let assignment = fixture.assignment("CPU-1");
    fs::write(
        assignment.project.join("project.json"),
        br#"{"type":"video","file":"clip.mp4"}"#,
    )
    .unwrap();
    fs::write(assignment.project.join("clip.mp4"), b"").unwrap();
    let config = json!({
        "version": crate::config::CURRENT_VERSION,
        "assignments": [{"output":assignment.output,"project":assignment.project,"pointer":false}],
    });
    let assignment = Config::parse(&serde_json::to_vec(&config).unwrap())
        .unwrap()
        .assignments
        .remove(0);
    for global in [true, false] {
        let args = arguments(
            &assignment,
            &Default::default(),
            &Default::default(),
            global,
        )
        .unwrap();
        assert!(!args.iter().any(|arg| arg == "--pointer"), "{args:?}");
    }
}

const AMPLE_TOTAL_MIB: u64 = 64 * 1024;
const AMPLE_AVAILABLE_MIB: u64 = 48 * 1024;

pub(super) fn memory_roots(root: &Path) -> Roots {
    Roots::at(root.join("proc"), root.join("sys"))
}

pub(super) fn write_ample_memory(root: &Path) {
    write_memory(root, AMPLE_TOTAL_MIB, AMPLE_AVAILABLE_MIB);
}

pub(super) fn write_memory(root: &Path, total_mib: u64, available_mib: u64) {
    let proc = root.join("proc");
    fs::create_dir_all(proc.join("pressure")).unwrap();
    fs::create_dir_all(root.join("sys")).unwrap();
    let total_kib = total_mib * 1024;
    let available_kib = available_mib * 1024;
    fs::write(
        proc.join("meminfo"),
        format!("MemTotal: {total_kib} kB\nMemFree: {available_kib} kB\nMemAvailable: {available_kib} kB\n"),
    )
    .unwrap();
    fs::write(
        proc.join("pressure/memory"),
        "some avg10=0.00 avg60=0.00 avg300=0.00 total=0\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=0\n",
    )
    .unwrap();
}

pub(super) struct Fixture {
    pub(super) root: PathBuf,
    pub(super) server: Server,
    /// Wherever the test or the manager left them, they end with the fixture.
    pub(super) children: Children,
}
impl Fixture {
    pub(super) fn new() -> Self {
        // Not named by PID: a killed test leaves its directory, and a later
        // one can get the same number.
        let root = tempfile::Builder::new()
            .prefix("wlr-manager-runtime-")
            .tempdir_in(crate::memory_dir::root())
            .unwrap()
            .keep();
        let state = root.join("state");
        let mut server = Server::restore(
            Store::open(&state).unwrap(),
            &state,
            crate::desktop_id::DesktopId::for_test(1),
        )
        .unwrap();
        // CPU fixtures: the installation's helpers at fixed paths (decision `packaging/worker-paths-install-property`).
        server.installation = super::install::Installation::fixture(&root);
        write_ample_memory(&root);
        server.memory_roots = memory_roots(&root);
        Self {
            root,
            server,
            children: Children::new(),
        }
    }
    #[cfg(target_os = "linux")]
    pub(super) fn low_memory(&self) {
        write_memory(&self.root, 16 * 1024, 512);
    }
    pub(super) fn assignment(&self, output: &str) -> Assignment {
        let project = self.root.join(format!("project-{output}"));
        fs::create_dir(&project).unwrap();
        fs::write(
            project.join("project.json"),
            br#"{"type":"scene","file":"scene.json"}"#,
        )
        .unwrap();
        Config::parse(
            &serde_json::to_vec(
                &json!({"version":11,"assignments":[{"output":output,"project":project}]}),
            )
            .unwrap(),
        )
        .unwrap()
        .assignments
        .remove(0)
    }
    /// A Web project assigned to `output`.
    pub(super) fn web_assignment(&self, output: &str) -> Assignment {
        let mut assignment = self.assignment(output);
        // As the settings resolve a page.
        assignment.web = Some(Default::default());
        fs::write(
            assignment.project.join("project.json"),
            br#"{"type":"web","file":"index.html"}"#,
        )
        .unwrap();
        fs::write(assignment.project.join("index.html"), b"<html></html>").unwrap();
        assignment
    }
    /// A Scene the topology planner can inspect without starting a renderer.
    pub(super) fn scene_assignment(&self, output: &str) -> Assignment {
        let assignment = self.assignment(output);
        fs::write(
            assignment.project.join("scene.json"),
            br#"{"general":{"orthogonalprojection":{"width":64,"height":64}},"objects":[]}"#,
        )
        .unwrap();
        assignment
    }
    /// Remembers the sound of unassigned wallpapers with long keys until the
    /// saved Store has evicted some of them: it is then full to its byte
    /// limit. Returns the remembered keys, oldest use first.
    pub(super) fn fill_store_with_remembered_sound(&mut self) -> Vec<PathBuf> {
        let mut library = self.root.join("library");
        for segment in ["a", "b", "c"] {
            library.push(segment.repeat(250));
        }
        fs::create_dir_all(&library).unwrap();
        let key = |index: usize| library.join(format!("{index:04}{}", "w".repeat(200)));
        // Two copies of each key: the record and its recency entry.
        let per_record = 2 * (key(0).as_os_str().len() + 40);
        let keys: Vec<PathBuf> = (0..(crate::config::MAX_BYTES + 8 * 1024) / per_record + 1)
            .map(key)
            .collect();
        for key in &keys {
            fs::create_dir(key).unwrap();
            let sound = crate::config::WallpaperAudio {
                volume: 30,
                ..crate::config::WallpaperAudio::default()
            };
            self.server.wallpapers.set(key.clone(), sound);
        }
        self.server.persist(None, false).unwrap();
        assert!(
            keys.iter().any(|key| !self
                .server
                .wallpapers
                .oldest_first()
                .any(|known| known == key)),
            "the Store needed room"
        );
        keys
    }

    pub(super) fn install(&mut self, assignments: Vec<Assignment>) {
        // The settings file of before says nothing about these.
        self.server.settings = None;
        self.server.state = Manager::restore(Config {
            assignments: assignments.clone(),
        });
        self.server.desired = assignments
            .into_iter()
            .map(|assignment| (assignment.output.clone(), assignment))
            .collect();
        self.server.persist(None, false).unwrap();
    }
    fn stop_request(&mut self, output: Option<&str>) -> Result<()> {
        run_accepted(
            &mut self.server,
            Request::Stop {
                outputs: outputs(output),
            },
        )
        .map(drop)
    }
    pub(super) fn cpu_worker(&mut self, output: &str) -> (Worker, UnixStream) {
        let (stream, peer) = UnixStream::pair().unwrap();
        (
            self.owned_child_worker(output, "cpu", Stdio::null(), stream),
            peer,
        )
    }
    /// A child that waits for a byte on `exit_gate` after receiving SIGTERM.
    #[cfg(target_os = "linux")]
    pub(super) fn cpu_worker_with_exit_gate(
        &mut self,
        output: &str,
        exit_gate: UnixStream,
    ) -> (Worker, UnixStream) {
        let (stream, peer) = UnixStream::pair().unwrap();
        let stdin = Stdio::from(OwnedFd::from(exit_gate));
        (
            self.owned_child_worker(output, "gated-exit", stdin, stream),
            peer,
        )
    }
    /// A child that exits 3 once asked to stop (a primary error after its
    /// owned work retired).
    pub(super) fn failing_worker(&mut self, output: &str) -> (Worker, UnixStream) {
        let (stream, peer) = UnixStream::pair().unwrap();
        (
            self.owned_child_worker(output, "fail", Stdio::null(), stream),
            peer,
        )
    }
    /// A child that speaks the real worker wire (`WorkerControl`) on `peer`.
    #[cfg(target_os = "linux")]
    fn wire_worker(&mut self, output: &str) -> Worker {
        let (stream, peer) = UnixStream::pair().unwrap();
        self.owned_child_worker(output, "wire", Stdio::from(OwnedFd::from(peer)), stream)
    }
    /// A child that records SIGTERM but never retires.
    pub(super) fn hung_worker(&mut self, output: &str) -> (Worker, UnixStream) {
        let (stream, peer) = UnixStream::pair().unwrap();
        (
            self.owned_child_worker(output, "hung", Stdio::null(), stream),
            peer,
        )
    }
    fn owned_child_worker(
        &mut self,
        output: &str,
        mode: &str,
        stdin: Stdio,
        stream: UnixStream,
    ) -> Worker {
        child_worker(&mut self.children, output, mode, stdin, stream)
    }
}

/// A worker over a child of `children` that runs `mode` of [`cpu_owned_child`]
/// and has installed its signal guard.
pub(super) fn child_worker(
    children: &mut Children,
    output: &str,
    mode: &str,
    stdin: Stdio,
    stream: UnixStream,
) -> Worker {
    let mut child = children
        .command(CPU_CHILD)
        .env(CPU_CHILD_MODE, mode)
        .stdin(stdin)
        .spawn()
        .unwrap();
    children.adopt(&mut child);
    await_ready(children.last_stdout());
    let owned = OwnedProcess::new(child).unwrap();
    stream.set_nonblocking(true).unwrap();
    Worker {
        output: output.to_owned(),
        owned,
        stream,
        token: String::new(),
        ticket: Ticket {
            request: 1,
            connection: 0,
        },
        transaction_revision: None,
        removal_requested: false,
        removal_refusal: None,
        sequence: 1,
        media_sent: None,
        activated: None,
        input: Vec::new(),
        stage: Stage::Active,
        deadline: None,
        prepare_limit: crate::manager::worker_prepare_limit(None),
        clean: None,
        exit: None,
        error: None,
        exhausted: None,
        exhaustion_recorded: std::cell::Cell::new(false),
        compositor_lost: false,
        gpu_end: None,
        closed: false,
        stop: WorkerStop::NotRequested,
        candidate_retirement: CandidateRetirement::None,
        refused: false,
        stop_error: None,
        stop_failures: WorkerStopFailures::default(),
        failure_reported: std::cell::Cell::new(None),
        preflight: "CPU fake; no native source".into(),
        degraded: None,
        script_generation: 0,
        script_restarting: false,
        launched: Launched::default(),
        sound_rebuild: false,
        files_changed: false,
        audio_hosted: false,
        audio_audible: false,
        audio_detached: None,
        sound_layers: None,
        visual: VisualRecord::default(),
        applied_interval: None,
        frame_stats: None,
        analysis: None,
        page: Default::default(),
        pointer_unavailable: None,
        desktop_stacking: None,
        applied_rate: None,
        replaces_member: false,
    }
}

/// Returns once the child wrote that its signal guard is installed; it
/// writes nothing after that until it is told to stop.
pub(super) fn await_ready(stdout: &mut std::process::ChildStdout) {
    let mut reader = std::io::BufReader::new(stdout);
    loop {
        let mut line = String::new();
        assert!(
            reader.read_line(&mut line).unwrap() > 0,
            "CPU child failed before signal guard"
        );
        if line.contains("CPU-OWNED-READY") {
            break;
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.recovery.cleanup_test_partials();
        // An engine the manager launched itself reads its control socket
        // until the end of the stream.
        for worker in self.server.workers() {
            let _ = worker.stream.shutdown(std::net::Shutdown::Both);
        }
        self.children.end();
        for worker in self.server.workers() {
            children::wait_end(worker.owned.exit_fd());
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

pub(super) const CPU_CHILD: &str = "manager_runtime::tests::cpu_owned_child";
/// What [`cpu_owned_child`] does when it is asked to stop.
pub(super) const CPU_CHILD_MODE: &str = "WLR_MANAGER_CPU_OWNED_CHILD";

/// Lives until it is asked to stop or its stand ends: it has no time limit.
#[test]
fn cpu_owned_child() {
    let Ok(mode) = std::env::var(CPU_CHILD_MODE) else {
        return;
    };
    children::end_with_the_stand();
    let mut stop = wlr_platform::StopToken::default();
    let _guard = crate::termination::install(&mut stop).unwrap();
    let stop_signals = matches!(mode.as_str(), "fail-on-second-stop" | "gated-exit").then(|| {
        let (read, wake) = UnixStream::pair().unwrap();
        wake.set_nonblocking(true).unwrap();
        let registration = crate::termination::wake_on_termination(&wake).unwrap();
        (read, registration)
    });
    #[cfg(target_os = "linux")]
    let wire = (mode == "wire").then(|| {
        let stream = UnixStream::from(std::io::stdin().as_fd().try_clone_to_owned().unwrap());
        let ticket = Ticket {
            request: 1,
            connection: 0,
        };
        crate::manager::WorkerControl::connect(stream, ticket, stop.clone()).unwrap()
    });
    println!("CPU-OWNED-READY");
    std::io::stdout().flush().unwrap();
    if let Some((mut signals, _registration)) = stop_signals {
        let mut signal = [0];
        signals.read_exact(&mut signal).unwrap();
        if mode == "gated-exit" {
            let mut gate = UnixStream::from(std::io::stdin().as_fd().try_clone_to_owned().unwrap());
            gate.read_exact(&mut [0]).expect("read worker exit release");
            return;
        }
        println!("CPU-OWNED-FIRST-STOP");
        std::io::stdout().flush().unwrap();
        signals.read_exact(&mut signal).unwrap();
        std::process::exit(3);
    }
    while mode == "hung" || !stop.is_stopped() {
        thread::sleep(Duration::from_millis(5));
    }
    if mode == "wait-for-release-on-stop" {
        std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink()).unwrap();
    }
    #[cfg(target_os = "linux")]
    if let Some((control, wire)) = wire {
        // The manager's process-directed SIGTERM seldom lands on the wire
        // thread, so direct more SIGTERMs at exactly that thread while it
        // waits in its timed read (EINTR despite SA_RESTART).
        interrupt_thread("manager-worker-", 20);
        assert!(!wire.is_finished(), "EINTR ended the worker wire");
        control.finish(&Ok(())).unwrap();
        wire.join().unwrap().unwrap();
    }
    if mode == "fail" {
        // A worker that retired its owned work but ended with a primary error.
        std::process::exit(3);
    }
    #[cfg(target_os = "linux")]
    if matches!(
        mode.as_str(),
        "content-fail-on-stop" | "content-fail-exit-zero-on-stop"
    ) {
        let mut stream = UnixStream::from(std::io::stdin().as_fd().try_clone_to_owned().unwrap());
        send(
            &mut stream,
            &json!({"event":"retired","request":1,"clean":true,"ok":false,
                "error":CONTENT_FAILURE_ON_STOP}),
        )
        .unwrap();
    }
    #[cfg(target_os = "linux")]
    if mode == "signal-exit-on-stop" {
        rustix::process::kill_process(rustix::process::getpid(), rustix::process::Signal::USR1)
            .unwrap();
    }
    if matches!(mode.as_str(), "content-fail-on-stop" | "exit-1-on-stop") {
        std::process::exit(1);
    }
}

/// Sends `count` thread-directed SIGTERMs to this process's only thread whose
/// name starts with `name`, each while that thread sleeps in the kernel.
#[cfg(target_os = "linux")]
fn interrupt_thread(name: &str, count: usize) {
    let tids: Vec<i32> = fs::read_dir("/proc/self/task")
        .unwrap()
        .filter_map(|entry| {
            let entry = entry.unwrap();
            let comm = fs::read_to_string(entry.path().join("comm")).ok()?;
            if !comm.starts_with(name) {
                return None;
            }
            entry.file_name().to_str()?.parse().ok()
        })
        .collect();
    assert_eq!(tids.len(), 1, "exactly one {name} thread");
    let tid = rustix::process::Pid::from_raw(tids[0]).unwrap();
    // PIDFD_THREAD (Linux 6.9): signals sent through this pidfd target the thread.
    let pidfd =
        rustix::process::pidfd_open(tid, rustix::process::PidfdFlags::from_bits_retain(0o200))
            .unwrap();
    let stat = format!("/proc/self/task/{}/stat", tids[0]);
    for _ in 0..count {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let text = fs::read_to_string(&stat).unwrap();
            let state = text.rsplit_once(") ").unwrap().1.chars().next();
            if state == Some('S') {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "thread never waited in the kernel"
            );
            thread::sleep(Duration::from_millis(1));
        }
        rustix::process::pidfd_send_signal(&pidfd, rustix::process::Signal::TERM).unwrap();
        thread::sleep(Duration::from_millis(3));
    }
}

/// Backlog 27 regression: SIGTERM interrupting the worker wire used to end it
/// and lose the clean receipt, so quiesce never certified and the manager
/// waited out the whole shutdown window.
#[cfg(target_os = "linux")]
#[test]
fn signal_interrupted_worker_wire_still_certifies_clean_quiesce() {
    let mut fixture = Fixture::new();
    let a = fixture.assignment("A");
    fixture.install(vec![a]);
    let worker = fixture.wire_worker("A");
    fixture.server.active.insert("A".into(), worker);
    fixture.server.persist(None, true).unwrap();
    let saved: Value =
        serde_json::from_slice(&fixture.server.store.read().unwrap().unwrap()).unwrap();
    let (stream, _peer) = UnixStream::pair().unwrap();
    fixture.server.quiesce = Some(Quiesce {
        id: 1,
        stream,
        saved: Some(saved.clone()),
        from_revision: fixture.server.revision,
    });
    drop(take_journal());
    fixture
        .server
        .terminate(None, &wlr_platform::StopToken::default())
        .unwrap();
    let phases = take_stop_phases();
    let grace = phases.iter().find(|line| line["phase"] == "grace-end");
    assert_eq!(grace.unwrap()["clean"], true, "{phases:?}");
    let worker = &fixture.server.active["A"];
    assert_eq!(worker.clean, Some(true), "clean receipt crossed the wire");
    assert!(worker.exit.unwrap().success());
    let actual: Value =
        serde_json::from_slice(&fixture.server.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(actual["runtime_active"], false);
    assert_eq!(actual["revision"], saved["revision"].as_u64().unwrap() + 1);
}

/// Blocks until the worker's process has ended, without reaping it. No limit
/// of its own: the test runner ends a test that hangs.
pub(super) fn await_exit(worker: &Worker) {
    let pid = rustix::process::Pid::from_raw(worker.owned.id() as i32).unwrap();
    let ended = wlr_process::exit_watch::exit_fd(pid).unwrap();
    children::wait_exit(&ended);
}

#[cfg(target_os = "linux")]
pub(super) fn revision_wait_unobserved(worker: &mut Worker) {
    // This is still our unreaped Child: its reserved PID cannot be reused.
    // A second wait-only pidfd makes the exit race deterministic WITHOUT reaping
    // or updating Worker.exit before the production retirement path consumes it.
    await_exit(worker);
    assert!(
        worker.exit.is_none(),
        "controller has not observed the actual wait yet"
    );
}

fn assert_killed(worker: &Worker) {
    use std::os::unix::process::ExitStatusExt;
    assert_eq!(
        worker.exit.expect("killed worker reaped").signal(),
        Some(rustix::process::Signal::KILL.as_raw())
    );
}

pub(super) fn take_stop_phases() -> Vec<Value> {
    take_journal()
        .iter()
        .filter_map(|line| line.strip_prefix("manager-stop "))
        .map(|payload| serde_json::from_str::<Value>(payload).unwrap())
        .filter(|line| line["event"] == "phase")
        .collect()
}

/// When the stop reached `phase`, counted from its beginning.
fn stop_phase_at(phases: &[Value], phase: &str) -> Duration {
    let line = phases.iter().find(|line| line["phase"] == phase);
    let line = line.unwrap_or_else(|| panic!("no {phase} in {phases:?}"));
    Duration::from_millis(line["elapsed_ms"].as_u64().unwrap())
}

/// An escalated stop took no more than the grace, the reap and `releases`, the
/// limits of the releases the test makes run out, and its reap ended because the
/// processes had, not at its limit. The durable save is not counted: it lasts as
/// long as the disk needs.
pub(super) fn assert_escalated_stop_within_its_limits(phases: &[Value], releases: Duration) {
    let limits = SHUTDOWN_GRACE + ESCALATION_REAP + releases;
    let waited = stop_phase_at(phases, "observers-closed");
    assert!(waited < limits, "{waited:?}: {phases:?}");
    let reap = stop_phase_at(phases, "reap-end") - stop_phase_at(phases, "escalated");
    assert!(reap < ESCALATION_REAP, "{reap:?}: {phases:?}");
}

#[test]
fn stop_cause_prefers_quiesce_then_loop_error_then_signal() {
    for (quiesce, signalled, loop_ok, expected) in [
        (false, false, false, "error"),
        (false, false, true, "error"),
        (false, true, false, "error"),
        (false, true, true, "signal"),
        (true, false, false, "quiesce"),
        (true, false, true, "quiesce"),
        (true, true, false, "quiesce"),
        (true, true, true, "quiesce"),
    ] {
        assert_eq!(stop_cause(quiesce, signalled, loop_ok), expected);
    }
}

#[test]
fn closing_observers_clears_sources_and_journals_the_phase() {
    let mut fixture = Fixture::new();
    let server = &mut fixture.server;
    server.media = Some(media_source::Source::fake().0);
    let layout = desktop_signals::TestSource::default();
    server.signals.set_layout(Some(Box::new(layout.clone())));
    assert!(server.signals.has_layout());

    drop(take_journal());
    server.close_observers().unwrap();

    assert!(server.media.is_none());
    assert!(server.output_source.close().is_none());
    assert_eq!(
        server.signals.running(),
        (false, false, false, false, false)
    );
    assert_eq!(std::sync::Arc::strong_count(&layout.0), 1);
    let phases = take_stop_phases();
    assert_eq!(phases.len(), 1);
    assert_eq!(phases[0]["phase"], "observers-closed");
    assert_eq!(phases[0]["detached"], 0);
}

#[test]
fn clean_terminate_journals_resource_closure_before_the_durable_save() {
    let mut fixture = Fixture::new();
    drop(take_journal());
    fixture
        .server
        .terminate(None, &wlr_platform::StopToken::default())
        .unwrap();

    let phases = take_stop_phases();
    let names: Vec<_> = phases
        .iter()
        .map(|line| line["phase"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "shutdown-begin",
            "grace-end",
            "audio-released",
            "observers-closed",
            "durable-save-begin",
            "durable-save-end",
        ]
    );
    assert_eq!(phases[0]["quiesce"], false);
    assert_eq!(phases[1]["clean"], true);
    assert_eq!(phases[2]["detached"], 0);
    assert_eq!(phases[3]["detached"], 0);
    assert_eq!(phases[5]["ok"], true);
    assert!(phases[5]["save_ms"].is_u64());
}

/// Review R3-1: retirement confirmed on the pass that crosses the grace
/// deadline is clean; it used to be refused afterwards for the time it took.
#[test]
fn retirement_confirmed_on_the_pass_crossing_the_deadline_is_clean() {
    let mut fixture = Fixture::new();
    let elapsed = Instant::now() - Duration::from_millis(1);
    fixture
        .server
        .shutdown_until(elapsed, None)
        .expect("nothing owned is left, so the retirement is confirmed");
}

#[test]
fn hung_worker_is_killed_and_manager_terminates_within_bound() {
    let mut fixture = Fixture::new();
    let a = fixture.assignment("A");
    fixture.install(vec![a]);
    let (worker, _peer) = fixture.hung_worker("A");
    fixture.server.active.insert("A".into(), worker);
    fixture.server.persist(None, true).unwrap();
    drop(take_journal());
    let began = Instant::now();
    let error = fixture
        .server
        .terminate(None, &wlr_platform::StopToken::default())
        .unwrap_err()
        .to_string();
    let elapsed = began.elapsed();
    assert!(elapsed >= SHUTDOWN_GRACE, "{elapsed:?}");
    assert!(error.contains("forced manager exit"), "{error}");
    assert!(
        error.contains("all owned processes reaped: true"),
        "{error}"
    );
    assert_killed(&fixture.server.active["A"]);
    // Unconfirmed cleanup keeps the marker: the next start takes recovery.
    let saved: Value =
        serde_json::from_slice(&fixture.server.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(saved["runtime_active"], true);

    let phases = take_stop_phases();
    assert_escalated_stop_within_its_limits(&phases, Duration::ZERO);
    let names: Vec<_> = phases
        .iter()
        .map(|line| line["phase"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "shutdown-begin",
            "grace-end",
            "escalated",
            "reap-end",
            "audio-released",
            "observers-closed",
            "durable-save-begin",
            "durable-save-end",
        ]
    );
    assert_eq!(phases[1]["clean"], false);
    assert_eq!(phases[2]["kill_ok"], true);
    assert_eq!(phases[3]["reaped"], true);
    assert_eq!(phases[4]["detached"], 0);
    assert_eq!(phases[5]["detached"], 0);
    assert_eq!(phases[7]["ok"], true);
    let elapsed_ms: Vec<_> = phases
        .iter()
        .map(|line| line["elapsed_ms"].as_u64().unwrap())
        .collect();
    assert!(elapsed_ms.is_sorted(), "{elapsed_ms:?}");
}

#[test]
fn escalation_detaches_two_stuck_controller_audio_slots_within_the_stop_bound() {
    let mut fixture = Fixture::new();
    let a = fixture.assignment("A");
    let b = fixture.assignment("B");
    let (audio_a, release_a) = AudioOutput::cpu_stuck_actor();
    let (audio_b, release_b) = AudioOutput::cpu_stuck_actor();
    fixture.server.audio.insert(
        "A".into(),
        controller_audio::Slot::test_live(audio_a, &a.project, None, 1),
    );
    fixture.server.audio.insert(
        "B".into(),
        controller_audio::Slot::test_live(audio_b, &b.project, None, 2),
    );
    fixture.install(vec![a, b]);
    let (worker, _peer) = fixture.hung_worker("A");
    fixture.server.active.insert("A".into(), worker);
    fixture.server.persist(None, true).unwrap();

    drop(take_journal());
    let error = fixture
        .server
        .terminate(None, &wlr_platform::StopToken::default())
        .unwrap_err();
    drop([release_a, release_b]);

    assert!(
        error.to_string().contains("forced manager exit"),
        "{error:#}"
    );
    assert!(fixture.server.audio.is_empty());
    let phases = take_stop_phases();
    assert_escalated_stop_within_its_limits(&phases, AudioOutput::DROP_JOIN_BOUND);
    let release = phases
        .iter()
        .find(|line| line["phase"] == "audio-released")
        .unwrap();
    assert_eq!(release["detached"], 2);
}

#[test]
fn panicked_stopping_audio_actor_prevents_quiescence_certificate() {
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("A");
    let slot = controller_audio::Slot::test_live(
        AudioOutput::cpu_panicked_actor(),
        &assignment.project,
        None,
        1,
    );
    fixture.install(vec![assignment]);
    let server = &mut fixture.server;
    server.audio.insert("A".into(), slot);
    server.persist(None, true).unwrap();
    let saved = server.store.read().unwrap().unwrap();
    let (stream, _peer) = UnixStream::pair().unwrap();
    server.quiesce = Some(Quiesce {
        id: 1,
        stream,
        saved: Some(serde_json::from_slice(&saved).unwrap()),
        from_revision: server.revision,
    });

    let error = server
        .terminate(None, &wlr_platform::StopToken::default())
        .unwrap_err();
    assert!(format!("{error:#}").contains("audio actor"), "{error:#}");
    assert!(server.audio.is_empty());
    let after = server.store.read().unwrap().unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&after).unwrap()["runtime_active"],
        true
    );
    assert_eq!(after, saved);
}

#[test]
fn panicked_stopping_audio_actor_records_independent_output_failure() {
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("A");
    let slot = controller_audio::Slot::test_live(
        AudioOutput::cpu_panicked_actor(),
        &assignment.project,
        None,
        1,
    );
    fixture.install(vec![assignment]);
    let server = &mut fixture.server;
    server.audio.insert("A".into(), slot);
    server.stop_all_controller_audio();

    let deadline = Instant::now() + Duration::from_secs(1);
    while !server.audio.is_empty() {
        server.poll_controller_audio().unwrap();
        assert!(Instant::now() < deadline, "test audio actor did not retire");
        thread::yield_now();
    }

    let problem = server.recovery_requirement("A").unwrap();
    assert_eq!(
        problem.code,
        wlr_control::protocol::ProblemCode::AudioFailed
    );
    assert!(server.store_owed);
}

#[cfg(target_os = "linux")]
#[test]
fn detached_observer_prevents_quiescence_certificate() {
    let mut fixture = Fixture::new();
    let server = &mut fixture.server;
    server.persist(None, true).unwrap();
    let saved = server.store.read().unwrap().unwrap();
    let (stream, _peer) = UnixStream::pair().unwrap();
    server.quiesce = Some(Quiesce {
        id: 1,
        stream,
        saved: Some(serde_json::from_slice(&saved).unwrap()),
        from_revision: server.revision,
    });
    let (stop, _stop_peer) = UnixStream::pair().unwrap();
    let (release, blocked) = mpsc::channel::<()>();
    server.media = Some(media_source::Source::with_thread(
        stop,
        thread::spawn(move || {
            let _ = blocked.recv();
        }),
    ));

    drop(take_journal());
    let result = server.terminate(None, &wlr_platform::StopToken::default());
    drop(release);

    let error = result.unwrap_err();
    assert!(
        error.to_string().contains("observers detached (1)"),
        "{error:#}"
    );
    assert!(server.media.is_none());
    let after = server.store.read().unwrap().unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&after).unwrap()["runtime_active"],
        true
    );
    assert_eq!(after, saved);
    let phases = take_stop_phases();
    let closed = phases.last().unwrap();
    assert_eq!(closed["phase"], "observers-closed");
    assert_eq!(closed["detached"], 1);
}

#[cfg(target_os = "linux")]
const CONTROLLED_OUTPUT_FAILURE: &str = "controlled output failure before manager shutdown";

#[cfg(target_os = "linux")]
const CONTENT_FAILURE_ON_STOP: &str = "scene.json: invalid content: asset not found in wallpapers/night-city/textures/window-glow.png";

#[cfg(target_os = "linux")]
fn waiting_candidate(mode: &str, fenced: bool, stdin: Stdio, stream: UnixStream) -> Fixture {
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("A");
    fixture.install(vec![assignment.clone()]);
    fixture.server.enabled.insert("A".into());

    let mut worker = fixture.owned_child_worker("A", mode, stdin, stream);
    worker.ticket = fixture
        .server
        .state
        .begin(assignment, Instant::now())
        .unwrap();
    worker.stage = Stage::Waiting;
    let ticket = worker.ticket;
    if fenced {
        fixture
            .server
            .recovery
            .test_hold_removable_generation("A", ticket, &fixture.root);
    } else {
        fixture
            .server
            .recovery
            .test_hold_unfenced_generation("A", ticket);
    }
    fixture.server.candidates.insert("A".into(), worker);
    fixture.server.persist(None, true).unwrap();
    fixture
}

#[cfg(target_os = "linux")]
#[test]
fn fenced_active_stop_rearms_the_grace_deadline() {
    let mut fixture = Fixture::new();
    fixture.install(vec![fixture.assignment("A")]);
    let (mut worker, mut peer) = fixture.hung_worker("A");
    let server = &mut fixture.server;
    server
        .recovery
        .test_hold_removable_generation("A", worker.ticket, &fixture.root);
    assert!(server.recovery.fenced(worker.ticket));
    stop_worker(&mut worker, crate::manager_runtime::leave::Leave::test()).unwrap();
    peer.set_nonblocking(true).unwrap();
    let read_stop_commands = |peer: &mut UnixStream| {
        let mut count = 0;
        for line in std::io::BufReader::new(peer).lines() {
            match line {
                Ok(line) => {
                    let command: Value = serde_json::from_str(&line).unwrap();
                    assert_eq!(command["command"], "stop");
                    count += 1;
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) => panic!("reading stop commands: {error}"),
            }
        }
        count
    };
    assert_eq!(read_stop_commands(&mut peer), 1);
    worker.deadline = Some(Instant::now() - Duration::from_secs(1));
    server.active.insert("A".into(), worker);
    server.persist(None, true).unwrap();

    for poll in 0..4 {
        server.poll().unwrap();
        // Take the failure so an identical cleanup refusal on a later poll
        // is visible even though the journal deduplicates it.
        let refusal = server
            .state
            .outputs
            .get_mut("A")
            .unwrap()
            .last_failure
            .take();
        assert_eq!(
            (refusal.is_some(), read_stop_commands(&mut peer)),
            if poll == 0 { (true, 1) } else { (false, 0) }
        );
        assert!(
            !server.output_requires_recovery("A"),
            "its scope may still tell"
        );
        assert!(server.active["A"].exit.is_none());
    }
}

/// The stop signal can end a worker after the stop drained its channel and
/// before its `stop` command is written: the write then meets a peer that no
/// longer receives. That is the worker's retirement, not a failure of the
/// output (decision `manager/stop-to-gone-worker-not-failure`). A peer that
/// shut its receiving side gives the stop exactly that view: an open channel
/// when it drains, a refused write after the signal.
#[test]
fn stopping_a_worker_that_hangs_up_after_the_signal_retires_it_without_failure() {
    let mut fixture = Fixture::new();
    let (mut worker, peer) = fixture.hung_worker("A");
    peer.shutdown(std::net::Shutdown::Read).unwrap();
    let mut failures = OutputFailures::default();
    stop_output_worker(
        &mut worker,
        crate::manager_runtime::leave::Leave::test(),
        &mut failures,
    );
    assert_eq!(failures.failures, BTreeMap::new());
    assert_eq!(
        failures.workers.get("A"),
        Some(&BTreeSet::from([worker.ticket.request]))
    );
    assert_eq!(worker.stage, Stage::Retiring);
    assert!(worker.stop_error.is_none());
    assert!(!worker.closed);
}

pub(super) fn kill_deadline(worker: &Worker) -> Instant {
    let WorkerStop::Requested { kill_at } = worker.stop else {
        panic!("worker stop must be pending");
    };
    kill_at
}

pub(super) fn expire_kill_deadline(worker: &mut Worker) {
    let WorkerStop::Requested { kill_at } = &mut worker.stop else {
        panic!("worker stop must be pending");
    };
    *kill_at = Instant::now() - Duration::from_secs(1);
}

#[test]
fn unscoped_active_stop_escalates_and_reports_failure_once() {
    let mut fixture = Fixture::new();
    fixture.install(vec![fixture.assignment("A")]);
    let (mut worker, mut peer) = fixture.hung_worker("A");
    let ticket = worker.ticket;
    let server = &mut fixture.server;
    server.recovery.test_hold_unfenced_generation("A", ticket);
    stop_worker(&mut worker, crate::manager_runtime::leave::Leave::test()).unwrap();
    expect_stop_command(&mut peer);
    expire_kill_deadline(&mut worker);
    server.active.insert("A".into(), worker);
    server.persist(None, true).unwrap();

    drop(take_journal());
    let reap_by = Instant::now() + Duration::from_secs(2);
    loop {
        server.poll().unwrap();
        if !server.active.contains_key("A") {
            break;
        }
        assert!(Instant::now() < reap_by, "active worker was not reaped");
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(server.quarantine.len(), 1);
    let worker = &mut server.quarantine[0];
    assert_killed(worker);
    assert!(worker.clean.is_none());
    assert!(worker.stop == WorkerStop::Escalated);
    assert!(
        worker.deadline.is_none(),
        "escalation consumed the deadline"
    );
    worker.stop_error = Some("original stop diagnostic".into());
    stop_worker(worker, crate::manager_runtime::leave::Leave::test()).unwrap();
    assert!(worker.stop == WorkerStop::Escalated);
    assert!(worker.deadline.is_none(), "repeat stop must stay a no-op");
    assert_eq!(
        worker.stop_error.as_deref(),
        Some("original stop diagnostic")
    );
    worker.deadline = Some(Instant::now() - Duration::from_secs(1));

    let saved = server.store.read().unwrap().unwrap();
    for _ in 0..3 {
        server.poll().unwrap();
    }
    let lines = take_journal();
    assert_eq!(lines.len(), 1, "expected one worker failure: {lines:?}");
    assert!(lines[0].contains("owned active worker deadline elapsed"));
    assert!(server.output_requires_recovery("A"));
    let failure = server.state.outputs["A"].last_failure.as_ref().unwrap();
    assert_eq!(failure.code, ProblemCode::CleanupUnconfirmed);
    assert_eq!(server.store.read().unwrap().unwrap(), saved);
}

fn stopping_unscoped_active_worker() -> (Fixture, UnixStream) {
    let mut fixture = Fixture::new();
    fixture.install(vec![fixture.assignment("A")]);
    let (mut worker, mut peer) = fixture.hung_worker("A");
    let server = &mut fixture.server;
    server
        .recovery
        .test_hold_unfenced_generation("A", worker.ticket);
    stop_worker(&mut worker, crate::manager_runtime::leave::Leave::test()).unwrap();
    expect_stop_command(&mut peer);
    server.active.insert("A".into(), worker);
    server.persist(None, true).unwrap();
    (fixture, peer)
}

fn reap_stopped_active_worker(server: &mut Server) -> &Worker {
    let reap_by = Instant::now() + Duration::from_secs(2);
    loop {
        server.poll().unwrap();
        if !server.active.contains_key("A") {
            break;
        }
        assert!(Instant::now() < reap_by, "active worker was not reaped");
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(server.quarantine.len(), 1);
    let worker = &server.quarantine[0];
    assert_killed(worker);
    worker
}

fn assert_saved_stop_failure(server: &mut Server, revision: u64, reason: &str) {
    let failure = server.state.outputs["A"].last_failure.as_ref().unwrap();
    assert_eq!(failure.code, ProblemCode::CleanupUnconfirmed);
    let message = failure.message.as_deref().unwrap();
    assert!(message.contains(reason), "{message}");
    assert_eq!(server.revision, revision + 1);

    let saved = server.store.read().unwrap().unwrap();
    let state: Value = serde_json::from_slice(&saved).unwrap();
    assert_eq!(state["failures"]["A"]["message"], message);
    for _ in 0..3 {
        server.poll().unwrap();
    }
    assert_eq!(server.store.read().unwrap().unwrap(), saved);
    assert!(take_journal().is_empty(), "stop failure was reported again");
}

#[test]
fn unscoped_stop_escalates_after_cleanup_unconfirmed_receipt() {
    let (mut fixture, mut peer) = stopping_unscoped_active_worker();
    let server = &mut fixture.server;
    let worker = &server.active["A"];
    let kill_at = kill_deadline(worker);
    send(
        &mut peer,
        &json!({"event":"cleanup-unconfirmed","request":worker.ticket.request,
            "error":"worker could not confirm cleanup"}),
    )
    .unwrap();
    server.poll().unwrap();

    let worker = server.active.get_mut("A").unwrap();
    assert_eq!(worker.stage, Stage::CleanupUnconfirmed);
    assert!(worker.deadline.is_none());
    assert_eq!(kill_deadline(worker), kill_at);
    expire_kill_deadline(worker);
    assert_eq!(reap_stopped_active_worker(server).clean, Some(false));
}

#[test]
fn unscoped_repeated_stop_keeps_the_first_escalation_deadline() {
    let (mut fixture, mut peer) = stopping_unscoped_active_worker();
    let server = &mut fixture.server;
    let worker = server.active.get_mut("A").unwrap();
    let kill_at = kill_deadline(worker);
    worker.deadline = Some(Instant::now() - Duration::from_secs(1));
    stop_worker(worker, crate::manager_runtime::leave::Leave::test()).unwrap();
    expect_stop_command(&mut peer);
    assert!(
        worker
            .deadline
            .is_some_and(|deadline| deadline > Instant::now())
    );
    assert_eq!(kill_deadline(worker), kill_at);

    expire_kill_deadline(worker);
    assert!(reap_stopped_active_worker(server).clean.is_none());
}

#[test]
fn unscoped_worker_exit_at_sigkill_is_a_normal_retirement() {
    let mut fixture = Fixture::new();
    fixture.install(vec![fixture.assignment("A")]);
    let (mut worker, mut peer) = fixture.cpu_worker("A");
    let server = &mut fixture.server;
    server
        .recovery
        .test_hold_unfenced_generation("A", worker.ticket);
    server.state.outputs.get_mut("A").unwrap().running = true;
    stop_worker(&mut worker, crate::manager_runtime::leave::Leave::test()).unwrap();
    expect_stop_command(&mut peer);
    server.active.insert("A".into(), worker);
    server.persist(None, true).unwrap();

    let worker = server.active.get_mut("A").unwrap();
    let reap_by = Instant::now() + Duration::from_secs(2);
    let exit = loop {
        if let Some(exit) = worker.owned.try_wait().unwrap() {
            break exit;
        }
        assert!(
            Instant::now() < reap_by,
            "active worker did not exit after SIGTERM"
        );
        thread::sleep(Duration::from_millis(5));
    };
    assert!(exit.success());
    assert!(worker.exit.is_none());
    send(
        &mut peer,
        &json!({"event":"retired","request":worker.ticket.request,"clean":true,"ok":true}),
    )
    .unwrap();

    drop(take_journal());
    // Exercise the race after the first read. A full poll would already
    // observe this exit before reaching the escalation attempt.
    let kill = server
        .recovery
        .bound_root_stop(worker, Instant::now() + WORKER_STOP_GRACE);
    assert_eq!(kill, RootKill::Exited(Some(exit)));
    assert!(!worker.settle_root_kill(kill));
    assert_eq!(worker.exit, Some(exit));
    assert_eq!(worker.clean, Some(true));
    server.poll().unwrap();

    assert!(server.active.is_empty());
    assert!(server.quarantine.is_empty());
    let output = &server.state.outputs["A"];
    assert!(!output.running);
    assert!(output.last_failure.is_none());
    assert!(server.launch_stop("A").is_none());
    assert!(take_journal().is_empty());
}

#[test]
fn unscoped_stop_retries_failed_sigkill_and_saves_failure_once() {
    let (mut fixture, _peer) = stopping_unscoped_active_worker();
    let server = &mut fixture.server;
    let revision = server.revision;
    let worker = server.active.get_mut("A").unwrap();
    worker.owned.fail_force_kill_for_test(1);
    let before_attempt = Instant::now();
    expire_kill_deadline(worker);

    drop(take_journal());
    server.poll().unwrap();
    let worker = server.active.get_mut("A").unwrap();
    let retry_at = kill_deadline(worker);
    assert!(retry_at >= before_attempt + WORKER_KILL_RETRY_DELAY);
    assert_eq!(
        worker.kill_overdue_root(retry_at - Duration::from_millis(1)),
        RootKill::NotDue
    );
    assert!(worker.owned.try_wait().unwrap().is_none());
    let lines = take_journal();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("retrying SIGKILL"));
    assert!(lines[0].contains("injected force_kill failure"));
    assert!(server.state.outputs["A"].last_failure.is_none());
    assert_eq!(server.revision, revision);

    expire_kill_deadline(server.active.get_mut("A").unwrap());
    assert!(reap_stopped_active_worker(server).clean.is_none());
    let lines = take_journal();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("owned active worker deadline elapsed"));
    assert_saved_stop_failure(server, revision, "injected force_kill failure");
}

#[cfg(target_os = "linux")]
#[test]
fn failed_sigkill_then_clean_exit_fails_removal_once() {
    use wlr_control::protocol::{RejectedCode, Reply, TransactionPhase};

    const OUTPUT: &str = "A";
    for request in [
        Request::Stop {
            outputs: outputs(Some(OUTPUT)),
        },
        changes::show_nothing(&[OUTPUT]),
    ] {
        let mut fixture = Fixture::new();
        fixture.install(vec![fixture.scene_assignment(OUTPUT)]);
        let (mut release, gate) = UnixStream::pair().unwrap();
        let (worker, mut peer) = fixture.cpu_worker_with_exit_gate(OUTPUT, gate);
        let ticket = worker.ticket;
        let server = &mut fixture.server;
        server.enabled.insert(OUTPUT.into());
        server.state.outputs.get_mut(OUTPUT).unwrap().running = true;
        server
            .recovery
            .test_hold_unfenced_generation(OUTPUT, ticket);
        server.active.insert(OUTPUT.into(), worker);

        let reply = run_accepted(server, request).unwrap();
        let ServerFrame::Result {
            reply: Reply::Accepted { revision, .. } | Reply::Changed { revision, .. },
            ..
        } = reply
        else {
            panic!("expected accepted removal, got {reply:?}");
        };
        expect_stop_command(&mut peer);
        assert!(transaction_events(server).is_empty());

        let worker = server.active.get_mut(OUTPUT).unwrap();
        worker.owned.fail_force_kill_for_test(1);
        expire_kill_deadline(worker);
        server.poll().unwrap();

        let failed_removal = transaction_events(server);
        let worker = server.active.get_mut(OUTPUT).unwrap();
        assert!(worker.exit.is_none());
        assert!(worker.stop_failures.kill.is_some());
        release.write_all(&[1]).unwrap();
        wait_for_cpu_worker_exit(worker);
        assert!(worker.exit.unwrap().success());
        send(
            &mut peer,
            &json!({"event":"retired","request":ticket.request,"clean":true,"ok":true}),
        )
        .unwrap();
        for _ in 0..3 {
            server.poll().unwrap();
        }

        assert!(!server.active.contains_key(OUTPUT));
        assert!(!server.recovery.has_generation(ticket.request));
        let events = transaction_events(server);
        assert_eq!(events, failed_removal);
        assert!(
            server.state.outputs[OUTPUT]
                .last_failure
                .as_ref()
                .and_then(|problem| problem.message.as_deref())
                .is_some_and(|reason| reason.contains("injected force_kill failure"))
        );
        assert!(
            matches!(
                events.as_slice(),
                [Event::Transaction {
                    output,
                    phase: TransactionPhase::Failed,
                    revision: failed_revision,
                    code: Some(RejectedCode::ActivationFailed),
                    message: Some(message),
                    applied: None,
                }] if output == OUTPUT && *failed_revision == revision
                    && message.contains("injected force_kill failure")
            ),
            "{events:?}"
        );
    }
}

#[test]
fn unscoped_active_stop_reports_protocol_error_before_reap() {
    let (mut fixture, mut peer) = stopping_unscoped_active_worker();
    let server = &mut fixture.server;
    let revision = server.revision;
    let worker = &server.active["A"];
    let kill_at = kill_deadline(worker);
    let wrong_request = json!({"event":"retired","request":worker.ticket.request + 1,"clean":true});
    let reason = "visual worker request mismatch";

    drop(take_journal());
    send(&mut peer, &wrong_request).unwrap();
    server.poll().unwrap();
    let lines = take_journal();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains(reason), "{lines:?}");
    assert!(lines[0].contains("(observing worker stop)"), "{lines:?}");
    assert!(server.active["A"].exit.is_none());
    assert!(server.state.outputs["A"].last_failure.is_none());
    assert_eq!(server.revision, revision);

    send(&mut peer, &wrong_request).unwrap();
    server.poll().unwrap();
    let worker = server.active.get_mut("A").unwrap();
    assert_eq!(kill_deadline(worker), kill_at);
    expire_kill_deadline(worker);
    assert!(reap_stopped_active_worker(server).clean.is_none());
    let lines = take_journal();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("owned active worker deadline elapsed"));
    assert_saved_stop_failure(server, revision, reason);
}

#[cfg(target_os = "linux")]
#[test]
fn unscoped_closed_candidate_reports_refusal_after_sigkill_retry() {
    let (stream, mut peer) = UnixStream::pair().unwrap();
    let mut fixture = waiting_candidate("hung", false, Stdio::null(), stream);
    let server = &mut fixture.server;
    // Its stop is the subject here, not what starts next.
    server.enabled.remove("A");
    let revision = server.revision;
    let worker = server.candidates.get_mut("A").unwrap();
    stop_worker(worker, crate::manager_runtime::leave::Leave::test()).unwrap();
    expect_stop_command(&mut peer);
    server.recovery.note(worker);
    worker.owned.fail_force_kill_for_test(1);
    expire_kill_deadline(worker);

    drop(take_journal());
    server.poll().unwrap();
    let retry = take_journal();
    assert_eq!(retry.len(), 1, "{retry:?}");
    assert!(retry[0].contains("retrying SIGKILL"));
    assert!(server.state.outputs["A"].last_failure.is_none());

    expire_kill_deadline(server.candidates.get_mut("A").unwrap());
    let reap_by = Instant::now() + Duration::from_secs(2);
    loop {
        server.poll().unwrap();
        if !server.candidates.contains_key("A") {
            break;
        }
        assert!(Instant::now() < reap_by, "candidate was not reaped");
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(server.quarantine.len(), 1);
    assert_killed(&server.quarantine[0]);
    let refusal = take_journal();
    assert_eq!(refusal.len(), 1, "{refusal:?}");
    assert!(refusal[0].contains("owned worker retirement deadline elapsed"));
    assert!(refusal[0].contains("retiring superseded process"));
    assert_saved_stop_failure(server, revision, "injected force_kill failure");
}

#[cfg(target_os = "linux")]
#[test]
fn unscoped_closed_candidate_reports_protocol_error_after_escalation() {
    let (stream, mut peer) = UnixStream::pair().unwrap();
    let mut fixture = waiting_candidate("hung", false, Stdio::null(), stream);
    let server = &mut fixture.server;
    // Its stop is the subject here, not what starts next.
    server.enabled.remove("A");
    let revision = server.revision;
    let worker = server.candidates.get_mut("A").unwrap();
    let request = worker.ticket.request;
    stop_worker(worker, crate::manager_runtime::leave::Leave::test()).unwrap();
    expect_stop_command(&mut peer);
    server.recovery.note(worker);
    expire_kill_deadline(worker);

    drop(take_journal());
    server.poll().unwrap();
    let lines = take_journal();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("owned worker retirement deadline elapsed"));
    assert!(lines[0].contains("retiring superseded process"));
    assert!(server.candidates["A"].stop == WorkerStop::Escalated);
    assert_eq!(server.candidates["A"].stage, Stage::Failed);
    assert!(server.state.outputs["A"].last_failure.is_none());
    assert_eq!(server.revision, revision);

    send(
        &mut peer,
        &json!({"event":"retired","request":request + 1,"clean":true}),
    )
    .unwrap();
    let reap_by = Instant::now() + Duration::from_secs(2);
    loop {
        server.poll().unwrap();
        if !server.candidates.contains_key("A") {
            break;
        }
        assert!(Instant::now() < reap_by, "candidate was not reaped");
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(server.quarantine.len(), 1);
    assert_killed(&server.quarantine[0]);
    let reason = "worker receipt request mismatch";
    let lines = take_journal();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains(reason), "{lines:?}");
    assert_saved_stop_failure(server, revision, reason);
}

#[cfg(target_os = "linux")]
#[test]
fn unscoped_closed_candidate_stop_escalates_and_releases_candidate_slot() {
    use wlr_control::protocol::{Event, RejectedCode, Reply, TransactionPhase};

    let (stream, mut peer) = UnixStream::pair().unwrap();
    let mut fixture = waiting_candidate("hung", false, Stdio::null(), stream);
    let mut replacement = fixture.scene_assignment("A-next");
    replacement.output = "A".into();
    let server = &mut fixture.server;
    server.engine = super::control_tests::recording_engine(&fixture.root);
    let ticket = server.candidates["A"].ticket;
    let superseded_revision = server.revision;
    server.owe_transactions(&["A".to_owned()].into());
    let reply = run_accepted(server, changes::choose(std::slice::from_ref(&replacement))).unwrap();
    let ServerFrame::Result {
        reply: Reply::Changed { revision, .. },
        ..
    } = reply
    else {
        panic!("expected replacement Apply to be accepted, got {reply:?}");
    };
    assert!(revision > superseded_revision);
    assert!(server.launch_owed_for("A"));
    assert_eq!(server.rejections.owed("A"), Some(revision));
    let worker = server.candidates.get_mut("A").unwrap();
    assert_eq!(worker.ticket, ticket);
    assert_eq!(worker.stage, Stage::Retiring);
    expect_stop_command(&mut peer);
    server.recovery.note(worker);
    assert!(server.recovery.closed(ticket));
    expire_kill_deadline(worker);

    drop(take_journal());
    let reap_by = Instant::now() + Duration::from_secs(2);
    loop {
        server.poll().unwrap();
        if !server.candidates.contains_key("A") {
            break;
        }
        assert!(
            Instant::now() < reap_by,
            "superseded candidate was not reaped"
        );
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(server.quarantine.len(), 1);
    let worker = &server.quarantine[0];
    assert_eq!(worker.ticket, ticket);
    assert_killed(worker);
    assert!(worker.clean.is_none());
    assert!(server.output_requires_recovery("A"));
    let failure = server.state.outputs["A"].last_failure.as_ref().unwrap();
    assert_eq!(failure.code, ProblemCode::CleanupUnconfirmed);
    let saved = server.store.read().unwrap().unwrap();

    // The quarantined generation still holds the output. The accepted
    // replacement needs explicit recovery before it can be shown.
    assert!(!server.candidates.contains_key("A"));
    assert!(!server.active.contains_key("A"));
    assert!(server.recovery.has_generation(ticket.request));
    assert_eq!(server.desired["A"], replacement);
    let events = transaction_events(server);
    assert!(
        matches!(
            events.as_slice(),
            [
                Event::Transaction {
                    output: old_output,
                    phase: TransactionPhase::Failed,
                    revision: old_revision,
                    code: Some(RejectedCode::Superseded),
                    ..
                },
                Event::Transaction {
                    output,
                    phase: TransactionPhase::Failed,
                    revision: failed_revision,
                    code: Some(RejectedCode::RecoveryRequired),
                    ..
                },
            ] if old_output == "A" && *old_revision == superseded_revision
                && output == "A" && *failed_revision == revision
        ),
        "{events:?}"
    );
    assert!(server.launch_owed_for("A"));
    assert_eq!(server.rejections.owed("A"), None);

    for _ in 0..2 {
        server.poll().unwrap();
        assert_eq!(transaction_events(server), events);
    }
    assert_eq!(server.store.read().unwrap().unwrap(), saved);
    let lines = take_journal();
    assert_eq!(lines.len(), 1, "expected one worker failure: {lines:?}");
    assert!(lines[0].contains("owned worker retirement deadline elapsed"));
}

#[cfg(target_os = "linux")]
#[test]
fn superseded_oom_receipt_does_not_leave_successor_owed() {
    superseded_oom_receipt(false);
}

#[cfg(target_os = "linux")]
#[test]
fn superseded_oom_receipt_starts_successor_after_timely_reap() {
    superseded_oom_receipt(true);
}

#[cfg(target_os = "linux")]
#[test]
fn superseded_oom_candidate_fails_successor_when_sigkill_keeps_failing() {
    use group_runtime::transitions::seam;
    use wlr_control::protocol::{RejectedCode, Reply, TransactionPhase};

    const OUTPUT: &str = "A";
    let (stream, mut peer) = UnixStream::pair().unwrap();
    let (mut fixture, release) = {
        let (release, gate) = UnixStream::pair().unwrap();
        let fixture = waiting_candidate(
            "wait-for-release-on-stop",
            false,
            Stdio::from(OwnedFd::from(gate)),
            stream,
        );
        (fixture, release)
    };
    // As the settings resolve a page.
    fixture.server.desired.get_mut(OUTPUT).unwrap().web = Some(Default::default());
    let project = &fixture.server.desired[OUTPUT].project;
    fs::write(
        project.join("project.json"),
        br#"{"type":"web","file":"index.html"}"#,
    )
    .unwrap();
    fs::write(project.join("index.html"), b"<html></html>").unwrap();
    let mut replacement = fixture.scene_assignment("A-next");
    replacement.output = OUTPUT.into();
    fixture.server.set_test_volume(&replacement, 0, false);

    seam::record_separate_starts();
    let server = &mut fixture.server;
    let ticket = server.candidates[OUTPUT].ticket;
    let reply = run_accepted(server, changes::choose(std::slice::from_ref(&replacement))).unwrap();
    let ServerFrame::Result {
        reply: Reply::Changed { revision, .. },
        ..
    } = reply
    else {
        panic!("expected accepted replacement, got {reply:?}");
    };
    expect_stop_command(&mut peer);
    let worker = server.candidates.get_mut(OUTPUT).unwrap();
    worker.owned.fail_force_kill_for_test(usize::MAX);
    send(
        &mut peer,
        &json!({"event":"retired","request":ticket.request,"clean":true,"ok":false,
            "exhausted":"memory"}),
    )
    .unwrap();
    server.poll().unwrap();
    assert!(server.candidates[OUTPUT].reported_clean_exhaustion());
    assert!(server.launch_owed_for(OUTPUT));
    assert_eq!(server.rejections.owed(OUTPUT), Some(revision));
    assert!(transaction_events(server).is_empty());

    let worker = server.candidates.get_mut(OUTPUT).unwrap();
    expire_kill_deadline(worker);
    worker.deadline = Some(kill_deadline(worker));
    server.poll().unwrap();
    let events = transaction_events(server);
    assert!(
        matches!(
            events.as_slice(),
            [Event::Transaction {
                output,
                phase: TransactionPhase::Failed,
                revision: failed_revision,
                code: Some(RejectedCode::RecoveryRequired),
                applied: None,
                ..
            }] if output == OUTPUT && *failed_revision == revision
        ),
        "{events:?}"
    );
    assert_eq!(server.rejections.owed(OUTPUT), None);
    assert!(server.launch_owed_for(OUTPUT));
    for _ in 0..3 {
        let [worker] = server.quarantine.as_mut_slice() else {
            panic!("expected the unreaped OOM candidate in quarantine");
        };
        assert_eq!(worker.ticket, ticket);
        assert!(worker.exit.is_none());
        expire_kill_deadline(worker);
        server.poll().unwrap();
        assert_eq!(transaction_events(server), events);
    }
    let failure = server.recovery_requirement(OUTPUT).unwrap();
    assert_eq!(
        server.state.outputs[OUTPUT].last_failure.as_ref(),
        Some(failure)
    );
    assert_eq!(failure.code, ProblemCode::ResourceExhausted);
    assert!(
        failure
            .message
            .as_deref()
            .unwrap()
            .contains("injected force_kill failure")
    );
    assert!(server.recovery.has_generation(ticket.request));

    drop(release);
    wait_for_cpu_worker_exit(&mut server.quarantine[0]);
    server.poll().unwrap();
    assert!(server.quarantine.is_empty());
    assert!(!server.recovery.has_generation(ticket.request));
    // Its end is proven late: the change has failed, the wallpaper still comes.
    assert!(!server.output_requires_recovery(OUTPUT));
    assert_eq!(transaction_events(server), events);
    assert_eq!(seam::separate_starts().len(), 1);
}

#[cfg(target_os = "linux")]
fn superseded_oom_receipt(reap_before_deadline: bool) {
    use group_runtime::transitions::seam;
    use wlr_control::protocol::{Applied, Event, RejectedCode, Reply, TransactionPhase};

    const OUTPUT: &str = "A";
    let (stream, mut peer) = UnixStream::pair().unwrap();
    let (release, exit_gate) = UnixStream::pair().unwrap();
    let mut fixture = waiting_candidate(
        "wait-for-release-on-stop",
        false,
        Stdio::from(OwnedFd::from(exit_gate)),
        stream,
    );
    // As the settings resolve a page.
    fixture.server.desired.get_mut(OUTPUT).unwrap().web = Some(Default::default());
    let project = &fixture.server.desired[OUTPUT].project;
    fs::write(
        project.join("project.json"),
        br#"{"type":"web","file":"index.html"}"#,
    )
    .unwrap();
    fs::write(project.join("index.html"), b"<html></html>").unwrap();
    let mut replacement = fixture.scene_assignment("A-next");
    replacement.output = OUTPUT.into();

    seam::record_separate_starts();
    let server = &mut fixture.server;
    let ticket = server.candidates[OUTPUT].ticket;
    let old_revision = server.revision;
    server.owe_transactions(&[OUTPUT.to_owned()].into());
    let reply = run_accepted(server, changes::choose(std::slice::from_ref(&replacement))).unwrap();
    let ServerFrame::Result {
        reply: Reply::Changed { revision, .. },
        ..
    } = reply
    else {
        panic!("expected replacement Apply to be accepted, got {reply:?}");
    };
    assert!(revision > old_revision);
    expect_stop_command(&mut peer);
    let superseded = Event::Transaction {
        output: OUTPUT.into(),
        revision: old_revision,
        phase: TransactionPhase::Failed,
        code: Some(RejectedCode::Superseded),
        message: Some(format!(
            "superseded by a newer change (revision {revision})"
        )),
        applied: None,
    };
    let last_rejected = server.rejections.wire(OUTPUT);
    send(
        &mut peer,
        &json!({"event":"retired","request":ticket.request,"clean":true,"ok":false,
            "exhausted":"memory"}),
    )
    .unwrap();
    server.poll().unwrap();
    let worker = &server.candidates[OUTPUT];
    assert_eq!(worker.ticket, ticket);
    assert!(worker.reported_clean_exhaustion());
    assert!(worker.exit.is_none());
    assert!(server.recovery.closed(ticket));
    assert!(seam::separate_starts().is_empty());
    assert!(server.launch_owed_for(OUTPUT));
    assert_eq!(server.rejections.owed(OUTPUT), Some(revision));
    assert_eq!(
        transaction_events(server).as_slice(),
        std::slice::from_ref(&superseded)
    );

    let _successor_peer;
    let terminal = if reap_before_deadline {
        drop(release);
        let reap_by = Instant::now() + Duration::from_secs(2);
        while server.candidates.contains_key(OUTPUT) {
            server.poll().unwrap();
            assert!(
                Instant::now() < reap_by,
                "superseded candidate was not reaped"
            );
            thread::sleep(Duration::from_millis(5));
        }
        assert!(!server.recovery.has_generation(ticket.request));
        assert!(server.quarantine.is_empty());
        let starts = seam::separate_starts();
        let [(output, successor)] = starts.as_slice() else {
            panic!("expected one replacement launch after reap, got {starts:?}");
        };
        assert_eq!(output, OUTPUT);
        assert_ne!(successor.request, ticket.request);
        assert_eq!(
            transaction_events(server).as_slice(),
            std::slice::from_ref(&superseded)
        );

        let (mut worker, mut peer) = fixture.cpu_worker(OUTPUT);
        let server = &mut fixture.server;
        worker.ticket = *successor;
        worker.transaction_revision = Some(revision);
        worker.sequence = 0;
        worker.stage = Stage::Waiting;
        server.candidates.insert(OUTPUT.into(), worker);
        let request = successor.request;
        for event in [
            json!({"event":"configuring","request":request,"sequence":1}),
            json!({"event":"prepared","request":request,"sequence":1,"width":1,"height":1,"rgba_bytes":4}),
            json!({"event":"first-present-submitted","request":request,"sequence":1,"confirmation":0}),
            json!({"event":"first-present-submitted","request":request,"sequence":1,"confirmation":1}),
        ] {
            send(&mut peer, &event).unwrap();
            server.poll().unwrap();
        }
        assert_eq!(server.active[OUTPUT].ticket.request, request);
        assert!(!server.output_requires_recovery(OUTPUT));
        _successor_peer = peer;
        Event::Transaction {
            output: OUTPUT.into(),
            revision,
            phase: TransactionPhase::Committed,
            code: None,
            message: None,
            applied: Some(Applied::FirstFrame),
        }
    } else {
        let worker = server.candidates.get_mut(OUTPUT).unwrap();
        expire_kill_deadline(worker);
        worker.deadline = Some(kill_deadline(worker));
        let pid = worker.owned.id();
        OwnedProcess::with_deferred_reap_for_test(pid, || server.poll().unwrap());

        assert!(server.output_requires_recovery(OUTPUT));
        assert_eq!(server.rejections.wire(OUTPUT), last_rejected);
        assert_eq!(server.desired[OUTPUT], replacement);
        assert!(!server.active.contains_key(OUTPUT));
        assert!(!server.candidates.contains_key(OUTPUT));
        assert!(seam::separate_starts().is_empty());
        assert!(server.recovery.has_generation(ticket.request));
        let [held] = server.quarantine.as_mut_slice() else {
            panic!("expected the unreaped worker in quarantine");
        };
        assert_eq!(held.ticket, ticket);
        assert!(held.stop == WorkerStop::Escalated);
        assert!(held.exit.is_none());
        wait_for_cpu_worker_exit(held);
        let reason = server
            .recovery_requirement(OUTPUT)
            .and_then(|problem| problem.message.clone())
            .unwrap();
        // Status names the cause; the event of the refused launch carries
        // the recovery message, like any launch blocked for recovery.
        assert!(reason.contains("owned worker retirement deadline elapsed"));
        Event::Transaction {
            output: OUTPUT.into(),
            revision,
            phase: TransactionPhase::Failed,
            code: Some(RejectedCode::RecoveryRequired),
            message: Some(crate::manager::OutputRecoveryRequired::MESSAGE.into()),
            applied: None,
        }
    };

    let server = &mut fixture.server;
    let expected = [superseded, terminal];
    assert_eq!(transaction_events(server), expected);
    assert_eq!(server.rejections.owed(OUTPUT), None);
    assert_eq!(server.launch_owed_for(OUTPUT), !reap_before_deadline);
    for _ in 0..2 {
        server.poll().unwrap();
        server.settle_transactions();
        assert_eq!(transaction_events(server), expected);
        assert_eq!(
            seam::separate_starts().len(),
            1,
            "the launch waited for the proof"
        );
    }
}

#[test]
fn owed_launch_fails_when_old_single_enters_quarantine() {
    use group_runtime::Launch;
    use wlr_control::protocol::{Event, RejectedCode, Reply, TransactionPhase};

    let mut fixture = Fixture::new();
    fixture.install(vec![fixture.assignment("A")]);
    let (mut old, mut peer) = fixture.cpu_worker("A");
    old.stage = Stage::Retiring;
    let ticket = old.ticket;
    let mut replacement = fixture.scene_assignment("A-next");
    replacement.output = "A".into();
    let server = &mut fixture.server;
    server.engine = super::control_tests::recording_engine(&fixture.root);
    server.enabled.insert("A".into());
    server.recovery.test_hold_unfenced_generation("A", ticket);
    server.active.insert("A".into(), old);

    let reply = run_accepted(server, changes::choose(std::slice::from_ref(&replacement))).unwrap();
    let ServerFrame::Result {
        reply: Reply::Changed { revision, .. },
        ..
    } = reply
    else {
        panic!("expected replacement Apply to be accepted, got {reply:?}");
    };
    let launch = Launch::Output("A".into());
    assert!(server.launches().contains(&launch));
    assert_eq!(server.rejections.owed("A"), Some(revision));
    assert!(!server.output_requires_recovery("A"));
    assert!(transaction_events(server).is_empty());
    let last_rejected = server.rejections.wire("A");

    send(
        &mut peer,
        &json!({"event":"retired","request":ticket.request,"clean":false,"ok":false,
            "error":"controlled cleanup refusal"}),
    )
    .unwrap();
    let old = server.active.get_mut("A").unwrap();
    old.owned.request_stop().unwrap();
    let reap_by = Instant::now() + Duration::from_secs(2);
    while old.owned.try_wait().unwrap().is_none() {
        assert!(Instant::now() < reap_by, "retiring Single did not exit");
        thread::sleep(Duration::from_millis(5));
    }
    server.poll().unwrap();

    let events = transaction_events(server);
    assert!(
        matches!(
            events.as_slice(),
            [Event::Transaction {
                output,
                phase: TransactionPhase::Failed,
                revision: failed_revision,
                code: Some(RejectedCode::RecoveryRequired),
                applied: None,
                ..
            }] if output == "A" && *failed_revision == revision
        ),
        "{events:?}"
    );
    assert!(server.launches().contains(&launch));
    assert_eq!(server.rejections.owed("A"), None);
    for _ in 0..2 {
        server.poll().unwrap();
        assert_eq!(transaction_events(server), events);
    }

    assert_eq!(server.quarantine.len(), 1);
    assert_eq!(server.quarantine[0].ticket, ticket);
    assert_eq!(server.quarantine[0].clean, Some(false));
    assert!(server.quarantine[0].exit.is_some());
    assert!(server.output_requires_recovery("A"));
    assert_eq!(server.desired["A"], replacement);
    assert_eq!(server.rejections.wire("A"), last_rejected);
}

#[test]
fn owed_launch_fails_behind_old_active_when_candidate_is_quarantined() {
    use std::io::{ErrorKind, Read};
    use wlr_control::protocol::{RejectedCode, Reply, TransactionPhase};

    const OUTPUT: &str = "A";
    let mut fixture = Fixture::new();
    let silent_scene = |fixture: &Fixture, project: &str| {
        let mut assignment = fixture.scene_assignment(project);
        assignment.output = OUTPUT.into();
        assignment
    };
    let shown = silent_scene(&fixture, OUTPUT);
    let pending = silent_scene(&fixture, "A-pending");
    let replacement = silent_scene(&fixture, "A-next");
    fixture.install(vec![shown.clone()]);
    let (mut active, mut active_peer) = fixture.cpu_worker(OUTPUT);
    let (candidate, mut candidate_peer) = fixture.cpu_worker(OUTPUT);
    group_runtime::transitions::seam::hand_in_output_candidate(candidate);
    let server = &mut fixture.server;
    server.engine = super::control_tests::recording_engine(&fixture.root);
    let active_ticket = server.state.reserve_group_root().unwrap();
    active.ticket = active_ticket;
    server.active.insert(OUTPUT.into(), active);
    server.enabled.insert(OUTPUT.into());
    server.state.outputs.get_mut(OUTPUT).unwrap().running = true;

    let apply = |server: &mut Server, assignment: &Assignment| {
        let reply =
            run_accepted(server, changes::choose(std::slice::from_ref(assignment))).unwrap();
        let ServerFrame::Result {
            reply: Reply::Changed { revision, .. },
            ..
        } = reply
        else {
            panic!("expected Apply to be accepted, got {reply:?}");
        };
        revision
    };
    let superseded_revision = apply(server, &pending);
    let candidate_ticket = server.candidates[OUTPUT].ticket;
    server
        .recovery
        .test_hold_unfenced_generation(OUTPUT, candidate_ticket);
    let last_rejected = server.rejections.wire(OUTPUT);
    let revision = apply(server, &replacement);
    assert!(revision > superseded_revision);
    assert_eq!(server.rejections.owed(OUTPUT), Some(revision));
    assert!(server.launch_owed_for(OUTPUT));
    assert!(!server.output_requires_recovery(OUTPUT));
    let candidate = server.candidates.get_mut(OUTPUT).unwrap();
    assert_eq!(candidate.ticket, candidate_ticket);
    assert_eq!(candidate.stage, Stage::Retiring);
    expect_stop_command(&mut candidate_peer);
    let request = candidate_ticket.request;
    send(
        &mut candidate_peer,
        &json!({"event":"retired","request":request,"clean":false,"ok":false,
            "error":"controlled cleanup refusal"}),
    )
    .unwrap();
    let reap_by = Instant::now() + Duration::from_secs(2);
    while candidate.owned.try_wait().unwrap().is_none() {
        assert!(
            Instant::now() < reap_by,
            "superseded candidate did not exit"
        );
        thread::sleep(Duration::from_millis(5));
    }
    server.poll().unwrap();
    server.settle_transactions();

    let [quarantined] = server.quarantine.as_slice() else {
        panic!("expected only the superseded candidate in quarantine");
    };
    assert_eq!(quarantined.ticket, candidate_ticket);
    assert_eq!(quarantined.clean, Some(false));
    assert!(quarantined.exit.is_some());
    assert!(server.output_requires_recovery(OUTPUT));
    let events = transaction_events(server);
    assert!(
        matches!(
            events.as_slice(),
            [
                Event::Transaction {
                    output: superseded_output,
                    phase: TransactionPhase::Failed,
                    revision: old_revision,
                    code: Some(RejectedCode::Superseded),
                    applied: None,
                    ..
                },
                Event::Transaction {
                    output,
                    phase: TransactionPhase::Failed,
                    revision: failed_revision,
                    code: Some(RejectedCode::RecoveryRequired),
                    applied: None,
                    ..
                },
            ] if superseded_output == OUTPUT && *old_revision == superseded_revision
                && output == OUTPUT && *failed_revision == revision
        ),
        "{events:?}"
    );
    assert_eq!(server.rejections.owed(OUTPUT), None);
    assert!(server.launch_owed_for(OUTPUT));
    for _ in 0..2 {
        server.poll().unwrap();
        server.settle_transactions();
        assert_eq!(transaction_events(server), events);
    }

    assert_eq!(server.desired[OUTPUT], replacement);
    assert_eq!(server.rejections.wire(OUTPUT), last_rejected);
    assert_eq!(
        server.state.outputs[OUTPUT].confirmed.as_ref(),
        Some(&shown)
    );
    assert!(server.state.outputs[OUTPUT].running);
    let active = server.active.get_mut(OUTPUT).unwrap();
    assert_eq!(active.ticket, active_ticket);
    assert_eq!(active.stage, Stage::Active);
    assert!(active.stop == WorkerStop::NotRequested);
    assert!(active.owned.try_wait().unwrap().is_none());
    active_peer.set_nonblocking(true).unwrap();
    assert_eq!(
        active_peer.read(&mut [0]).unwrap_err().kind(),
        ErrorKind::WouldBlock
    );
}

#[cfg(target_os = "linux")]
fn failed_live_candidate(
    mode: &str,
    fenced: bool,
    clean: Option<bool>,
) -> (Fixture, u64, UnixStream) {
    let (stream, mut peer) = UnixStream::pair().unwrap();
    let mut fixture = waiting_candidate(mode, fenced, Stdio::null(), stream);
    let ticket = fixture.server.candidates["A"].ticket;
    // The ordinary candidate poll handles a primary error before activation.
    if let Some(clean) = clean {
        send(
            &mut peer,
            &json!({"event":"retired","request":ticket.request,"clean":clean,
                "ok":false,"error":CONTROLLED_OUTPUT_FAILURE}),
        )
        .unwrap();
    } else {
        let worker = fixture.server.candidates.get_mut("A").unwrap();
        worker.error = Some(CONTROLLED_OUTPUT_FAILURE.into());
        worker.deadline = Some(Instant::now());
    }
    fixture.server.poll().unwrap();
    assert_eq!(fixture.server.candidates["A"].stage, Stage::Failed);
    assert_eq!(fixture.server.candidates["A"].clean, clean);
    assert!(fixture.server.recovery.closed(ticket));
    assert_eq!(
        fixture.server.state.outputs["A"]
            .last_failure
            .as_ref()
            .unwrap()
            .message
            .as_deref(),
        Some(CONTROLLED_OUTPUT_FAILURE)
    );
    assert!(
        fixture
            .server
            .candidates
            .get_mut("A")
            .unwrap()
            .owned
            .try_wait()
            .unwrap()
            .is_none()
    );
    if mode == "fail-on-second-stop" {
        // The first SIGTERM must have reached the child before terminate sends
        // the second one. The child stays live between the two signals.
        let mut first_stop = String::new();
        std::io::BufReader::new(fixture.children.last_stdout())
            .read_line(&mut first_stop)
            .unwrap();
        assert_eq!(first_stop.trim(), "CPU-OWNED-FIRST-STOP");
    }
    (fixture, ticket.request, peer)
}

#[cfg(target_os = "linux")]
#[test]
fn receipt_ok_false_after_sigterm_with_empty_scope_is_clean() {
    for (fenced, exit_code) in [(true, 0), (true, 1), (false, 1)] {
        let (stream, peer) = UnixStream::pair().unwrap();
        let mode = if exit_code == 0 {
            "content-fail-exit-zero-on-stop"
        } else {
            "content-fail-on-stop"
        };
        let mut fixture = waiting_candidate(mode, fenced, Stdio::from(OwnedFd::from(peer)), stream);
        let server = &mut fixture.server;
        let worker = &server.candidates["A"];
        let request = worker.ticket.request;
        assert_eq!(request, 1, "CPU child receipt ticket");
        assert_eq!(worker.stage, Stage::Waiting);
        assert!(worker.shutdown_failure().is_none());
        assert!(server.state.outputs["A"].last_failure.is_none());
        assert!(!server.recovery.closed(worker.ticket));

        server
            .terminate(None, &wlr_platform::StopToken::default())
            .unwrap();
        assert!(!server.recovery.shutdown_unclean());
        assert!(server.owns_nothing());
        let saved: Value = serde_json::from_slice(&server.store.read().unwrap().unwrap()).unwrap();
        assert_eq!(saved["runtime_active"], false);
        assert!(saved["failures"]["A"].get("recovery_required").is_none());
        assert_eq!(saved["failures"]["A"]["code"], "process-exited");
        let failure = saved["failures"]["A"]["message"].as_str().unwrap();
        assert!(failure.contains(CONTENT_FAILURE_ON_STOP), "{failure}");
        assert_eq!(
            server.status().unwrap()["outputs"][0]["last_failure"],
            failure
        );
        if fenced && exit_code != 0 {
            let receipt = retirement_receipt(server, "A");
            assert_eq!(receipt["clean_receipt"], true);
            assert_eq!(receipt["root_exit"], WorkerExit::Code(exit_code).value());
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn scoped_worker_without_receipt_after_sigterm_is_clean_when_scope_empty() {
    let (stream, peer) = UnixStream::pair().unwrap();
    let mut fixture = waiting_candidate(
        "exit-1-on-stop",
        true,
        Stdio::from(OwnedFd::from(peer)),
        stream,
    );
    let server = &mut fixture.server;
    assert!(server.candidates["A"].shutdown_failure().is_none());
    server
        .terminate(None, &wlr_platform::StopToken::default())
        .unwrap();
    assert!(!server.recovery.shutdown_unclean());
    assert!(server.owns_nothing());
    let saved: Value = serde_json::from_slice(&server.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(saved["runtime_active"], false);
    let receipt = retirement_receipt(server, "A");
    assert_eq!(receipt["clean_receipt"], Value::Null);
    assert_eq!(receipt["root_exit"], WorkerExit::Code(1).value());
}

#[cfg(target_os = "linux")]
#[test]
fn unscoped_worker_without_receipt_during_terminate_is_unclean() {
    let (stream, peer) = UnixStream::pair().unwrap();
    let mut fixture = waiting_candidate(
        "exit-1-on-stop",
        false,
        Stdio::from(OwnedFd::from(peer)),
        stream,
    );
    let server = &mut fixture.server;
    assert!(server.candidates["A"].shutdown_failure().is_none());
    server
        .terminate(None, &wlr_platform::StopToken::default())
        .expect_err("an unfenced worker owes a clean receipt during shutdown");
    assert!(server.recovery.shutdown_unclean());
    assert!(server.owned_processes_reaped().unwrap());
    let saved: Value = serde_json::from_slice(&server.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(saved["runtime_active"], true);
}

/// The service stops while a new process has not read its bootstrap yet. The
/// process says that it started nothing, which is a clean end; one that ends
/// without a word stays in doubt unless its scope proves its end.
#[cfg(target_os = "linux")]
#[test]
fn a_worker_stopped_before_its_bootstrap_ends_clean_only_by_its_word() {
    for (fenced, says) in [(true, true), (false, true), (true, false), (false, false)] {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let mut fixture = waiting_candidate("cpu", fenced, Stdio::null(), stream);
        let server = &mut fixture.server;
        server.candidates.get_mut("A").unwrap().stage = Stage::Launched;
        if says {
            send(&mut peer, &json!({"event":NEVER_STARTED})).unwrap();
        }
        drop(peer);
        let ended = server.terminate(None, &wlr_platform::StopToken::default());
        let clean = says || fenced;
        assert_eq!(ended.is_ok(), clean, "fenced {fenced}: {ended:?}");
        assert_eq!(server.recovery.shutdown_unclean(), !clean);
        let saved: Value = serde_json::from_slice(&server.store.read().unwrap().unwrap()).unwrap();
        assert_eq!(saved["runtime_active"], !clean);
    }
}

/// A Shared root owes the receipt of its source as well: the word stands for
/// both, under the ticket the manager gave it.
#[test]
fn a_root_stopped_before_its_bootstrap_retires_its_source_too() {
    let mut fixture = Fixture::new();
    for (name, receipts) in [
        ("A", vec!["retired"]),
        ("@shared:desk", vec!["shared-source-retired", "retired"]),
    ] {
        let (mut worker, mut peer) = fixture.cpu_worker(name);
        worker.ticket.request = 41;
        send(&mut peer, &json!({"event":NEVER_STARTED})).unwrap();
        let events = worker.events().unwrap();
        let said: Vec<_> = events.iter().map(|event| &event["event"]).collect();
        assert_eq!(said, receipts, "{name}");
        assert!(
            events
                .iter()
                .all(|event| event["request"] == 41 && event["clean"] == true)
        );
        worker.owned.request_stop().unwrap();
    }
}

#[cfg(target_os = "linux")]
#[test]
fn worker_signal_exit_with_proven_cleanup_is_clean() {
    for fenced in [true, false] {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let mut fixture = waiting_candidate("signal-exit-on-stop", fenced, Stdio::null(), stream);
        let server = &mut fixture.server;
        let request = server.candidates["A"].ticket.request;
        send(
            &mut peer,
            &json!({"event":"retired","request":request,"clean":true,"ok":true}),
        )
        .unwrap();
        server
            .terminate(None, &wlr_platform::StopToken::default())
            .unwrap();
        assert!(!server.recovery.shutdown_unclean());
        let saved: Value = serde_json::from_slice(&server.store.read().unwrap().unwrap()).unwrap();
        assert_eq!(saved["runtime_active"], false);
        let failure = saved["failures"]["A"]["message"].as_str().unwrap();
        if fenced {
            assert_eq!(
                retirement_receipt(server, "A")["root_exit"]["signal"],
                rustix::process::Signal::USR1.as_raw()
            );
        } else {
            assert!(failure.contains(r#""kind":"signal""#), "{failure}");
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn unscoped_failed_worker_without_receipt_is_unclean() {
    let (mut fixture, _, _peer) = failed_live_candidate("fail-on-second-stop", false, None);
    let server = &mut fixture.server;
    server
        .terminate(None, &wlr_platform::StopToken::default())
        .expect_err("root reap leaves an unfenced worker's cleanup unproven");
    assert!(server.recovery.shutdown_unclean());
    assert!(server.owned_processes_reaped().unwrap());
    let saved: Value = serde_json::from_slice(&server.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(saved["runtime_active"], true);
    let failure = saved["failures"]["A"]["message"].as_str().unwrap();
    assert!(failure.contains(CONTROLLED_OUTPUT_FAILURE), "{failure}");
}

#[cfg(target_os = "linux")]
#[test]
fn failed_output_with_live_worker_terminates_clean() {
    for fenced in [true, false] {
        let (mut fixture, request, _peer) =
            failed_live_candidate("fail-on-second-stop", fenced, Some(true));

        fixture
            .server
            .terminate(None, &wlr_platform::StopToken::default())
            .unwrap();
        assert!(!fixture.server.recovery.shutdown_unclean());
        assert!(!fixture.server.recovery.has_generation(request));
        assert!(fixture.server.candidates.is_empty());
        assert!(fixture.server.owned_processes_reaped().unwrap());
        let saved: Value =
            serde_json::from_slice(&fixture.server.store.read().unwrap().unwrap()).unwrap();
        assert_eq!(saved["runtime_active"], false);
        let failure = saved["failures"]["A"]["message"].as_str().unwrap();
        assert!(failure.contains(CONTROLLED_OUTPUT_FAILURE), "{failure}");
        assert_eq!(
            fixture.server.status().unwrap()["outputs"][0]["last_failure"],
            failure
        );
        if fenced {
            // This receipt is written only after the manager observed Worker.exit.
            assert_eq!(
                retirement_receipt(&fixture.server, "A")["root_exit"],
                WorkerExit::Code(3).value()
            );
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn failed_output_worker_past_deadline_is_unclean() {
    let (mut fixture, request, _peer) = failed_live_candidate("hung", true, Some(false));
    let began = Instant::now();
    let error = fixture
        .server
        .terminate(None, &wlr_platform::StopToken::default())
        .unwrap_err();
    assert!(began.elapsed() >= SHUTDOWN_GRACE);
    assert!(
        error.to_string().contains("forced manager exit"),
        "{error:#}"
    );
    assert!(fixture.server.recovery.shutdown_unclean());
    assert!(!fixture.server.recovery.has_generation(request));
    assert!(fixture.server.owned_processes_reaped().unwrap());
    let saved: Value =
        serde_json::from_slice(&fixture.server.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(saved["runtime_active"], true);
    let failure = saved["failures"]["A"]["message"].as_str().unwrap();
    assert!(failure.contains(CONTROLLED_OUTPUT_FAILURE), "{failure}");
    let receipt = retirement_receipt(&fixture.server, "A");
    assert_eq!(receipt["clean_receipt"], false);
    assert_eq!(receipt["root_exit"]["kind"], "signal");
    assert_eq!(
        receipt["root_exit"]["signal"],
        rustix::process::Signal::KILL.as_raw()
    );
}

#[test]
fn repeated_signal_skips_the_graceful_window() {
    let mut fixture = Fixture::new();
    let a = fixture.assignment("A");
    let b = fixture.assignment("B");
    fixture.install(vec![a, b]);
    let (hung, _hung_peer) = fixture.hung_worker("A");
    let (clean, mut clean_peer) = fixture.cpu_worker("B");
    send(
        &mut clean_peer,
        &json!({"event":"retired","request":1,"clean":true,"ok":true,"error":null}),
    )
    .unwrap();
    fixture.server.active.insert("A".into(), hung);
    fixture.server.active.insert("B".into(), clean);
    let urgent = wlr_platform::StopToken::default();
    urgent.stop();
    let began = Instant::now();
    let error = fixture
        .server
        .terminate(None, &urgent)
        .unwrap_err()
        .to_string();
    assert!(
        began.elapsed() < Duration::from_secs(2),
        "{:?}",
        began.elapsed()
    );
    assert!(error.contains("repeated termination signal"), "{error}");
    assert!(error.contains("forced manager exit"), "{error}");
    assert_killed(&fixture.server.active["A"]);
}

#[test]
fn owed_launch_does_not_start_during_terminate() {
    use group_runtime::{Launch, transitions::Intent};
    use wlr_control::protocol::Reply;

    let mut fixture = Fixture::new();
    fixture.install(vec![fixture.assignment("A")]);
    let (mut previous, mut peer) = fixture.cpu_worker("A");
    previous.stage = Stage::Retiring;
    let ticket = previous.ticket;
    let mut next = fixture.scene_assignment("A-next");
    next.output = "A".into();
    let server = &mut fixture.server;
    server.engine = super::control_tests::recording_engine(&fixture.root);
    server.recovery.test_hold_unfenced_generation("A", ticket);
    server.quarantine.push(previous);
    let reply = run_accepted(server, changes::choose(std::slice::from_ref(&next))).unwrap();
    let ServerFrame::Result {
        reply: Reply::Changed { revision, .. },
        ..
    } = reply
    else {
        panic!("expected deferred Apply to be accepted, got {reply:?}");
    };
    let owed = Launch::Output("A".into());
    server.launch_owed(false).unwrap();
    assert!(
        server.launches().contains(&owed),
        "the old worker still holds A"
    );

    send(
        &mut peer,
        &json!({"event":"retired","request":ticket.request,"clean":true,"ok":true}),
    )
    .unwrap();
    server
        .terminate(None, &wlr_platform::StopToken::default())
        .unwrap();
    assert!(server.recovery.shutdown_started());
    assert!(server.owns_nothing(), "shutdown reaped the old worker");

    // The launch is due now. Exercise the reconciliation entry, which can
    // dispatch owed launches without going through the guarded recovery poll.
    let desired = server.desired_edit();
    server
        .reconcile(
            &desired,
            &Intent {
                touched: BTreeSet::new(),
                again: BTreeSet::new(),
                start: false,
                asked: crate::manager_runtime::attempt::Asked::Edit,
                chosen: BTreeSet::new(),
            },
            &mut BTreeMap::new(),
        )
        .unwrap();
    server.settle_transactions();

    assert!(server.owns_nothing(), "no new worker or generation");
    assert!(server.launches().contains(&owed));
    // Shutdown ends the accepted change: its debt becomes one superseded
    // failure held for subscribers until the hub closes.
    assert_eq!(server.rejections.owed("A"), None);
    assert_eq!(
        transaction_events(server),
        [wlr_control::protocol::Event::Transaction {
            output: "A".into(),
            phase: wlr_control::protocol::TransactionPhase::Failed,
            revision,
            message: Some("superseded by manager shutdown".into()),
            code: Some(wlr_control::protocol::RejectedCode::Superseded),
            applied: None,
        }]
    );
    let saved: Value = serde_json::from_slice(&server.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(saved["runtime_active"], false);
    assert_eq!(saved["enabled"], json!(["A"]));
    assert_eq!(
        saved["desired"]["assignments"],
        json!([next.value().unwrap()])
    );
}

fn recovery_with_running_neighbor() -> (Fixture, Assignment, UnixStream) {
    let mut fixture = Fixture::new();
    let a = fixture.scene_assignment("A");
    let b = fixture.scene_assignment("B");
    fixture.install(vec![a.clone(), b.clone()]);
    let (mut worker, peer) = fixture.cpu_worker("B");
    let server = &mut fixture.server;
    worker.ticket = server.state.begin(b, Instant::now()).unwrap();
    server.state.cancel("B");
    server.state.outputs.get_mut("B").unwrap().running = true;
    server
        .recovery
        .test_hold_unfenced_generation("B", worker.ticket);
    server.active.insert("B".into(), worker);
    server.enabled.extend(["A".into(), "B".into()]);
    server.engine = super::control_tests::fake_engine(&fixture.root);
    (fixture, a, peer)
}

// не запускался
#[cfg(target_os = "linux")]
#[test]
fn failed_audio_actor_join_releases_recovery() {
    assert_audio_actor_join_releases_recovery(
        "controller audio: audio handoff failed; final accepted boundary: None",
        |_, events| {
            events
                .send(crate::managed_audio::Event::Fault(
                    "audio handoff failed".into(),
                ))
                .unwrap();
        },
        |slot| slot.test_actor_failed("actor retirement fault"),
    );
}

#[cfg(target_os = "linux")]
#[test]
fn clean_join_after_cut_timeout_releases_slot() {
    assert_audio_actor_join_releases_recovery(
        "visual-to-audio cut budget elapsed",
        |slot, _| slot.test_set_cut_deadline(Instant::now() - Duration::from_secs(1)),
        controller_audio::Slot::test_actor_retired,
    );
}

#[cfg(target_os = "linux")]
fn assert_audio_actor_join_releases_recovery(
    first_failure: &str,
    fail_audio: impl FnOnce(
        &mut controller_audio::Slot,
        &std::sync::mpsc::SyncSender<crate::managed_audio::Event>,
    ),
    retire_actor: impl FnOnce(&mut controller_audio::Slot),
) {
    use crate::managed_audio::Output;
    use wlr_control::protocol::{ProblemCode, Reply};

    let (mut fixture, confirmed, _b_peer) = recovery_with_running_neighbor();
    let mut attempted = fixture.scene_assignment("A-attempted");
    attempted.output = "A".into();
    let old = fixture
        .server
        .state
        .begin(confirmed.clone(), Instant::now())
        .unwrap();
    fixture.server.state.cancel("A");
    let candidate = fixture
        .server
        .state
        .begin(attempted.clone(), Instant::now())
        .unwrap();
    fixture.server.desired.insert("A".into(), attempted);
    for ticket in [old, candidate] {
        let (mut worker, _peer) = fixture.cpu_worker("A");
        worker.ticket = ticket;
        worker.stage = Stage::Retiring;
        worker.clean = Some(true);
        fixture
            .server
            .recovery
            .test_hold_removable_generation("A", ticket, &fixture.root);
        fixture
            .server
            .recovery
            .bind_audio("A", ticket.request, old.request);
        fixture
            .server
            .recovery
            .submit_audio("A", ticket.request, old.request);
        worker.owned.request_stop().unwrap();
        wait_for_cpu_worker_exit(&mut worker);
        fixture.server.recovery.note(&worker);
        fixture.server.quarantine.push(worker);
    }
    let scope = fixture
        .root
        .join(format!("worker-{}/cgroup.events", old.request));
    let server = &mut fixture.server;
    let b_pid = server.active["B"].owned.id();
    let b_ticket = server.active["B"].ticket;
    let (output, events, _commands) = Output::cpu_channel();
    let mut slot = controller_audio::Slot::test_group_candidate(
        output,
        &confirmed.project,
        old.request,
        candidate.request,
    );
    fail_audio(&mut slot, &events);
    server.audio.insert("A".into(), slot);
    server.poll().unwrap();
    assert_eq!(server.audio["A"].status()["phase"], "Failed");
    assert_eq!(server.audio["A"].status()["failure"], first_failure);
    assert!(server.state.outputs["A"].pending.is_none());
    let failure = server.recovery_requirement("A").cloned().unwrap();
    assert_eq!(failure.code, ProblemCode::AudioFailed);
    assert_eq!(failure.message.as_deref(), Some(first_failure));

    let assert_a_audio = |server: &Server, audio: &str| {
        let status = server.recovery.status();
        let generations: Vec<_> = status["generations"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|generation| generation["output"] == "A")
            .collect();
        assert_eq!(generations.len(), 2, "{status}");
        for (generation, ticket) in generations.into_iter().zip([old, candidate]) {
            assert_eq!(generation["request"], ticket.request);
            assert_eq!(generation["root_reaped"], true);
            assert_eq!(generation["audio"], audio);
        }
    };
    let assert_waits = |server: &Server| {
        assert!(!server.active.contains_key("A"));
        assert!(!server.candidates.contains_key("A"));
        assert!(server.launch_owed_for("A"), "it waits for the sound to end");
        assert!(server.rejections.owes("A"));
        assert!(server.recovery_requirement("A").is_none());
    };
    assert_a_audio(server, &format!("Submitted({})", old.request));
    let recover = Request::Recover {
        outputs: outputs(Some("A")),
    };
    assert!(matches!(
        run_accepted(server, recover).unwrap(),
        ServerFrame::Result {
            reply: Reply::Accepted { .. },
            ..
        }
    ));
    assert_waits(server);

    fs::write(&scope, b"populated 1\n").unwrap();
    retire_actor(server.audio.get_mut("A").unwrap());
    let deadline = Instant::now() + Duration::from_secs(2);
    while server.audio.contains_key("A") {
        server.poll_controller_audio().unwrap();
        assert!(Instant::now() < deadline, "the audio actor did not join");
        thread::sleep(Duration::from_millis(1));
    }
    assert_a_audio(server, &format!("Retired({})", old.request));
    let retired = server.recovery.status();
    let store_owed = server.store_owed;
    server.poll_controller_audio().unwrap();
    assert!(!server.audio.contains_key("A"));
    assert_eq!(server.recovery.status(), retired);
    assert_eq!(server.store_owed, store_owed);
    server.poll().unwrap();
    assert_waits(server);

    fs::write(&scope, b"populated 0\n").unwrap();
    server.poll().unwrap();
    server.poll().unwrap();
    for ended in [old, candidate] {
        assert!(!server.recovery.has_generation(ended.request));
    }
    assert!(server.quarantine.is_empty());
    assert!(server.recovery_requirement("B").is_none());
    assert!(server.last_error.is_none());
    let launched = &server.candidates["A"];
    let pending = server.state.outputs["A"].pending.as_ref().unwrap();
    assert_eq!(pending.ticket, launched.ticket);
    assert_eq!(
        pending.assignment, server.desired["A"],
        "what is wanted, not what was confirmed"
    );
    assert!(launched.ticket.request > candidate.request);
    assert_eq!(server.active["B"].stage, Stage::Active);
    assert_eq!(
        (server.active["B"].ticket, server.active["B"].owned.id()),
        (b_ticket, b_pid)
    );
}

// не запускался
#[cfg(target_os = "linux")]
#[test]
fn independent_audio_fault_first_seen_at_join_stays_local() {
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("A");
    let (output, _events, _commands) = crate::managed_audio::Output::cpu_channel();
    let mut slot = controller_audio::Slot::test_initial(output, &assignment.project, 1);
    slot.test_actor_failed("actor retired with an operational fault");
    fixture.install(vec![assignment]);
    let server = &mut fixture.server;
    server.audio.insert("A".into(), slot);

    let deadline = Instant::now() + Duration::from_secs(2);
    while server.audio.contains_key("A") {
        server.poll().unwrap();
        assert!(Instant::now() < deadline, "the failed actor did not join");
        thread::sleep(Duration::from_millis(1));
    }
    let failure = server.recovery_requirement("A").unwrap();
    assert_eq!(
        failure.code,
        wlr_control::protocol::ProblemCode::AudioFailed
    );
    assert_eq!(
        failure.message.as_deref(),
        Some("joined audio actor failed: actor retired with an operational fault")
    );
    assert!(server.last_error.is_none());
}

// не запускался
#[test]
fn recover_all_skips_healthy_output() {
    use wlr_control::protocol::{ProblemCode, Reply};

    let (mut fixture, confirmed, _b_peer) = recovery_with_running_neighbor();
    let server = &mut fixture.server;
    let b_pid = server.active["B"].owned.id();
    let b_ticket = server.active["B"].ticket;
    server
        .test_stop("A", ProblemCode::AudioFailed, "previous A audio failure")
        .unwrap();
    assert!(matches!(
        run_accepted(server, Request::Recover { outputs: None }).unwrap(),
        ServerFrame::Result {
            reply: Reply::Accepted { .. },
            ..
        }
    ));
    assert!(server.recovery_requirement("A").is_none());
    assert_eq!(server.candidates.len(), 1);
    let pending = server.state.outputs["A"].pending.as_ref().unwrap();
    assert_eq!(pending.ticket, server.candidates["A"].ticket);
    assert_eq!(pending.assignment, confirmed);
    assert!(server.rejections.owed("B").is_none());

    // Named, a healthy output is left alone as well.
    let before = server.revision;
    run_accepted(
        server,
        Request::Recover {
            outputs: outputs(Some("B")),
        },
    )
    .unwrap();
    assert_eq!(server.revision, before);
    assert!(server.state.outputs["B"].running);
    assert_eq!(server.active["B"].stage, Stage::Active);
    assert_eq!(
        (server.active["B"].ticket, server.active["B"].owned.id()),
        (b_ticket, b_pid)
    );
}

#[test]
fn recover_all_healthy_is_accepted_without_output_events() {
    use wlr_control::protocol::{Problem, ProblemCode, RejectedCode, Reply, Status};

    let rejections = |status: Status| {
        status
            .outputs
            .into_iter()
            .map(|output| {
                let rejected = output.last_rejected.map(|mut rejected| {
                    rejected.since_ms = 0;
                    rejected
                });
                (output.name, rejected)
            })
            .collect::<Vec<_>>()
    };
    let processes = |server: &Server| {
        assert!(server.candidates.is_empty() && server.quarantine.is_empty());
        assert!(server.groups.is_empty() && server.group_candidates.is_empty());
        assert_eq!(server.active.len(), 2);
        ["A", "B"].map(|name| {
            let worker = &server.active[name];
            assert_eq!(worker.stage, Stage::Active);
            assert!(worker.stop == WorkerStop::NotRequested);
            (worker.ticket, worker.owned.id())
        })
    };

    for with_last_error in [false, true] {
        let mut fixture = Fixture::new();
        fixture.install(vec![
            fixture.scene_assignment("A"),
            fixture.scene_assignment("B"),
        ]);
        let _peers = ["A", "B"].map(|name| {
            let (mut worker, peer) = fixture.cpu_worker(name);
            let server = &mut fixture.server;
            worker.ticket = server
                .state
                .begin(server.desired[name].clone(), Instant::now())
                .unwrap();
            server.state.cancel(name);
            server.state.outputs.get_mut(name).unwrap().running = true;
            server
                .recovery
                .test_hold_unfenced_generation(name, worker.ticket);
            server.enabled.insert(name.into());
            server.active.insert(name.into(), worker);
            peer
        });
        let rejected = Assignment {
            output: "A".into(),
            ..fixture.scene_assignment("A-rejected")
        };
        let server = &mut fixture.server;
        let previous = server.desired_edit();
        let enabled = server.enabled.clone();
        let touched = ["A".to_owned()].into();
        server.desired.insert("A".into(), rejected);
        server.persist(None, true).unwrap();
        server.arm_rejections(&previous, &enabled, &touched);
        assert!(
            server
                .reject_outputs(
                    &["A".into()],
                    RejectedCode::ActivationFailed,
                    "wallpaper failed before its first frame"
                )
                .unwrap()
        );
        if !with_last_error {
            // Also exercise recovery after the rollback launch has been checked.
            server.launch_owed(false).unwrap();
        }
        server.last_error = with_last_error
            .then(|| Problem::new(ProblemCode::InternalError, "an earlier manager fault"));
        let last_error = server.last_error.clone();
        let last_rejected = rejections(server.wire_status(&mut control::WireCache::default()));
        assert!(last_rejected.iter().any(|(_, rejected)| rejected.is_some()));
        let running = processes(server);
        let revision = server.revision;
        let saved = server.store.read().unwrap();
        assert!(transaction_events(server).is_empty());

        let (controller, peer) = UnixStream::pair().unwrap();
        peer.shutdown(std::net::Shutdown::Write).unwrap();
        dispatch_request(server, &controller, Request::Recover { outputs: None })
            .expect("recover of healthy outputs is accepted without an offer");
        drop(controller);
        let reply = FrameReader::new(peer).read::<ServerFrame>().unwrap();
        let Some(ServerFrame::Result {
            reply:
                Reply::Accepted {
                    revision: accepted,
                    status,
                },
            ..
        }) = reply
        else {
            panic!("expected accepted recover, got {reply:?}");
        };
        assert_eq!(accepted, revision);
        assert_eq!(status.revision, revision);
        assert_eq!(status.last_error, last_error);
        assert_eq!(rejections(status), last_rejected);

        assert!(transaction_events(server).is_empty());
        for _ in 0..2 {
            server.poll().unwrap();
            assert!(transaction_events(server).is_empty());
        }
        assert_eq!(server.revision, revision);
        assert_eq!(server.store.read().unwrap(), saved);
        assert_eq!(server.last_error, last_error);
        assert_eq!(
            rejections(server.wire_status(&mut control::WireCache::default())),
            last_rejected
        );
        assert_eq!(processes(server), running);
    }
}

#[test]
fn pre_rename_recovery_write_failure_preserves_guard_and_previous_settings() {
    let mut fixture = Fixture::new();
    let a = fixture.assignment("A");
    fixture.install(vec![a]);
    fixture
        .server
        .test_stop(
            "A",
            wlr_control::protocol::ProblemCode::CleanupUnconfirmed,
            "previous A cleanup refusal",
        )
        .unwrap();
    let before = fixture.server.recovery_requirement("A").cloned();
    let desired = fixture.server.desired.clone();
    let enabled = fixture.server.enabled.clone();
    let state = fixture.root.join("state/manager.json");
    let outside = fixture.root.join("untouched");
    fs::write(&outside, b"previous private bytes").unwrap();
    fs::remove_file(&state).unwrap();
    symlink(&outside, &state).unwrap();
    let result = run_accepted(
        &mut fixture.server,
        Request::Recover {
            outputs: outputs(Some("A")),
        },
    );
    assert!(result.is_err());
    assert_eq!(fixture.server.launch_stop("A").cloned(), before);
    assert_eq!(fixture.server.desired, desired);
    assert_eq!(fixture.server.enabled, enabled);
    assert_eq!(fs::read(outside).unwrap(), b"previous private bytes");
    assert!(fixture.server.active.is_empty() && fixture.server.candidates.is_empty());
}

#[test]
fn shutdown_reconciles_unpolled_clean_exit_and_stop_exit_race() {
    for already_exited in [true, false] {
        let mut fixture = Fixture::new();
        let a = fixture.assignment("A");
        fixture.install(vec![a]);
        let (mut worker, mut peer) = fixture.cpu_worker("A");
        send(
            &mut peer,
            &json!({"event":"retired","request":1,"clean":true,"ok":true,"error":null}),
        )
        .unwrap();
        drop(peer);
        if already_exited {
            worker.owned.request_stop().unwrap();
            let deadline = Instant::now() + Duration::from_secs(2);
            while worker.owned.try_wait().unwrap().is_none() {
                assert!(Instant::now() < deadline);
                thread::sleep(Duration::from_millis(5));
            }
            assert!(worker.exit.is_none(), "not yet polled by controller");
        } else {
            // The stop write races a terminal peer, but a real clean ACK + exit
            // supersedes that transport error. No native resources exist here.
            assert!(
                stop_worker(&mut worker, crate::manager_runtime::leave::Leave::test()).is_err()
            );
            assert!(worker.stop_error.is_some());
        }
        fixture.server.active.insert("A".into(), worker);
        fixture.server.persist(None, true).unwrap();
        fixture.server.shutdown().unwrap();
        let saved: Value =
            serde_json::from_slice(&fixture.server.store.read().unwrap().unwrap()).unwrap();
        assert_eq!(saved["runtime_active"], false);
    }
}

#[test]
fn stop_fault_candidate_eof_retires_old_active_and_preserves_unselected_intent() {
    let mut fixture = Fixture::new();
    let a = fixture.assignment("A");
    let b = fixture.assignment("B");
    fixture.install(vec![a.clone(), b.clone()]);
    fixture.server.state.begin(a, Instant::now()).unwrap();
    fixture.server.state.begin(b, Instant::now()).unwrap();
    fixture.server.enabled.extend(["A".into(), "B".into()]);
    let (candidate, peer) = fixture.cpu_worker("A");
    let candidate_pid = candidate.owned.id();
    drop(peer); // Candidate control EOF while both old active processes are alive.
    fixture.server.candidates.insert("A".into(), candidate);
    let (active, mut active_peer) = fixture.cpu_worker("A");
    let active_pid = active.owned.id();
    fixture.server.active.insert("A".into(), active);
    let (unselected, _unselected_peer) = fixture.cpu_worker("B");
    fixture.server.active.insert("B".into(), unselected);
    fixture.server.persist(None, true).unwrap();
    let revision = fixture.server.revision;

    fixture.stop_request(Some("A")).unwrap();
    let failures = stop_failures(&fixture.server);
    assert_eq!(failures.len(), 1);
    let (output, reason) = failures[0];
    assert_eq!(output, "A");
    assert!(
        reason.contains(&format!("worker {candidate_pid} on A")),
        "{reason}"
    );
    assert!(fixture.server.state.outputs["A"].pending.is_none());
    assert!(fixture.server.state.outputs["B"].pending.is_some());
    assert_eq!(fixture.server.candidates["A"].owned.id(), candidate_pid);
    assert_eq!(fixture.server.active["A"].owned.id(), active_pid);
    assert_eq!(fixture.server.candidates["A"].stage, Stage::Retiring);
    assert_eq!(fixture.server.active["A"].stage, Stage::Retiring);
    assert_eq!(fixture.server.active["B"].stage, Stage::Active);
    expect_stop_command(&mut active_peer);
    assert!(fixture.server.candidates["A"].stop_error.is_some());
    assert_eq!(fixture.server.candidates["A"].clean, None);
    assert_eq!(fixture.server.active["A"].clean, None);
    assert!(fixture.server.has_unconfirmed_work());
    let saved: Value =
        serde_json::from_slice(&fixture.server.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(saved["enabled"], json!(["B"]));
    assert_eq!(saved["runtime_active"], true);
    assert_eq!(saved["revision"], revision + 1);
    assert_eq!(saved["desired"]["assignments"].as_array().unwrap().len(), 2);
}

#[test]
fn stop_fault_first_output_does_not_skip_later_or_quarantine_only_owners() {
    let mut fixture = Fixture::new();
    let assignments = ["A", "B", "Q"].map(|name| fixture.assignment(name));
    fixture.install(assignments.to_vec());
    let state = &mut fixture.server.state;
    let [a, b, q] = assignments;
    let active_b_ticket = state.begin(b.clone(), Instant::now()).unwrap();
    state.cancel_ticket("B", active_b_ticket).unwrap();
    let [first_ticket, candidate_ticket, quarantine_ticket] =
        [a, b, q].map(|assignment| state.begin(assignment, Instant::now()).unwrap());
    // Quarantine holds the worker after its exact State ticket was released.
    state.cancel_ticket("Q", quarantine_ticket).unwrap();
    fixture.server.desired.remove("Q"); // Only quarantine owns Q now.
    fixture.server.enabled.extend(["A".into(), "B".into()]);
    let (mut first, peer) = fixture.cpu_worker("A");
    first.ticket = first_ticket;
    let first_pid = first.owned.id();
    drop(peer);
    fixture.server.active.insert("A".into(), first);
    let (mut candidate, peer) = fixture.cpu_worker("B");
    candidate.ticket = candidate_ticket;
    let second_pid = candidate.owned.id();
    drop(peer);
    fixture.server.candidates.insert("B".into(), candidate);
    let (mut active, mut active_peer) = fixture.cpu_worker("B");
    active.ticket = active_b_ticket;
    fixture.server.active.insert("B".into(), active);
    let (mut quarantined, mut quarantine_peer) = fixture.cpu_worker("Q");
    quarantined.ticket = quarantine_ticket;
    let quarantine_pid = quarantined.owned.id();
    fixture.server.quarantine.push(quarantined);
    fixture.server.persist(None, true).unwrap();

    fixture.stop_request(None).unwrap();
    let failures = stop_failures(&fixture.server);
    assert_eq!(failures.len(), 2);
    for ((output, reason), (name, pid)) in failures
        .into_iter()
        .zip([("A", first_pid), ("B", second_pid)])
    {
        assert_eq!(output, name);
        assert!(
            reason.contains(&format!("worker {pid} on {name}")),
            "{reason}"
        );
    }
    assert!(fixture.server.enabled.is_empty());
    assert!(
        fixture
            .server
            .state
            .outputs
            .values()
            .all(|output| output.pending.is_none())
    );
    for worker in fixture
        .server
        .active
        .values()
        .chain(fixture.server.candidates.values())
        .chain(fixture.server.quarantine.iter())
    {
        assert_eq!(worker.stage, Stage::Retiring);
        assert_eq!(worker.clean, None, "stop delivery is not cleanup evidence");
    }
    assert_eq!(fixture.server.active.len(), 2);
    assert_eq!(fixture.server.candidates.len(), 1);
    assert_eq!(fixture.server.quarantine[0].owned.id(), quarantine_pid);
    expect_stop_command(&mut active_peer);
    expect_stop_command(&mut quarantine_peer);
    let saved: Value =
        serde_json::from_slice(&fixture.server.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(saved["enabled"], json!([]));
    assert_eq!(saved["runtime_active"], true);
}

#[test]
fn stop_fault_persistence_error_rejects_command_and_retains_owned_state() {
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("A");
    fixture.install(vec![assignment.clone()]);
    fixture
        .server
        .state
        .begin(assignment, Instant::now())
        .unwrap();
    fixture.server.enabled.insert("A".into());
    let (worker, peer) = fixture.cpu_worker("A");
    let pid = worker.owned.id();
    drop(peer);
    fixture.server.active.insert("A".into(), worker);
    fixture.server.persist(None, true).unwrap();
    fixture.server.store.fail_next_directory_sync();

    let error = fixture.stop_request(None).unwrap_err().to_string();
    assert!(error.contains("durability is unknown"), "{error}");
    assert!(stop_failures(&fixture.server).is_empty());
    assert!(fixture.server.uncertain);
    assert!(fixture.server.state.outputs["A"].pending.is_none());
    assert_eq!(fixture.server.active["A"].owned.id(), pid);
    assert_eq!(fixture.server.active["A"].stage, Stage::Retiring);
    assert!(fixture.server.active["A"].stop_error.is_some());
    assert_eq!(fixture.server.active["A"].clean, None);
    let visible: Value =
        serde_json::from_slice(&fixture.server.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(visible["enabled"], json!([]));
    assert_eq!(visible["runtime_active"], true);
}

#[test]
fn stop_fault_terminal_receipts_and_owned_exit_decide_cleanup() {
    for clean in [true, false] {
        let mut fixture = Fixture::new();
        let assignment = fixture.assignment("A");
        fixture.install(vec![assignment]);
        fixture.server.enabled.insert("A".into());
        let (candidate, mut peer) = fixture.cpu_worker("A");
        // CPU transport receipt only: no backend resources exist in this fixture.
        send(
            &mut peer,
            &json!({"event":"retired","request":1,"clean":true,"ok":true}),
        )
        .unwrap();
        drop(peer);
        fixture.server.candidates.insert("A".into(), candidate);
        let (active, mut peer) = fixture.cpu_worker("A");
        fixture.server.active.insert("A".into(), active);
        fixture.server.persist(None, true).unwrap();

        fixture.stop_request(None).unwrap();
        assert_eq!(stop_failures(&fixture.server).len(), 1);
        assert_eq!(fixture.server.active["A"].stage, Stage::Retiring);
        assert_eq!(fixture.server.active["A"].clean, None);
        assert!(fixture.server.has_unconfirmed_work());
        expect_stop_command(&mut peer);
        send(&mut peer, &json!({"event":"retired","request":1,"clean":clean,"ok":clean,"error":if clean {Value::Null} else {json!("controlled Stop cleanup refusal")}})).unwrap();
        drop(peer);
        let result = fixture.server.shutdown();
        assert_eq!(result.is_ok(), clean, "{result:?}");
        assert_eq!(fixture.server.active["A"].clean, Some(clean));
        assert!(
            fixture.server.active["A"]
                .exit
                .is_some_and(|status| status.success())
        );
        assert_eq!(fixture.server.has_unconfirmed_work(), !clean);
        let saved: Value =
            serde_json::from_slice(&fixture.server.store.read().unwrap().unwrap()).unwrap();
        assert_eq!(saved["enabled"], json!([]));
        assert_eq!(saved["runtime_active"], !clean);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn late_removal_failure_uses_removal_revision() {
    use wlr_control::protocol::{Event, RejectedCode, Reply, TransactionPhase};

    const REFUSAL: &str = "controlled late cleanup refusal";
    let selected = OutputSet::new(vec!["A".to_owned(), "B".to_owned()]).unwrap();
    for (request, disconnected) in [
        (
            Request::Stop {
                outputs: Some(selected.clone()),
            },
            false,
        ),
        (changes::show_nothing(&["A", "B"]), false),
        (Request::ForgetOutput { outputs: selected }, true),
    ] {
        for clean in [true, false] {
            let mut fixture = Fixture::new();
            let assignments = ["A", "B"].map(|name| fixture.scene_assignment(name));
            fixture.install(assignments.to_vec());
            let workers = assignments.map(|assignment| {
                let name = assignment.output.clone();
                let candidate = name == "A" && matches!(&request, Request::Change(_));
                let (stream, peer) = UnixStream::pair().unwrap();
                let (release, gate) = UnixStream::pair().unwrap();
                let mut worker = fixture.owned_child_worker(
                    &name,
                    "wait-for-release-on-stop",
                    Stdio::from(OwnedFd::from(gate)),
                    stream,
                );
                let server = &mut fixture.server;
                worker.ticket = server.state.begin(assignment, Instant::now()).unwrap();
                if disconnected {
                    worker.stage = Stage::Waiting;
                }
                server.enabled.insert(name.clone());
                if candidate {
                    server.candidates.insert(name.clone(), worker);
                } else {
                    server.active.insert(name.clone(), worker);
                }
                if disconnected {
                    assert!(!server.output_connected(&name));
                }
                (name, candidate, peer, release)
            });
            let server = &mut fixture.server;
            let reply = run_accepted(server, request.clone()).unwrap();
            let ServerFrame::Result {
                reply: Reply::Accepted { revision, .. } | Reply::Changed { revision, .. },
                ..
            } = reply
            else {
                panic!("expected accepted reply for {request:?}, got {reply:?}");
            };
            assert!(transaction_events(server).is_empty());
            server.persist(None, server.runtime_active()).unwrap();
            assert!(server.revision > revision);
            server.poll().unwrap();
            assert!(transaction_events(server).is_empty());

            for (name, candidate, mut peer, release) in workers {
                expect_stop_command(&mut peer);
                let workers = if candidate {
                    &mut server.candidates
                } else {
                    &mut server.active
                };
                let worker = workers.get_mut(&name).unwrap();
                let clean = name == "B" || clean;
                send(
                    &mut peer,
                    &json!({"event":"retired","request":worker.ticket.request,
                        "clean":clean,"ok":clean,"error":if clean { None } else { Some(REFUSAL) }}),
                )
                .unwrap();
                drop(release);
                let deadline = Instant::now() + Duration::from_secs(2);
                while worker.owned.try_wait().unwrap().is_none() {
                    assert!(Instant::now() < deadline, "worker on {name} did not exit");
                    thread::sleep(Duration::from_millis(5));
                }
            }
            for _ in 0..3 {
                server.poll().unwrap();
                let events = transaction_events(server);
                if clean {
                    assert!(events.is_empty(), "{request:?}: {events:?}");
                } else {
                    assert!(
                        matches!(
                            events.as_slice(),
                            [Event::Transaction {
                                output,
                                phase: TransactionPhase::Failed,
                                revision: failed_revision,
                                code: Some(RejectedCode::ActivationFailed),
                                message: Some(reason),
                                applied: None,
                            }] if output == "A" && *failed_revision == revision && reason == REFUSAL
                        ),
                        "{request:?}: {events:?}"
                    );
                }
            }
        }
    }
}

fn stop_failures(server: &Server) -> Vec<(&str, &str)> {
    use wlr_control::protocol::{Event, RejectedCode, TransactionPhase};

    server
        .events
        .iter()
        .filter_map(|event| match event {
            Event::Transaction {
                output,
                phase: TransactionPhase::Failed,
                revision,
                code,
                message: Some(reason),
                applied: None,
                ..
            } => {
                assert_eq!(*revision, server.revision, "stop failure on {output}");
                assert_eq!(
                    *code,
                    Some(RejectedCode::ActivationFailed),
                    "stop failure on {output}"
                );
                Some((output.as_str(), reason.as_str()))
            }
            _ => None,
        })
        .collect()
}

/// The old process gets `park` and confirms it, as a display process does.
#[cfg(target_os = "linux")]
fn confirm_park_command(peer: &mut UnixStream) {
    peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let park = receive(peer, 4096).unwrap();
    assert_eq!(park["command"], "park", "{park}");
    send(
        peer,
        &json!({"event":"parked","request":park["request"],"nonce":park["nonce"],
            "report":{"gpu_bytes":0,"sound":"none","position_ns":0}}),
    )
    .unwrap();
}

fn expect_stop_command(peer: &mut UnixStream) {
    peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    assert_eq!(receive(peer, 4096).unwrap()["command"], "stop");
}

#[test]
fn worker_exit_fault_classifies_code_signal_and_core_without_claiming_cleanup() {
    for (raw, expected) in [
        (0, json!({"kind":"exit-code","code":0})),
        (17 << 8, json!({"kind":"exit-code","code":17})),
        (9, json!({"kind":"signal","signal":9,"core_dumped":false})),
        (
            11 | 0x80,
            json!({"kind":"signal","signal":11,"core_dumped":true}),
        ),
    ] {
        let status = std::process::ExitStatus::from_raw(raw);
        assert_eq!(WorkerExit::observed(status).value(), expected);
    }
}

#[test]
fn worker_exit_fault_immediate_exit_persists_kernel_evidence_and_recovery_barrier() {
    for abrupt in [false, true] {
        let mut fixture = Fixture::new();
        let assignment = fixture.assignment("A");
        fixture.install(vec![assignment.clone()]);
        fixture.server.enabled.insert("A".into());
        let (mut worker, _peer) = fixture.cpu_worker("A");
        let pid = worker.owned.id();
        worker.error = Some("CPU first failure witness".into());
        if abrupt {
            worker.owned.force_stop_for_test();
        } else {
            worker.owned.request_stop().unwrap();
        }
        wait_for_cpu_worker_exit(&mut worker);
        let expected = if abrupt {
            json!({"kind":"signal","signal":9,"core_dumped":false})
        } else {
            json!({"kind":"exit-code","code":0})
        };
        fixture
            .server
            .recovery
            .test_hold_unfenced_generation("A", worker.ticket);
        fixture.server.active.insert("A".into(), worker);
        fixture.server.persist(None, true).unwrap();
        let revision = fixture.server.revision;

        fixture.server.poll().unwrap();
        assert!(fixture.server.active.is_empty() && fixture.server.candidates.is_empty());
        assert!(
            fixture.server.enabled.contains("A"),
            "failure preserves user intent"
        );
        assert_eq!(fixture.server.quarantine.len(), 1);
        let retained = &fixture.server.quarantine[0];
        assert_eq!(retained.owned.id(), pid);
        assert_eq!(
            retained.clean, None,
            "even code 0 is not backend cleanup proof"
        );
        assert_eq!(retained.error.as_deref(), Some("CPU first failure witness"));
        assert!(fixture.server.has_unconfirmed_work());
        let status = fixture.server.status().unwrap();
        assert_eq!(status["quarantine"][0]["exit"], expected);
        assert_eq!(status["outputs"][0]["stage"], "recovery-required");
        assert!(fixture.server.output_requires_recovery("A"));
        let saved: Value =
            serde_json::from_slice(&fixture.server.store.read().unwrap().unwrap()).unwrap();
        assert!(
            saved["revision"]
                .as_u64()
                .is_some_and(|saved| saved > revision),
            "unexpected exit must be durable immediately"
        );
        assert_eq!(saved["enabled"], json!(["A"]));
        assert_eq!(saved["runtime_active"], true);
        let failure = saved["failures"]["A"]["message"].as_str().unwrap();
        assert!(failure.contains(&expected.to_string()), "{failure}");
        assert!(failure.contains("CPU first failure witness"), "{failure}");
    }
}

#[test]
fn worker_exit_fault_eof_then_exit_preserves_first_error_and_unconfirmed_owner() {
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("A");
    fixture.install(vec![assignment.clone()]);
    fixture.server.enabled.insert("A".into());
    let (mut worker, peer) = fixture.cpu_worker("A");
    worker.error = Some("CPU original source diagnostic".into());
    let pid = worker.owned.id();
    drop(peer);
    fixture
        .server
        .recovery
        .test_hold_unfenced_generation("A", worker.ticket);
    fixture.server.active.insert("A".into(), worker);
    fixture.server.persist(None, true).unwrap();

    fixture.server.poll().unwrap(); // Live EOF requests exact retirement, not a cleanup ACK.
    let retained = fixture.server.active.get_mut("A").unwrap();
    assert_eq!(retained.stage, Stage::Retiring);
    assert!(retained.stop_error.is_some());
    assert_eq!(
        retained.error.as_deref(),
        Some("CPU original source diagnostic")
    );
    wait_for_cpu_worker_exit(retained);
    fixture.server.poll().unwrap();
    assert_eq!(fixture.server.quarantine[0].owned.id(), pid);
    assert_eq!(fixture.server.quarantine[0].clean, None);
    assert_eq!(
        fixture.server.quarantine[0].error.as_deref(),
        Some("CPU original source diagnostic")
    );
    assert!(
        fixture.server.candidates.is_empty(),
        "enabled intent cannot bypass quarantine"
    );
    let saved: Value =
        serde_json::from_slice(&fixture.server.store.read().unwrap().unwrap()).unwrap();
    let failure = saved["failures"]["A"]["message"].as_str().unwrap();
    assert!(
        failure.contains("CPU original source diagnostic"),
        "{failure}"
    );
    assert!(
        failure.contains("exit-code") && failure.contains("\"code\":0"),
        "{failure}"
    );
    assert_eq!(saved["runtime_active"], true);
}

#[test]
fn worker_exit_fault_cleanup_refusal_survives_durable_unexpected_exit() {
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("A");
    fixture.install(vec![assignment.clone()]);
    fixture.server.enabled.insert("A".into());
    let (mut worker, mut peer) = fixture.cpu_worker("A");
    send(&mut peer, &json!({"event":"retired","request":1,"clean":false,"ok":false,"error":"CPU backend refused cleanup"})).unwrap();
    worker.owned.request_stop().unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while worker.owned.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "owned CPU child did not exit");
        thread::sleep(Duration::from_millis(5));
    }
    drop(peer);
    fixture
        .server
        .recovery
        .test_hold_unfenced_generation("A", worker.ticket);
    fixture.server.active.insert("A".into(), worker);
    fixture.server.persist(None, true).unwrap();

    fixture.server.poll().unwrap();
    assert_eq!(fixture.server.quarantine[0].clean, Some(false));
    assert_eq!(
        fixture.server.quarantine[0].error.as_deref(),
        Some("CPU backend refused cleanup")
    );
    assert!(fixture.server.output_requires_recovery("A"));
    let saved: Value =
        serde_json::from_slice(&fixture.server.store.read().unwrap().unwrap()).unwrap();
    assert!(
        saved["failures"]["A"]["message"]
            .as_str()
            .unwrap()
            .contains("CPU backend refused cleanup")
    );
    assert_eq!(saved["runtime_active"], true);
}

/// A failed candidate is retired either by the candidate poll or by its
/// reaped generation in `poll_owned_recovery`, whichever observes the exit
/// first. Both must leave the same Store: the failure and `runtime_active`.
/// Here the recovery step observes it first (the poll ends with it).
#[test]
fn failed_candidate_retired_by_owned_recovery_is_saved_like_the_candidate_poll() {
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("A");
    fixture.install(vec![assignment.clone()]);
    let ticket = fixture
        .server
        .state
        .begin(assignment.clone(), Instant::now())
        .unwrap();
    // Unfenced generation: retired on the actual reap alone.
    fixture
        .server
        .recovery
        .register(&assignment, ticket)
        .unwrap();
    let (mut candidate, _peer) = fixture.cpu_worker("A");
    candidate.ticket = ticket;
    fixture.server.candidates.insert("A".into(), candidate);
    fixture.server.persist(None, true).unwrap();

    // What the candidate poll leaves after a failure before the first frame
    // while the child is still alive: failure in memory only, stop asked,
    // the generation closed.
    let reason = "owned worker Waiting deadline elapsed";
    fixture.server.state.cancel("A");
    fixture
        .server
        .state
        .failed(
            "A",
            wlr_control::protocol::ProblemCode::ActivationFailed,
            reason,
        )
        .unwrap();
    let candidate = fixture.server.candidates.get_mut("A").unwrap();
    candidate.error = Some(reason.into());
    candidate.stage = Stage::Failed;
    candidate.owned.request_stop().unwrap();
    fixture
        .server
        .recovery
        .note(&fixture.server.candidates["A"]);
    let candidate = fixture.server.candidates.get_mut("A").unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while candidate.owned.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "owned CPU child did not exit");
        thread::sleep(Duration::from_millis(5));
    }
    assert!(candidate.exit.is_none(), "not yet observed by the manager");

    fixture.server.poll_owned_recovery_saved().unwrap();
    assert!(fixture.server.candidates.is_empty());
    assert!(fixture.server.quarantine.is_empty());
    assert!(!fixture.server.recovery.has_owners());
    let saved: Value =
        serde_json::from_slice(&fixture.server.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(saved["revision"], fixture.server.revision);
    assert_eq!(saved["failures"]["A"]["message"], reason);
    assert_eq!(saved["runtime_active"], fixture.server.runtime_active());
    assert_eq!(saved["runtime_active"], false);
}

/// A retiring active worker is removed either by the active poll or by its
/// reaped generation in `poll_owned_recovery`, whichever observes the exit
/// first. Both must stop the output in the state and save the Store. Here
/// the recovery step observes it first (the poll ends with it).
#[test]
fn retired_active_removed_by_owned_recovery_is_stopped_and_saved_like_the_active_poll() {
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("A");
    fixture.install(vec![assignment.clone()]);
    let (mut worker, mut peer) = fixture.cpu_worker("A");
    // Unfenced generation: retired on the actual reap alone.
    fixture
        .server
        .recovery
        .register(&assignment, worker.ticket)
        .unwrap();
    // CPU transport receipt only: no backend resources exist in this fixture.
    send(
        &mut peer,
        &json!({"event":"retired","request":worker.ticket.request,"clean":true,"ok":true}),
    )
    .unwrap();
    // A user stop: the worker retires and its generation is closed.
    worker.stage = Stage::Retiring;
    worker.owned.request_stop().unwrap();
    fixture.server.recovery.note(&worker);
    let deadline = Instant::now() + Duration::from_secs(2);
    while worker.owned.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "owned CPU child did not exit");
        thread::sleep(Duration::from_millis(5));
    }
    assert!(worker.exit.is_none(), "not yet observed by the manager");
    fixture.server.active.insert("A".into(), worker);
    fixture.server.state.outputs.get_mut("A").unwrap().running = true;
    fixture.server.persist(None, true).unwrap();

    fixture.server.poll_owned_recovery_saved().unwrap();
    assert!(fixture.server.active.is_empty());
    assert!(fixture.server.quarantine.is_empty());
    assert!(!fixture.server.recovery.has_owners());
    let output = &fixture.server.state.outputs["A"];
    assert!(!output.running, "a clean retirement stops the output");
    assert!(fixture.server.launch_stop("A").is_none());
    let saved: Value =
        serde_json::from_slice(&fixture.server.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(saved["revision"], fixture.server.revision);
    assert_eq!(saved["runtime_active"], fixture.server.runtime_active());
    assert_eq!(saved["runtime_active"], false);
    drop(peer);
}

#[cfg(target_os = "linux")]
fn hold_ending_worker(fixture: &mut Fixture, mut worker: Worker, fenced: bool) -> Worker {
    let ticket = worker.ticket;
    if fenced {
        fixture.server.recovery.test_capability(&fixture.root);
        fixture
            .server
            .recovery
            .test_hold_removable_generation("A", ticket, &fixture.root);
        fs::write(
            fixture
                .root
                .join(format!("worker-{}/cgroup.events", ticket.request)),
            b"populated 1\n",
        )
        .unwrap();
    } else {
        fixture
            .server
            .recovery
            .test_hold_unfenced_generation("A", ticket);
    }
    fixture
        .server
        .recovery
        .close(ticket, "retirement requested", Instant::now());
    worker.owned.request_stop().unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while worker.owned.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "owned CPU child did not exit");
        thread::sleep(Duration::from_millis(5));
    }
    assert!(worker.exit.is_none());
    assert!(worker.clean.is_none());
    worker
}

#[cfg(target_os = "linux")]
fn poll_worker_end(fixture: &mut Fixture, recovery_first: bool, empty_scope: Option<u64>) -> Value {
    let scope = empty_scope.map(|request| {
        fs::write(
            fixture.root.join(format!("worker-{request}/cgroup.events")),
            b"populated 0\n",
        )
        .unwrap();
        let identity = fixture.server.recovery.status()["generations"][0]["scope"].clone();
        (request, identity)
    });
    if recovery_first {
        fixture.server.poll_owned_recovery_saved().unwrap();
        if empty_scope.is_some() {
            assert!(fixture.server.active.is_empty());
            assert!(fixture.server.candidates.is_empty());
            assert!(fixture.server.state.outputs["A"].pending.is_none());
            assert!(!fixture.server.output_requires_recovery("A"));
        }
        fixture.server.poll().unwrap();
    } else {
        fixture.server.poll().unwrap();
        fixture.server.poll_owned_recovery_saved().unwrap();
    }
    let saved: Value =
        serde_json::from_slice(&fixture.server.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(saved["runtime_active"], fixture.server.runtime_active());
    assert_eq!(saved["runtime_active"], empty_scope.is_none());
    assert_eq!(fixture.server.recovery.has_owners(), empty_scope.is_none());
    assert_eq!(fixture.server.quarantine.is_empty(), empty_scope.is_some());
    let mut outcome = json!({
        "runtime_active": saved["runtime_active"],
        "failures": saved["failures"],
        "enabled": saved["enabled"],
    });
    if let Some((request, identity)) = scope {
        let mut receipt = retirement_receipt(&fixture.server, "A");
        assert_eq!(receipt["kind"], "scope-extinct");
        assert_eq!(receipt["request"], request);
        assert!(receipt["clean_receipt"].is_null());
        assert_eq!(receipt["root_exit"]["code"], 3);
        assert_eq!(receipt["scope"], identity);
        // Each run owns a different directory. Check the actual identity
        // above, then compare the remaining bytes of the projected Store.
        receipt["scope"] = Value::Null;
        outcome["receipt"] = receipt;
    }
    outcome
}

// The old scope-proof path dropped the candidate without canceling its pending
// ticket or recording unconfirmed cleanup when recovery saw the exit first.
#[cfg(target_os = "linux")]
#[test]
fn candidate_without_clean_receipt_saves_the_same_outcome_in_both_poll_orders() {
    for (fenced, scope_empty) in [(false, false), (true, false), (true, true)] {
        let mut poll_first = None;
        for recovery_first in [false, true] {
            let mut fixture = Fixture::new();
            let assignment = fixture.assignment("A");
            fixture.install(vec![assignment.clone()]);
            let ticket = fixture
                .server
                .state
                .begin(assignment, Instant::now())
                .unwrap();
            let (mut candidate, _peer) = fixture.failing_worker("A");
            candidate.ticket = ticket;
            candidate.stage = Stage::Retiring;
            let candidate = hold_ending_worker(&mut fixture, candidate, fenced);
            fixture.server.candidates.insert("A".into(), candidate);
            fixture.server.persist(None, true).unwrap();

            let outcome = poll_worker_end(
                &mut fixture,
                recovery_first,
                scope_empty.then_some(ticket.request),
            );
            assert!(fixture.server.candidates.is_empty());
            assert!(fixture.server.state.outputs["A"].pending.is_none());
            assert_eq!(outcome["enabled"], json!([]));
            // With a scope the end of a process asked to leave is its own.
            let code = match (fenced, scope_empty) {
                (false, _) => json!("cleanup-unconfirmed"),
                (true, false) => Value::Null,
                (true, true) => json!("process-exited"),
            };
            assert_eq!(outcome["failures"]["A"]["code"], code);
            let bytes = serde_json::to_vec(&outcome).unwrap();
            if let Some(expected) = &poll_first {
                assert_eq!(
                    &bytes, expected,
                    "fenced={fenced}, scope_empty={scope_empty}"
                );
            } else {
                poll_first = Some(bytes);
            }
        }
    }
}

// The old scope-proof path dropped the active worker without recording its
// unconfirmed cleanup and replaced the active poll's failure code.
#[cfg(target_os = "linux")]
#[test]
fn active_without_clean_receipt_saves_the_same_outcome_in_both_poll_orders() {
    for (fenced, scope_empty) in [(false, false), (true, false), (true, true)] {
        let mut poll_first = None;
        for recovery_first in [false, true] {
            let mut fixture = Fixture::new();
            let assignment = fixture.assignment("A");
            fixture.install(vec![assignment]);
            let (mut worker, _peer) = fixture.failing_worker("A");
            worker.stage = Stage::Retiring;
            let request = worker.ticket.request;
            let worker = hold_ending_worker(&mut fixture, worker, fenced);
            fixture.server.active.insert("A".into(), worker);
            fixture.server.state.outputs.get_mut("A").unwrap().running = true;
            fixture.server.persist(None, true).unwrap();

            let outcome =
                poll_worker_end(&mut fixture, recovery_first, scope_empty.then_some(request));
            assert!(fixture.server.active.is_empty());
            assert_eq!(fixture.server.output_requires_recovery("A"), !fenced);
            assert_eq!(outcome["enabled"], json!([]));
            assert_eq!(outcome["failures"]["A"]["code"], "cleanup-unconfirmed");
            // The reason the generation was closed with, once it is retired.
            let expected = if scope_empty {
                "retirement requested"
            } else {
                r#""code":3"#
            };
            let message = outcome["failures"]["A"]["message"].as_str().unwrap();
            assert!(message.contains(expected), "{message}");
            let bytes = serde_json::to_vec(&outcome).unwrap();
            if let Some(expected) = &poll_first {
                assert_eq!(
                    &bytes, expected,
                    "fenced={fenced}, scope_empty={scope_empty}"
                );
            } else {
                poll_first = Some(bytes);
            }
        }
    }
}

/// The active poll retires a stopped worker and writes the Store while its
/// generation still holds the output (`runtime_active` true); the recovery
/// step of the same poll then retires the generation. The poll must end
/// with the Store's `runtime_active` equal to memory, whatever path dropped
/// the ownership.
#[test]
fn generation_retired_after_the_active_poll_write_is_saved_by_the_poll() {
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("A");
    fixture.install(vec![assignment.clone()]);
    let (mut worker, mut peer) = fixture.cpu_worker("A");
    // An unfenced generation retires on the actual reap and clean receipt.
    fixture
        .server
        .recovery
        .register(&assignment, worker.ticket)
        .unwrap();
    // CPU transport receipt only: no backend resources exist in this fixture.
    send(
        &mut peer,
        &json!({"event":"retired","request":worker.ticket.request,"clean":true,"ok":true}),
    )
    .unwrap();
    worker.stage = Stage::Retiring;
    worker.owned.request_stop().unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while worker.owned.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "owned CPU child did not exit");
        thread::sleep(Duration::from_millis(5));
    }
    fixture.server.active.insert("A".into(), worker);
    fixture.server.state.outputs.get_mut("A").unwrap().running = true;
    fixture.server.persist(None, true).unwrap();
    let before = fixture.server.revision;

    fixture.server.poll().unwrap();
    assert!(fixture.server.active.is_empty());
    assert!(!fixture.server.recovery.has_owners());
    assert!(!fixture.server.state.outputs["A"].running);
    let saved: Value =
        serde_json::from_slice(&fixture.server.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(saved["revision"], fixture.server.revision);
    assert_eq!(saved["runtime_active"], fixture.server.runtime_active());
    assert_eq!(saved["runtime_active"], false);
    assert!(
        fixture.server.revision > before + 1,
        "the active poll wrote first"
    );
    drop(peer);
}

pub(super) fn wait_for_cpu_worker_exit(worker: &mut Worker) {
    if worker.exit.is_none() {
        await_exit(worker);
        assert!(worker.events().unwrap().is_empty());
    }
    assert!(worker.exit.is_some(), "the exit of the child was not seen");
}

fn close_cpu_generation(server: &mut Server, ticket: Ticket) {
    server.recovery.test_hold_unfenced_generation("A", ticket);
    server
        .recovery
        .close(ticket, "retirement requested", Instant::now());
}

fn send_wrong_worker_request(peer: &mut UnixStream, ticket: Ticket) {
    send(
        peer,
        &json!({"event":"retired","request":ticket.request + 1,"clean":true,"ok":true}),
    )
    .unwrap();
}

fn finish_clean_cpu_retirement(worker: &mut Worker, peer: &mut UnixStream) {
    send(
        peer,
        &json!({"event":"retired","request":worker.ticket.request,"clean":true,"ok":true}),
    )
    .unwrap();
    worker.owned.request_stop().unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if let Some(exit) = worker.owned.try_wait().unwrap() {
            assert!(exit.success());
            break;
        }
        assert!(Instant::now() < deadline, "owned CPU child did not exit");
        thread::sleep(Duration::from_millis(5));
    }
}

fn assert_saved_retirement_observation<'a>(server: &'a Server, reason: &str) -> &'a str {
    let lines = take_journal();
    let output = &server.state.outputs["A"];
    assert!(server.launch_stop("A").is_none());
    let failure = output
        .last_failure
        .as_ref()
        .expect("retirement failure was lost");
    assert_eq!(failure.code, ProblemCode::ProcessExited);
    let message = failure.message.as_deref().unwrap();
    assert!(message.starts_with(reason), "{message}");
    for detail in [
        r#""code":0"#,
        "clean_retirement=Some(true)",
        "stop_observation_error=worker receipt request mismatch",
        "first_error=worker receipt request mismatch",
    ] {
        assert!(message.contains(detail), "{message}");
    }
    let saved: Value = serde_json::from_slice(&server.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(saved["failures"]["A"]["message"], message);
    assert!(saved["failures"]["A"].get("recovery_required").is_none());
    assert_eq!(
        lines.len(),
        1,
        "expected one observation failure: {lines:?}"
    );
    assert!(
        lines[0].contains("worker receipt request mismatch"),
        "{lines:?}"
    );
    // Read outside a stop poll: the entry names retirement, not the stop.
    assert!(
        lines[0].contains("(observing worker retirement)"),
        "{lines:?}"
    );
    message
}

#[test]
fn closed_worker_recovery_observation_survives_clean_exit() {
    for candidate in [false, true] {
        let mut fixture = Fixture::new();
        let assignment = fixture.assignment("A");
        fixture.install(vec![assignment.clone()]);
        let (mut worker, mut peer) = fixture.cpu_worker("A");
        worker.stage = Stage::Retiring;
        let server = &mut fixture.server;
        let workers = if candidate {
            worker.ticket = server.state.begin(assignment, Instant::now()).unwrap();
            &mut server.candidates
        } else {
            server.state.outputs.get_mut("A").unwrap().running = true;
            &mut server.active
        };
        let ticket = worker.ticket;
        workers.insert("A".into(), worker);
        close_cpu_generation(server, ticket);
        server.persist(None, true).unwrap();

        drop(take_journal());
        send_wrong_worker_request(&mut peer, ticket);
        server.poll_owned_recovery().unwrap();
        let worker = if candidate {
            server.candidates.get_mut("A").unwrap()
        } else {
            server.active.get_mut("A").unwrap()
        };
        assert!(worker.clean.is_none(), "wrong request cannot prove cleanup");
        assert!(worker.exit.is_none());
        assert_eq!(
            worker.error.as_deref(),
            Some("worker receipt request mismatch")
        );
        finish_clean_cpu_retirement(worker, &mut peer);

        server.poll_owned_recovery_saved().unwrap();
        server.poll_workers().unwrap();
        assert!(!server.runtime_active());
        assert!(!server.state.outputs["A"].running);
        assert!(server.state.outputs["A"].pending.is_none());
        let reason = if candidate {
            "candidate failed during retirement"
        } else {
            "active worker failed during retirement"
        };
        assert_saved_retirement_observation(server, reason);
    }
}

#[test]
fn retiring_old_saves_recovery_observation_before_confirmation() {
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("A");
    fixture.install(vec![assignment.clone()]);
    let (mut old, mut old_peer) = fixture.cpu_worker("A");
    let (mut candidate, mut candidate_peer) = fixture.cpu_worker("A");
    let server = &mut fixture.server;
    let now = Instant::now();
    let activated = |state: &mut Manager| {
        let begun = state.begin(assignment.clone(), now).unwrap();
        let deadline = Some(now + crate::manager::worker_prepare_limit(None));
        let ticket = state
            .observed_connection("A", begun.request, 1, deadline)
            .unwrap();
        let receipt = RenderReceipt {
            ticket,
            width: 1,
            height: 1,
            rgba_bytes: 4,
        };
        assert!(state.ready("A", receipt, now).unwrap());
        state.activated("A", ticket, now).unwrap();
        ticket
    };
    old.ticket = activated(&mut server.state);
    server.state.retired_old("A", old.ticket).unwrap();
    server.state.committed("A", old.ticket).unwrap();
    candidate.ticket = activated(&mut server.state);
    old.stage = Stage::Retiring;
    candidate.stage = Stage::RetiringOld;
    let old_ticket = old.ticket;
    server.active.insert("A".into(), old);
    server.candidates.insert("A".into(), candidate);
    close_cpu_generation(server, old_ticket);
    server.persist(None, true).unwrap();

    drop(take_journal());
    send_wrong_worker_request(&mut old_peer, old_ticket);
    server.poll_owned_recovery().unwrap();
    finish_clean_cpu_retirement(server.active.get_mut("A").unwrap(), &mut old_peer);
    server.poll_owned_recovery().unwrap();
    assert_eq!(server.active["A"].clean, Some(true));
    assert!(server.state.outputs["A"].last_failure.is_none());

    server.poll_workers().unwrap();
    assert!(server.active.is_empty());
    assert_eq!(server.candidates["A"].stage, Stage::Confirming);
    candidate_peer
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    assert_eq!(
        receive(&mut candidate_peer, 4096).unwrap()["command"],
        "confirm-active"
    );
    assert_saved_retirement_observation(server, "old session failed during retirement");
}

#[test]
fn clean_quarantine_release_saves_observation_in_both_poll_orders() {
    for recovery_first in [false, true] {
        let mut fixture = Fixture::new();
        fixture.install(vec![fixture.assignment("A")]);
        let (worker, mut peer) = fixture.cpu_worker("A");
        let ticket = worker.ticket;
        let server = &mut fixture.server;
        close_cpu_generation(server, ticket);
        server.quarantine.push(worker);
        server.persist(None, true).unwrap();

        drop(take_journal());
        send_wrong_worker_request(&mut peer, ticket);
        finish_clean_cpu_retirement(&mut server.quarantine[0], &mut peer);
        if recovery_first {
            server.poll_owned_recovery_saved().unwrap();
            assert!(server.quarantine.is_empty());
        }
        server.poll_workers().unwrap();
        assert!(server.quarantine.is_empty());
        assert!(!server.runtime_active());
        assert_saved_retirement_observation(server, "quarantined worker failed during retirement");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn scope_history_keeps_quarantine_observation_after_clean_exit() {
    let mut fixture = Fixture::new();
    fixture.install(vec![fixture.assignment("A")]);
    let (worker, mut peer) = fixture.cpu_worker("A");
    let ticket = worker.ticket;
    let server = &mut fixture.server;
    server
        .recovery
        .test_hold_removable_generation("A", ticket, &fixture.root);
    server.recovery.close_all("A");
    server.quarantine.push(worker);
    server.persist(None, true).unwrap();

    drop(take_journal());
    send_wrong_worker_request(&mut peer, ticket);
    finish_clean_cpu_retirement(&mut server.quarantine[0], &mut peer);
    server.poll_workers().unwrap();
    assert!(server.quarantine.is_empty());
    assert!(!server.runtime_active());
    assert_saved_retirement_observation(server, "quarantined worker failed during retirement");
    let receipt = retirement_receipt(server, "A");
    assert_eq!(receipt["kind"], "clean-scope-retired");
    assert_eq!(receipt["clean_receipt"], true);
}

#[test]
fn recovery_does_not_repeat_a_stopping_observation_error() {
    let (mut fixture, mut peer) = stopping_unscoped_active_worker();
    let server = &mut fixture.server;
    let ticket = server.active["A"].ticket;
    drop(take_journal());

    send_wrong_worker_request(&mut peer, ticket);
    server.poll_workers().unwrap();
    assert!(server.recovery.closed(ticket));
    let lines = take_journal();
    assert_eq!(
        lines.len(),
        1,
        "expected one stopping observation: {lines:?}"
    );
    assert!(
        lines[0].contains("visual worker request mismatch"),
        "{lines:?}"
    );

    send_wrong_worker_request(&mut peer, ticket);
    server.poll_owned_recovery().unwrap();
    assert!(
        take_journal().is_empty(),
        "recovery repeated the stopping observation"
    );
    let worker = server.active.get_mut("A").unwrap();
    assert_eq!(
        worker.error.as_deref(),
        Some("visual worker request mismatch")
    );
    assert!(worker.clean.is_none());
    worker.owned.force_stop_for_test();
}

#[test]
fn actual_cleanup_refusal_is_not_erased_by_process_exit() {
    let mut fixture = Fixture::new();
    let a = fixture.assignment("A");
    fixture.install(vec![a]);
    let (worker, mut peer) = fixture.cpu_worker("A");
    send(&mut peer,&json!({"event":"retired","request":1,"clean":false,"ok":false,"error":"controlled cleanup refusal"})).unwrap();
    drop(peer);
    fixture.server.active.insert("A".into(), worker);
    fixture.server.persist(None, true).unwrap();
    assert!(fixture.server.shutdown().is_err());
    let saved: Value =
        serde_json::from_slice(&fixture.server.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(saved["runtime_active"], true);
}

#[test]
fn fragmented_frame_has_absolute_deadline_and_shutdown_interrupts_receive() {
    let (mut stream, mut peer) = UnixStream::pair().unwrap();
    let writer = thread::spawn(move || {
        for _ in 0..20 {
            if peer.write_all(b" ").is_err() {
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }
    });
    let started = Instant::now();
    let error =
        receive_until(&mut stream, 4096, started + Duration::from_millis(70), None).unwrap_err();
    assert!(error.to_string().contains("deadline"), "{error:#}");
    assert!(started.elapsed() < Duration::from_millis(300));
    drop(stream);
    writer.join().unwrap();
    let (mut stream, _peer) = UnixStream::pair().unwrap();
    let stop = wlr_platform::StopToken::default();
    let request_stop = stop.clone();
    let canceller = thread::spawn(move || {
        thread::sleep(Duration::from_millis(20));
        request_stop.stop();
    });
    let started = Instant::now();
    let error = receive_until(
        &mut stream,
        4096,
        started + Duration::from_secs(3),
        Some(&stop),
    )
    .unwrap_err();
    assert!(error.to_string().contains("cancelled"), "{error:#}");
    assert!(started.elapsed() < Duration::from_millis(400));
    canceller.join().unwrap();
}

#[test]
fn nonterminal_cleanup_drain_retains_owner_and_does_not_lose_following_clean_receipt() {
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("A");
    fixture.install(vec![assignment]);
    let (worker, mut peer) = fixture.cpu_worker("A");
    fixture.server.quarantine.push(worker);
    // These are CPU transport controls, not an attestation from a real backend.
    peer.write_all(b"{\"event\":\"cleanup-unconfirmed\",\"request\":1,\"error\":\"CPU controlled owner retained\"}\n{\"event\":\"retired\",\"request\":1,\"clean\":true,\"ok\":false}\n").unwrap();
    fixture.server.observe_owned_retirement().unwrap();
    let worker = &fixture.server.quarantine[0];
    assert_eq!(worker.stage, Stage::CleanupUnconfirmed);
    assert_eq!(
        worker.clean,
        Some(true),
        "the following terminal receipt must not be discarded"
    );
    assert!(
        fixture.server.has_unconfirmed_work(),
        "a clean receipt alone cannot drop a living Child"
    );
    fixture.server.quarantine[0].owned.request_stop().unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while fixture.server.quarantine[0]
        .owned
        .try_wait()
        .unwrap()
        .is_none()
    {
        assert!(Instant::now() < deadline, "owned CPU child did not stop");
        thread::sleep(Duration::from_millis(5));
    }
    fixture.server.observe_owned_retirement().unwrap();
    assert!(!fixture.server.has_unconfirmed_work());
}

#[test]
fn package_quiesce_preserves_history_order_failures_and_disabled_outputs() {
    let mut fixture = Fixture::new();
    let b = fixture.assignment("B");
    let a = fixture.assignment("A");
    let current = serde_json::from_slice::<Value>(
        &Config {
            assignments: vec![b.clone(), a.clone()],
        }
        .encode()
        .unwrap(),
    )
    .unwrap();
    let previous = serde_json::from_slice::<Value>(
        &Config {
            assignments: vec![a],
        }
        .encode()
        .unwrap(),
    )
    .unwrap();
    let saved = json!({"version":crate::config::STORE_VERSION,"revision":9,"confirmed":current,"previous_confirmed":previous,
        "desired":current,"enabled":["B"],"runtime_active":false,
        "failures":{"A":{"code":"activation-failed","message":"historical refusal"}}});
    fixture
        .server
        .store
        .replace(&serde_json::to_vec(&saved).unwrap())
        .unwrap();
    fixture.server.revision = 9;
    let (stream, _peer) = UnixStream::pair().unwrap();
    fixture.server.quiesce = Some(Quiesce {
        id: 1,
        stream,
        saved: Some(saved.clone()),
        from_revision: 9,
    });
    fixture.server.shutdown().unwrap();
    let actual: Value =
        serde_json::from_slice(&fixture.server.store.read().unwrap().unwrap()).unwrap();
    let mut expected = saved;
    expected["revision"] = json!(10);
    expected["runtime_active"] = json!(false);
    assert_eq!(actual, expected);
    assert!(
        fixture.server.save_quiescent().is_err(),
        "the offer's revision is stale"
    );
    assert_eq!(
        recovery_state(&fixture.server.store.read().unwrap().unwrap()).unwrap(),
        actual
    );
}

#[test]
fn quiesce_refuses_only_what_a_shutdown_cannot_prove() {
    let mut fixture = Fixture::new();
    assert!(fixture.server.quiesce_state().unwrap().is_none());
    fixture.server.uncertain = true;
    assert!(fixture.server.quiesce_state().is_err());
    fixture.server.uncertain = false;
    fixture.server.last_error = Some(wlr_control::protocol::Problem::new(
        wlr_control::protocol::ProblemCode::InternalError,
        "write failed",
    ));
    assert!(
        fixture.server.quiesce_state().is_ok(),
        "a diagnostic holds nothing"
    );
    fixture.server.previous = Some(previous::Previous::for_test(
        &fixture.server.directory,
        std::process::id(),
    ));
    assert!(
        fixture.server.quiesce_state().is_ok(),
        "the next start looks for them itself"
    );
    fixture.server.previous = None;
    fixture.server.recovery.mark_shutdown_unclean();
    assert!(
        fixture.server.quiesce_state().is_err(),
        "a generation was released without proof of its end"
    );
}

fn accept_independent_quiesce(server: &mut Server) {
    let (controller, mut client) = UnixStream::pair().unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let requester = thread::spawn(move || accept_offer(&mut client));
    dispatch_request(server, &controller, Request::Quiesce {}).unwrap();
    requester.join().unwrap();
    assert!(server.quiesce.is_some());
}

#[test]
fn quiesce_certifies_independent_output_in_recovery_required_without_worker() {
    use wlr_control::protocol::ProblemCode;

    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("A");
    fixture.install(vec![assignment]);
    let server = &mut fixture.server;
    server.enabled.insert("A".into());
    server.persist(None, true).unwrap();
    let before = recovery_state(&server.store.read().unwrap().unwrap()).unwrap();
    server
        .test_stop(
            "A",
            ProblemCode::RestartExhausted,
            "explicit recovery needed",
        )
        .unwrap();
    server
        .state
        .failed("A", ProblemCode::ProcessExited, "saved failure diagnostic")
        .unwrap();
    let last_failure = server.state.outputs["A"].last_failure.clone().unwrap();
    let recovery_required = server.recovery_requirement("A").cloned().unwrap();
    assert!(server.owns_nothing());

    accept_independent_quiesce(server);
    server
        .terminate(None, &wlr_platform::StopToken::default())
        .unwrap();
    let saved = recovery_state(&server.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(saved["revision"], before["revision"].as_u64().unwrap() + 1);
    assert_eq!(saved["runtime_active"], false);
    assert_eq!(saved["desired"], before["desired"]);
    assert_eq!(saved["enabled"], before["enabled"]);
    assert_eq!(
        saved["failures"]["A"]["message"],
        "saved failure diagnostic"
    );
    assert_eq!(
        saved["failures"]["A"]["recovery_required"],
        json!(recovery_required)
    );

    // A new manager on that Store, as `serve` builds it: the old one first
    // releases the Store lock.
    let directory = server.directory.clone();
    let spare = fixture.root.join("spare-restore");
    let placeholder = Server::restore(
        Store::open(&spare).unwrap(),
        &spare,
        crate::desktop_id::DesktopId::for_test(1),
    )
    .unwrap();
    drop(std::mem::replace(&mut fixture.server, placeholder));
    let mut next = Server::restore(
        Store::reopen(&directory).unwrap(),
        &directory,
        crate::desktop_id::DesktopId::for_test(1),
    )
    .unwrap();
    next.memory_roots = memory_roots(&fixture.root);
    next.restore_intent(&wlr_platform::StopToken::default())
        .unwrap();
    assert!(next.enabled.contains("A") && next.owns_nothing());
    assert_eq!(next.state.outputs["A"].last_failure, Some(last_failure));
    assert_eq!(next.launch_stop("A").cloned(), Some(recovery_required));
    next.persist(None, false).unwrap();
    let rewritten = recovery_state(&next.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(rewritten["failures"], saved["failures"]);
}

/// What a new service can answer itself does not survive the old one: a
/// doubt about the end of a process, and a requirement whose automatic
/// restart was only waiting. A restart limit still waits for the user.
#[cfg(target_os = "linux")]
#[test]
fn a_new_service_keeps_only_requirements_that_wait_for_the_user() {
    use wlr_control::protocol::ProblemCode;

    {
        let mut fixture = Fixture::new();
        let assignments: Vec<_> = ["A", "B", "C"]
            .map(|name| fixture.scene_assignment(name))
            .into();
        fixture.install(assignments);
        let server = &mut fixture.server;
        server.enabled = ["A", "B", "C"].map(String::from).into();
        server.previous_doubts.insert(
            "A".into(),
            doubt::Doubt::new(ProblemCode::CleanupUnconfirmed, "before the stop").needed_by("A"),
        );
        server
            .test_stop("B", ProblemCode::RestartExhausted, "before the stop")
            .unwrap();
        server
            .state
            .failed("C", ProblemCode::ProcessExited, "before the stop")
            .unwrap();
        server.test_failed("C", Instant::now());
        assert!(server.test_restarts("C"));
        accept_independent_quiesce(server);
        server
            .terminate(None, &wlr_platform::StopToken::default())
            .unwrap();

        let next = next_service(&mut fixture, None);
        let required = |name: &str| {
            next.recovery_requirement(name)
                .map(|problem| problem.code.clone())
        };
        assert_eq!(required("A"), None, "no process of the old service is left");
        assert_eq!(required("B"), Some(ProblemCode::RestartExhausted));
        assert_eq!(required("C"), None);
        for name in ["A", "B", "C"] {
            assert!(next.state.outputs[name].last_failure.is_some(), "{name}");
        }
    }
}

/// A stop belongs to the session and the engine it was made in. In another one,
/// or when nobody can tell, the wallpaper gets one more try.
#[cfg(target_os = "linux")]
#[test]
fn a_saved_stop_holds_only_in_its_session_and_engine() {
    use crate::desktop_id::DesktopId;

    let mut fixture = Fixture::new();
    let assignment = fixture.scene_assignment("A");
    let project = assignment.project.clone();
    fixture.install(vec![assignment]);
    let server = &mut fixture.server;
    server.enabled.insert("A".into());
    server
        .test_stop("A", ProblemCode::RestartExhausted, "gave up")
        .unwrap();
    server.persist(None, false).unwrap();
    let directory = server.directory.clone();
    let path = directory.join("manager.json");
    let saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let spare = fixture.root.join("spare-restore");
    let same = DesktopId::for_test(1);
    let placeholder = Server::restore(Store::open(&spare).unwrap(), &spare, same.clone()).unwrap();
    drop(std::mem::replace(&mut fixture.server, placeholder));

    let holds = |document: &Value, desktop: DesktopId| {
        fs::write(&path, serde_json::to_vec(document).unwrap()).unwrap();
        let server =
            Server::restore(Store::reopen(&directory).unwrap(), &directory, desktop).unwrap();
        assert!(server.state.outputs["A"].last_failure.is_some());
        server.launch_stop("A").is_some()
    };
    assert!(holds(&saved, same.clone()));
    assert!(!holds(&saved, DesktopId::for_test(2)), "another session");
    let mut engine = saved.clone();
    engine["stopped_in"]["engine"] = json!("another");
    assert!(!holds(&engine, same.clone()), "another engine");
    let mut unknown = saved.clone();
    unknown.as_object_mut().unwrap().remove("stopped_in");
    assert!(!holds(&unknown, same.clone()), "nobody can tell");
    assert!(holds(&saved, same.clone()));
    fs::write(
        project.join("project.json"),
        br#"{"type":"scene","file":"scene.json" }"#,
    )
    .unwrap();
    assert!(!holds(&saved, same), "its files are others");
}

/// The manager of the next service over the stopped `fixture.server`'s Store.
/// `area`: the process area of its unit, `None` without an attested one.
#[cfg(target_os = "linux")]
pub(super) fn next_service(fixture: &mut Fixture, area: Option<cgroup::Group>) -> Server {
    let directory = fixture.server.directory.clone();
    let spare = fixture.root.join("spare-restore");
    let placeholder = Server::restore(
        Store::open(&spare).unwrap(),
        &spare,
        crate::desktop_id::DesktopId::for_test(1),
    )
    .unwrap();
    drop(std::mem::replace(&mut fixture.server, placeholder));
    let store = Store::reopen(&directory).unwrap();
    let epoch = if area.is_some() {
        service_recovery::synthetic_bootstrap(&store, &directory, 100)
    } else {
        service_recovery::bootstrap(&store, &directory).0
    };
    let previous = previous::Previous::new(&directory, area);
    let mut next =
        Server::restore(store, &directory, crate::desktop_id::DesktopId::for_test(1)).unwrap();
    next.enter_service(epoch, owned_scope::Recovery::default(), previous);
    next
}

/// A candidate of `output` whose process ended without a receipt before its
/// first frame, as by SIGSEGV; its scope is already empty.
/// `channel_first`: an earlier poll saw its channel close, not its exit.
#[cfg(target_os = "linux")]
fn crashed_candidate(
    fixture: &mut Fixture,
    assignment: &Assignment,
    channel_first: bool,
) -> Ticket {
    let output = &assignment.output;
    let (mut worker, peer) = fixture.failing_worker(output);
    drop(peer);
    let server = &mut fixture.server;
    worker.ticket = server
        .state
        .begin(assignment.clone(), Instant::now())
        .unwrap();
    worker.stage = Stage::Preparing;
    let ticket = worker.ticket;
    server
        .recovery
        .test_hold_removable_generation(output, ticket, &fixture.root);
    worker.owned.request_stop().unwrap();
    wait_for_cpu_worker_exit(&mut worker);
    worker.exit = None;
    worker.closed = channel_first;
    server.candidates.insert(output.clone(), worker);
    ticket
}

/// The restart after a crash before the first frame is blocked. The output
/// waits for the user, so no later service starts the wallpaper again,
/// whichever sign of the end the manager sees first.
#[cfg(target_os = "linux")]
#[test]
fn a_crash_before_the_first_frame_is_not_repeated_by_every_new_service() {
    use wlr_control::protocol::ProblemCode;

    for (scope_first, channel_first) in [(false, false), (false, true), (true, false)] {
        let mut fixture = Fixture::new();
        let assignment = fixture.assignment("A");
        fixture.install(vec![assignment.clone()]);
        fixture.server.enabled.insert("A".into());
        let ticket = crashed_candidate(&mut fixture, &assignment, channel_first);
        let server = &mut fixture.server;
        if scope_first {
            server.recovery.close(ticket, "crashed", Instant::now());
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while server.recovery.has_generation(ticket.request) {
            assert!(Instant::now() < deadline, "the generation did not retire");
            if scope_first {
                server.poll_owned_recovery_saved().unwrap();
            } else {
                server.poll().unwrap();
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(server.launch_stop("A").is_some());
        let output = &server.state.outputs["A"];
        let failure = output.last_failure.clone().unwrap();
        assert_eq!(
            failure.code,
            ProblemCode::ActivationFailed,
            "scope_first={scope_first} channel_first={channel_first} {failure:?}"
        );
        let required = server.launch_stop("A").cloned().unwrap();
        assert_eq!(
            required.code,
            ProblemCode::RestartBlocked,
            "scope_first={scope_first} channel_first={channel_first}"
        );
        // The advice follows the cause.
        let message = required.message.as_deref().unwrap();
        assert!(
            message.contains(failure.message.as_deref().unwrap()),
            "{message}"
        );

        for _ in 0..2 {
            let server = &mut fixture.server;
            accept_independent_quiesce(server);
            server
                .terminate(None, &wlr_platform::StopToken::default())
                .unwrap();
            let mut next = next_service(&mut fixture, None);
            assert_eq!(next.launch_stop("A").cloned(), Some(required.clone()));
            assert_eq!(
                next.held_at_restore(&["A".to_owned()].into()).unwrap(),
                ["A".to_owned()].into()
            );
            fixture.server = next;
        }
    }
}

/// The user stopped the output: nothing waits for a decision, and the doubt
/// about the crashed process went with the proof of its end.
#[cfg(target_os = "linux")]
#[test]
fn a_crash_of_a_stopped_output_asks_for_no_decision() {
    use wlr_control::protocol::ProblemCode;

    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("A");
    fixture.install(vec![assignment.clone()]);
    let ticket = crashed_candidate(&mut fixture, &assignment, false);
    let server = &mut fixture.server;
    let deadline = Instant::now() + Duration::from_secs(5);
    while server.recovery.has_generation(ticket.request) {
        assert!(Instant::now() < deadline, "the generation did not retire");
        server.poll().unwrap();
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(server.recovery_requirement("A"), None);
    let failure = server.state.outputs["A"].last_failure.as_ref();
    assert_eq!(failure.unwrap().code, ProblemCode::ProcessExited);
}

/// A rejected wallpaper that crashed next to a blocked one does not replace
/// the requirement its output went back to.
#[cfg(target_os = "linux")]
#[test]
fn a_rejected_crash_keeps_the_requirement_of_the_previous_assignment() {
    use wlr_control::protocol::ProblemCode;

    for scope_first in [false, true] {
        let mut fixture = Fixture::new();
        let previous = fixture.assignment("A");
        fixture.install(vec![previous]);
        fixture.server.enabled.insert("A".into());
        let next = Assignment {
            output: "A".into(),
            ..fixture.assignment("next")
        };
        let ticket = crashed_candidate(&mut fixture, &next, false);
        let server = &mut fixture.server;
        // The rejection ended the candidate and restored the previous
        // requirement.
        server.candidates.get_mut("A").unwrap().stage = Stage::Failed;
        server
            .test_stop("A", ProblemCode::RestartExhausted, "gave up")
            .unwrap();
        server.test_supersede("A");
        if scope_first {
            server.recovery.close(ticket, "crashed", Instant::now());
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while server.recovery.has_generation(ticket.request) {
            assert!(Instant::now() < deadline, "the generation did not retire");
            if scope_first {
                server.poll_owned_recovery_saved().unwrap();
            } else {
                server.poll().unwrap();
            }
            thread::sleep(Duration::from_millis(5));
        }
        let required = server.recovery_requirement("A");
        assert_eq!(
            required.unwrap().code,
            ProblemCode::RestartExhausted,
            "scope_first={scope_first}"
        );
    }
}

/// `assignment` shows from an active worker that holds a removable scope.
#[cfg(target_os = "linux")]
fn showing_scene(fixture: &mut Fixture, assignment: &Assignment) -> Ticket {
    let output = &assignment.output;
    let (mut worker, peer) = fixture.failing_worker(output);
    std::mem::forget(peer); // An open control channel, like a live worker.
    let server = &mut fixture.server;
    let ticket = prepare_independent_ticket(server, assignment.clone());
    let state = &mut server.state;
    state.activated(output, ticket, Instant::now()).unwrap();
    state.retired_old(output, ticket).unwrap();
    state.committed(output, ticket).unwrap();
    worker.ticket = ticket;
    worker.sequence = ticket.connection;
    server
        .recovery
        .test_hold_removable_generation(output, ticket, &fixture.root);
    server.active.insert(output.clone(), worker);
    ticket
}

/// Polls until the generation of `ticket` is gone.
#[cfg(target_os = "linux")]
fn poll_until_released(server: &mut Server, ticket: Ticket) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while server.recovery.has_generation(ticket.request) {
        assert!(Instant::now() < deadline, "the generation did not retire");
        server.poll().unwrap();
        thread::sleep(Duration::from_millis(5));
    }
}

/// How a change of the output ended with the previous wallpaper still showing.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeptBy {
    /// The new wallpaper crashed before its first frame and was rolled back.
    Rejection,
    /// The user chose the previous wallpaper again before the new one showed.
    Return,
    /// The change needed no new process, as one of the sound alone.
    LiveChange,
}

/// The wallpaper that keeps showing after a change is again the one of the
/// output: its later crash is restarted, and the crash of the other one asks
/// for nothing.
#[cfg(target_os = "linux")]
#[test]
fn a_wallpaper_kept_after_a_change_restarts_after_its_crash() {
    use wlr_control::protocol::ProblemCode;

    for kept in [KeptBy::Rejection, KeptBy::Return, KeptBy::LiveChange] {
        let mut fixture = Fixture::new();
        let shown = fixture.scene_assignment("A");
        let next = Assignment {
            output: "A".into(),
            ..fixture.scene_assignment("next")
        };
        fixture.install(vec![shown.clone()]);
        fixture.server.enabled.insert("A".into());
        let running = showing_scene(&mut fixture, &shown);

        if kept != KeptBy::LiveChange {
            let server = &mut fixture.server;
            let (previous, enabled) = (server.desired_edit(), server.enabled.clone());
            server.desired.insert("A".into(), next.clone());
            server.persist(None, true).unwrap();
            server.arm_rejections(&previous, &enabled, &["A".to_owned()].into());
            let candidate = crashed_candidate(&mut fixture, &next, false);
            let server = &mut fixture.server;
            if kept == KeptBy::Return {
                server.desired.insert("A".into(), shown.clone());
                server.persist(None, true).unwrap();
                server.retire_stale_output_candidate("A");
            }
            poll_until_released(server, candidate);
        }
        let server = &mut fixture.server;
        server.poll().unwrap();
        assert_eq!(server.desired["A"], shown, "{kept:?}");
        assert_eq!(server.active["A"].stage, Stage::Active, "{kept:?}");
        assert!(
            server
                .recovery_requirement("A")
                .is_none_or(|required| required.code != ProblemCode::RestartBlocked),
            "{kept:?}: the showing wallpaper is not blocked"
        );

        let worker = server.active.get_mut("A").unwrap();
        worker.owned.request_stop().unwrap();
        revision_wait_unobserved(worker);
        poll_until_released(server, running);
        assert!(
            server.test_restarts("A"),
            "{kept:?}: {}",
            server.recovery.status()
        );
        assert!(
            server.test_restart_due("A", Instant::now() + Duration::from_secs(60)),
            "{kept:?}"
        );
    }
}

/// The same wallpaper is chosen again. Its process shows it already, unless the
/// files changed since it read them: then a new one prepares beside it. Neither
/// `recover` nor an edit of something else reads the files again.
#[cfg(target_os = "linux")]
#[test]
fn choosing_the_shown_wallpaper_again_reads_changed_files_only() {
    use group_runtime::transitions::seam;

    let mut fixture = Fixture::new();
    let shown = fixture.scene_assignment("A");
    fixture.install(vec![shown.clone()]);
    fixture.server.enabled.insert("A".into());
    fixture.server.state.outputs.get_mut("A").unwrap().running = true;
    let running = showing_scene(&mut fixture, &shown);
    let worker = fixture.server.active.get_mut("A").unwrap();
    worker.launched.files = Some(topology_refusals::FilesVersion::of(&shown));
    let (candidate, _peer) = fixture.cpu_worker("A");
    seam::hand_in_output_candidate(candidate);
    let ask = |server: &mut Server, asked| {
        let names = BTreeSet::from(["A".to_owned()]);
        let before = server.desired.clone();
        server.follow_command(&names, &names, &before, asked, &BTreeSet::new());
        server.launch_owed(true).unwrap();
        server.candidates.contains_key("A")
    };
    let server = &mut fixture.server;
    assert!(!ask(server, attempt::Asked::Choice), "nothing changed");
    fs::write(
        shown.project.join("project.json"),
        br#"{"type":"scene","file":"scene.json","title":"another"}"#,
    )
    .unwrap();
    for asked in [attempt::Asked::Recover, attempt::Asked::Edit] {
        assert!(!ask(server, asked), "{asked:?}");
    }
    assert!(ask(server, attempt::Asked::Choice), "its files changed");
    assert_eq!(server.active["A"].ticket, running, "the picture stays");
}

/// While another wallpaper prepares, the output's intent is the new one's:
/// the showing one is on its way out, and its crash is not restarted.
#[cfg(target_os = "linux")]
#[test]
fn a_wallpaper_being_replaced_is_not_restarted() {
    let mut fixture = Fixture::new();
    let shown = fixture.scene_assignment("A");
    let next = Assignment {
        output: "A".into(),
        ..fixture.scene_assignment("next")
    };
    fixture.install(vec![shown.clone()]);
    fixture.server.enabled.insert("A".into());
    let running = showing_scene(&mut fixture, &shown);
    let (mut candidate, _peer) = fixture.cpu_worker("A");
    let server = &mut fixture.server;
    let names = BTreeSet::from(["A".to_owned()]);
    let before = server.desired.clone();
    server.begin_tries(running.request, &["A".to_owned()]);
    server.wallpaper_shown("A");
    server.desired.insert("A".into(), next.clone());
    server.follow_command(
        &names,
        &names,
        &before,
        attempt::Asked::Choice,
        &BTreeSet::new(),
    );
    server.persist(None, true).unwrap();
    candidate.ticket = server.state.begin(next, Instant::now()).unwrap();
    candidate.stage = Stage::Preparing;
    let preparing = candidate.ticket;
    server
        .recovery
        .test_hold_removable_generation("A", preparing, &fixture.root);
    server.candidates.insert("A".into(), candidate);
    server.poll().unwrap();
    assert!(!server.recovery.superseded(preparing));

    let worker = server.active.get_mut("A").unwrap();
    worker.owned.request_stop().unwrap();
    revision_wait_unobserved(worker);
    poll_until_released(server, running);
    assert!(!server.test_restarts("A"));
}

/// The final SIGTERM write carries a recovery requirement recorded before
/// the stop, even if it was set after the last Store write.
#[test]
fn sigterm_saves_a_recovery_requirement_set_after_the_last_store_write() {
    use wlr_control::protocol::ProblemCode;

    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("A");
    fixture.install(vec![assignment]);
    let server = &mut fixture.server;
    server.enabled.insert("A".into());
    server.persist(None, true).unwrap();
    let before = recovery_state(&server.store.read().unwrap().unwrap()).unwrap();
    assert!(before["failures"]["A"].is_null(), "{before}");
    server
        .test_stop("A", ProblemCode::RestartBlocked, "explicit recovery needed")
        .unwrap();
    let required = server.recovery_requirement("A").cloned().unwrap();
    server
        .terminate(None, &wlr_platform::StopToken::default())
        .unwrap();
    let saved = recovery_state(&server.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(saved["runtime_active"], false, "{saved}");
    assert_eq!(
        saved["failures"]["A"]["recovery_required"],
        json!(required),
        "{saved}"
    );
}

/// Opens a wire subscription and consumes its initial snapshot before a command.
pub(super) fn shutdown_subscription(
    server: &Server,
) -> (
    control::Publisher,
    wlr_platform::StopToken,
    FrameReader<UnixStream>,
) {
    use std::sync::Arc;

    let hub = Arc::new(control::Hub::new(control::initial_snapshot(server)));
    let stop = wlr_platform::StopToken::default();
    let front = Arc::new(control::Front::new(
        Arc::clone(&hub),
        Box::new(|_| Ok(Vec::new())),
        crate::scene_admission::Launcher::absent(),
        stop.clone(),
        server.latency.clock.clone(),
        None,
    ));
    let (sender, _receiver) = mpsc::sync_channel(1);
    let queue = ControlSender {
        sender,
        waker: server.waker.clone(),
    };
    let (stream, peer) = UnixStream::pair().unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    front.admit(stream, &queue);
    let mut reader = FrameReader::new(peer);
    write_frame(
        reader.get_mut(),
        &ClientFrame::Hello(ClientHello::new("shutdown-subscription-test")),
    )
    .unwrap();
    assert!(matches!(
        reader.read().unwrap(),
        Some(ServerFrame::Hello(_))
    ));
    write_frame(
        reader.get_mut(),
        &ClientFrame::Request {
            id: 1,
            request: Request::Subscribe { pictures: false },
        },
    )
    .unwrap();
    assert!(matches!(
        reader.read().unwrap(),
        Some(ServerFrame::Event(Event::Snapshot { .. }))
    ));
    (control::Publisher::new(hub), stop, reader)
}

pub(super) fn subscription_transactions_to_eof(mut reader: FrameReader<UnixStream>) -> Vec<Event> {
    let mut transactions = Vec::new();
    while let Some(frame) = reader
        .read::<ServerFrame>()
        .expect("read subscription until EOF")
    {
        match frame {
            ServerFrame::Event(event @ Event::Transaction { .. }) => transactions.push(event),
            ServerFrame::Event(Event::StatusChanged { .. }) => {}
            other => panic!("unexpected subscription frame: {other:?}"),
        }
    }
    transactions
}

#[test]
fn sigterm_delivers_pending_failure_before_eof() {
    assert_sigterm_delivers_pending_failure_before_eof(false);
}

#[test]
fn sigterm_drains_pending_failure_after_worker_grace_expires() {
    assert_sigterm_delivers_pending_failure_before_eof(true);
}

fn assert_sigterm_delivers_pending_failure_before_eof(expired_grace: bool) {
    use wlr_control::protocol::{RejectedCode, Reply, TransactionPhase};

    let mut fixture = Fixture::new();
    let assignment = fixture.scene_assignment("A");
    let (worker, mut peer) = if expired_grace {
        fixture.hung_worker("A")
    } else {
        fixture.cpu_worker("A")
    };
    group_runtime::transitions::seam::hand_in_output_candidate(worker);
    let server = &mut fixture.server;
    let (mut publisher, accept_stop, subscriber) = shutdown_subscription(server);
    let reply = run_accepted(server, changes::choose(std::slice::from_ref(&assignment))).unwrap();
    let ServerFrame::Result {
        reply: Reply::Changed { revision, .. },
        ..
    } = reply
    else {
        panic!("expected accepted apply, got {reply:?}");
    };
    let candidate = &server.candidates["A"];
    assert_eq!(candidate.stage, Stage::Launched);
    let request = candidate.ticket.request;
    assert_eq!(server.rejections.owed("A"), Some(revision));
    let last_rejected = server.rejections.wire("A");
    publisher.publish(server);
    let urgent = wlr_platform::StopToken::default();
    if expired_grace {
        let error = server
            .retire_until(None, &urgent, Instant::now() - Duration::from_secs(1))
            .unwrap_err();
        assert!(format!("{error:#}").contains("owned worker shutdown deadline elapsed"));
        assert_killed(&server.candidates["A"]);
    } else {
        send(
            &mut peer,
            &json!({"event":"retired","request":request,"clean":true,"ok":true,"error":null}),
        )
        .unwrap();
        server.terminate(None, &urgent).unwrap();
        for _ in 0..2 {
            server.poll().unwrap();
            publisher.publish(server);
        }
    }
    publisher.close(server);
    accept_stop.stop();
    // Leave the subscription unread from apply until the hub has closed.
    assert_eq!(
        subscription_transactions_to_eof(subscriber),
        [Event::Transaction {
            output: "A".into(),
            phase: TransactionPhase::Failed,
            revision,
            message: Some("superseded by manager shutdown".into()),
            code: Some(RejectedCode::Superseded),
            applied: None,
        }]
    );
    assert_eq!(server.rejections.owed("A"), None);
    assert_eq!(server.rejections.wire("A"), last_rejected);
    let saved = recovery_state(&server.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(
        saved["desired"]["assignments"],
        json!([assignment.value().unwrap()])
    );
    assert_eq!(saved["enabled"], json!(["A"]));
    if expired_grace {
        assert_eq!(saved["runtime_active"], true);
    }
}

#[test]
fn sigterm_keeps_first_batch_error_and_records_later_cleanup() {
    let mut fixture = Fixture::new();
    fixture.install(vec![fixture.assignment("A")]);
    let (mut worker, mut peer) = fixture.failing_worker("A");
    let ticket = worker.ticket;
    let pid = worker.owned.id();
    worker.owned.request_stop().unwrap();
    wait_for_cpu_worker_exit(&mut worker);
    let exit = worker.exit.unwrap();
    assert!(!exit.success());

    send_wrong_worker_request(&mut peer, ticket);
    send(
        &mut peer,
        &json!({"event":"retired","request":ticket.request,"clean":true,"ok":false,
            "error":"later retirement error"}),
    )
    .unwrap();
    peer.write_all(b"malformed JSON\n").unwrap();
    let server = &mut fixture.server;
    server.active.insert("A".into(), worker);
    server.persist(None, true).unwrap();

    let cleanup = server.retire_until(
        None,
        &wlr_platform::StopToken::default(),
        Instant::now() - Duration::from_secs(1),
    );
    server.finish_stop(cleanup).unwrap();

    let retired = &server.active["A"];
    assert_eq!(retired.ticket, ticket);
    assert_eq!(retired.owned.id(), pid);
    assert_eq!(retired.exit, Some(exit));
    assert_eq!(retired.clean, Some(true));
    let first_error = "worker receipt request mismatch";
    assert_eq!(retired.error.as_deref(), Some(first_error));
    let output = &server.state.outputs["A"];
    assert!(server.launch_stop("A").is_none());
    let failure = output.last_failure.as_ref().unwrap();
    assert_eq!(failure.code, ProblemCode::ProcessExited);
    assert!(failure.message.as_deref().unwrap().ends_with(first_error));
    let saved = recovery_state(&server.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(saved["runtime_active"], false);
    assert_eq!(saved["failures"]["A"]["code"], "process-exited");
    assert_eq!(saved["failures"]["A"]["message"], json!(failure.message));
}

#[cfg(target_os = "linux")]
fn assert_failure_after_stop_does_not_save_recovery_required(quiesce: bool) {
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("A");
    fixture.install(vec![assignment]);
    let (stream, peer) = UnixStream::pair().unwrap();
    let worker = fixture.owned_child_worker(
        "A",
        "content-fail-on-stop",
        Stdio::from(OwnedFd::from(peer)),
        stream,
    );
    let server = &mut fixture.server;
    server.enabled.insert("A".into());
    server.active.insert("A".into(), worker);
    server.persist(None, true).unwrap();
    assert!(server.recovery_requirement("A").is_none());
    if quiesce {
        accept_independent_quiesce(server);
    }
    server.begin_shutdown();

    let worker = server.active.get_mut("A").unwrap();
    assert_eq!(worker.stage, Stage::Active);
    assert!(worker.owned.try_wait().unwrap().is_none());
    worker.owned.request_stop().unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while worker.exit.is_none() {
        observe_worker_retirement(worker).unwrap();
        assert!(Instant::now() < deadline, "worker must fail after SIGTERM");
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(worker.clean, Some(true));
    assert_eq!(worker.exit.unwrap().code(), Some(1));
    // Exercise the fault path that normally creates the recovery requirement.
    let worker = server.active.remove("A").unwrap();
    assert!(!server.active_exited("A", &worker).unwrap());
    assert!(server.output_requires_recovery("A"));
    server.active.insert("A".into(), worker);

    server
        .terminate(None, &wlr_platform::StopToken::default())
        .unwrap();
    let saved = recovery_state(&server.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(saved["runtime_active"], false);
    let failure = &saved["failures"]["A"];
    assert!(failure.get("recovery_required").is_none(), "{saved}");
    assert!(
        failure["message"]
            .as_str()
            .unwrap()
            .contains(CONTENT_FAILURE_ON_STOP),
        "{failure}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn failure_after_sigterm_does_not_save_recovery_required() {
    assert_failure_after_stop_does_not_save_recovery_required(false);
}

#[cfg(target_os = "linux")]
#[test]
fn failure_after_quiesce_accept_does_not_save_recovery_required() {
    assert_failure_after_stop_does_not_save_recovery_required(true);
}

#[test]
fn compositor_loss_failure_is_not_recovery() {
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("A");
    fixture.install(vec![assignment]);
    let (mut worker, mut peer) = fixture.failing_worker("A");
    worker.owned.request_stop().unwrap();
    wait_for_cpu_worker_exit(&mut worker);
    send(
        &mut peer,
        &json!({"event":"retired","request":1,"clean":true,"ok":false,
            "error":"controlled Wayland transport failure","cause":"compositor-lost"}),
    )
    .unwrap();
    let server = &mut fixture.server;
    server.enabled.insert("A".into());
    server.active.insert("A".into(), worker);
    server.poll().unwrap();
    assert!(server.active.is_empty());
    assert!(server.recovery_requirement("A").is_none());
    assert!(server.state.outputs["A"].last_failure.is_some());

    server
        .terminate(None, &wlr_platform::StopToken::default())
        .unwrap();
    let saved = recovery_state(&server.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(saved["runtime_active"], false);
    let failure = &saved["failures"]["A"];
    assert!(failure.get("recovery_required").is_none(), "{saved}");
    assert!(
        failure["message"]
            .as_str()
            .unwrap()
            .contains("controlled Wayland transport failure"),
        "{failure}"
    );
}

/// A refused `retired` frame changes nothing: the whole frame is checked
/// before the worker state is written.
#[test]
fn refused_retired_receipt_leaves_the_worker_unchanged() {
    let mut fixture = Fixture::new();
    fixture.install(vec![fixture.assignment("A")]);
    let (mut worker, _peer) = fixture.cpu_worker("A");
    let request = worker.ticket.request;
    for frame in [
        // A cause, but no cleanup receipt.
        json!({"event":"retired","request":request,"ok":false,"error":"gone",
            "cause":"compositor-lost"}),
        // A failure cause on a successful retirement.
        json!({"event":"retired","request":request,"clean":true,"ok":true,
            "cause":"compositor-lost"}),
        // An unknown cause.
        json!({"event":"retired","request":request,"clean":true,"ok":false,
            "cause":"unknown"}),
        // An unknown limit, even when the cause is valid.
        json!({"event":"retired","request":request,"clean":true,"ok":false,
            "cause":"compositor-lost","exhausted":"unknown"}),
        json!({"event":"retired","request":request,"clean":true,"ok":true,
            "exhausted":"memory"}),
        json!({"event":"retired","request":request,"clean":true,"ok":false,
            "exhausted":"tasks"}),
    ] {
        assert!(record_retirement(&mut worker, &frame).is_err(), "{frame}");
        assert!(!worker.compositor_lost, "{frame}");
        assert_eq!(worker.exhausted, None, "{frame}");
        assert_eq!(worker.clean, None, "{frame}");
        assert_eq!(worker.error, None, "{frame}");
    }
}

#[test]
fn later_retirement_receipt_keeps_reported_memory_exhaustion() {
    let mut fixture = Fixture::new();
    let (mut worker, _peer) = fixture.cpu_worker("A");
    let request = worker.ticket.request;
    record_retirement(
        &mut worker,
        &json!({"event":"retired","request":request,
            "clean":false,"ok":false,"exhausted":"memory"}),
    )
    .unwrap();
    record_retirement(
        &mut worker,
        &json!({"event":"retired","request":request,"clean":true,"ok":true}),
    )
    .unwrap();
    assert_eq!(worker.clean, Some(true));
    assert_eq!(worker.exhausted, Some(ResourceLimit::Memory));
}

#[cfg(target_os = "linux")]
#[test]
fn web_stop_reports_clean_memory_exhaustion_to_manager() {
    use wlr_control::protocol::ProblemCode;

    for stage in [Stage::Active, Stage::Retiring] {
        let mut fixture = Fixture::new();
        let assignment = fixture.assignment("A");
        fixture.install(vec![assignment]);
        let (mut worker, mut peer) = fixture.failing_worker("A");
        worker.stage = stage;
        let (control, events) = WorkerControl::for_test(worker.ticket);
        control.factory_enter().unwrap();
        assert_eq!(events.try_recv().unwrap()["event"], "preparing-source");

        let (mut playback, _page) = crate::web::memory_exhausted_playback_for_test();
        playback.report_analysis(&control);
        let result = crate::shared_host::retire_managed_browser(&mut playback, &control);
        let error = result
            .as_ref()
            .expect_err("memory exhaustion fails the source");
        assert!(format!("{error:#}").contains("web shutdown"), "{error:#}");
        control.finish(&result).unwrap();
        let receipt = events.try_recv().unwrap();
        assert_eq!(receipt["event"], "retired");
        assert_eq!(receipt["clean"], true);
        assert_eq!(receipt["ok"], false);
        assert_eq!(receipt["exhausted"], "memory");

        worker.owned.request_stop().unwrap();
        wait_for_cpu_worker_exit(&mut worker);
        assert!(!worker.exit.unwrap().success());
        send(&mut peer, &receipt).unwrap();
        let server = &mut fixture.server;
        if stage == Stage::Active {
            server.enabled.insert("A".into());
        }
        server.active.insert("A".into(), worker);
        server.poll().unwrap();

        assert!(server.active.is_empty());
        assert!(server.quarantine.is_empty());
        let output = &server.state.outputs["A"];
        assert!(!output.running);
        assert!(server.launch_stop("A").is_none());
        assert_eq!(
            output.last_failure.as_ref().unwrap().code,
            ProblemCode::ResourceExhausted
        );
        let status = server.status().unwrap();
        assert_eq!(status["outputs"][0]["stage"], "stopped");
        assert!(status["outputs"][0]["recovery"].is_null());
        let saved = recovery_state(&server.store.read().unwrap().unwrap()).unwrap();
        assert_eq!(saved["failures"]["A"]["code"], "resource-exhausted");
        assert!(saved["failures"]["A"].get("recovery_required").is_none());
    }
}

#[test]
fn unfenced_active_cleanup_unconfirmed_after_reconnect_fails_start_once() {
    use wlr_control::protocol::{RejectedCode, Reply, TransactionPhase};

    const OUTPUT: &str = "A";
    let mut fixture = Fixture::new();
    fixture.install(vec![fixture.scene_assignment(OUTPUT)]);
    let (worker, mut peer) = fixture.cpu_worker(OUTPUT);
    let ticket = worker.ticket;
    let request = ticket.request;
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

    let reply = run_accepted(
        server,
        Request::Start {
            outputs: outputs(Some(OUTPUT)),
        },
    )
    .unwrap();
    let ServerFrame::Result {
        reply: Reply::Accepted { revision, .. },
        ..
    } = reply
    else {
        panic!("expected accepted start, got {reply:?}");
    };
    assert!(!server.recovery.fenced(ticket));
    assert!(!server.launch_owed_for(OUTPUT));
    assert_eq!(server.rejections.owed(OUTPUT), Some(revision));
    assert!(transaction_events(server).is_empty());

    send(
        &mut peer,
        &json!({"event":"cleanup-unconfirmed","request":request,"error":"controlled cleanup refusal"}),
    )
    .unwrap();
    for _ in 0..3 {
        server.poll().unwrap();
        server.settle_transactions();
    }

    assert!(!server.active.contains_key(OUTPUT));
    let [worker] = server.quarantine.as_slice() else {
        panic!("expected the unfenced active worker in quarantine");
    };
    assert_eq!(worker.ticket, ticket);
    assert!(server.output_requires_recovery(OUTPUT));
    assert_eq!(server.rejections.owed(OUTPUT), None);
    let events = transaction_events(server);
    assert!(
        matches!(
            events.as_slice(),
            [Event::Transaction {
                output,
                revision: failed_revision,
                phase: TransactionPhase::Failed,
                code: Some(RejectedCode::RecoveryRequired),
                message: Some(message),
                applied: None,
            }] if output == OUTPUT && *failed_revision == revision
                && message == "controlled cleanup refusal"
        ),
        "{events:?}"
    );
}

#[test]
fn unclean_active_oom_after_reconnect_fails_start() {
    use wlr_control::protocol::{Event, ProblemCode, RejectedCode, Reply, TransactionPhase};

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

    let reply = run_accepted(
        server,
        Request::Start {
            outputs: outputs(Some(OUTPUT)),
        },
    )
    .unwrap();
    let ServerFrame::Result {
        reply: Reply::Accepted { revision, .. },
        ..
    } = reply
    else {
        panic!("expected accepted start, got {reply:?}");
    };
    assert_eq!(server.rejections.owed(OUTPUT), Some(revision));
    assert!(transaction_events(server).is_empty());

    let worker = server.active.get_mut(OUTPUT).unwrap();
    worker.owned.request_stop().unwrap();
    wait_for_cpu_worker_exit(worker);
    send(
        &mut peer,
        &json!({"event":"retired","request":request,"clean":false,"ok":false,
            "exhausted":"memory"}),
    )
    .unwrap();
    server.poll().unwrap();
    server.settle_transactions();

    assert!(!server.active.contains_key(OUTPUT));
    let events = transaction_events(server);
    assert!(
        matches!(
            events.as_slice(),
            [Event::Transaction {
                output,
                revision: failed_revision,
                phase: TransactionPhase::Failed,
                code: Some(RejectedCode::ActivationFailed),
                applied: None,
                ..
            }] if output == OUTPUT && *failed_revision == revision
        ),
        "{events:?}"
    );
    assert_eq!(server.rejections.owed(OUTPUT), None);
    for _ in 0..2 {
        server.poll().unwrap();
        server.settle_transactions();
        assert_eq!(transaction_events(server), events);
    }
    assert_eq!(
        server
            .recovery_requirement(OUTPUT)
            .map(|problem| &problem.code),
        Some(&ProblemCode::ResourceExhausted)
    );
}

#[cfg(target_os = "linux")]
#[test]
fn clean_old_and_candidate_oom_in_one_poll() {
    use wlr_control::protocol::{Event, ProblemCode, RejectedCode, TransactionPhase};

    const OUTPUT: &str = "A";
    let mut fixture = Fixture::new();
    let old = fixture.assignment(OUTPUT);
    let next = Assignment {
        output: OUTPUT.into(),
        ..fixture.assignment("candidate")
    };
    fixture.install(vec![old.clone()]);
    let (mut active, mut old_peer) = fixture.cpu_worker(OUTPUT);
    let (mut candidate, mut candidate_peer) = fixture.failing_worker(OUTPUT);
    let server = &mut fixture.server;
    let old_ticket = prepare_independent_ticket(server, old);
    server
        .state
        .activated(OUTPUT, old_ticket, Instant::now())
        .unwrap();
    server.state.retired_old(OUTPUT, old_ticket).unwrap();
    server.state.committed(OUTPUT, old_ticket).unwrap();
    active.ticket = old_ticket;
    server.active.insert(OUTPUT.into(), active);
    server.enabled.insert(OUTPUT.into());

    let previous = server.desired_edit();
    let previous_enabled = server.enabled.clone();
    let touched = [OUTPUT.to_owned()].into();
    server.desired.insert(OUTPUT.into(), next.clone());
    server.persist(None, true).unwrap();
    server.arm_rejections(&previous, &previous_enabled, &touched);
    server.owe_transactions(&touched);
    let accepted = server.revision;

    let ticket = prepare_independent_ticket(server, next);
    candidate.ticket = ticket;
    candidate.transaction_revision = Some(accepted);
    candidate.sequence = ticket.connection;
    candidate.stage = Stage::Prepared;
    server.candidates.insert(OUTPUT.into(), candidate);
    send(
        &mut candidate_peer,
        &json!({"event":"first-present-submitted","request":ticket.request,
            "sequence":ticket.connection,"confirmation":0}),
    )
    .unwrap();
    server.poll().unwrap();
    assert_eq!(server.candidates[OUTPUT].stage, Stage::RetiringOld);
    expect_stop_command(&mut old_peer);
    assert!(transaction_events(server).is_empty());

    server
        .candidates
        .get_mut(OUTPUT)
        .unwrap()
        .owned
        .request_stop()
        .unwrap();
    // The manager will observe both exit statuses together with the receipts.
    let deadline = Instant::now() + Duration::from_secs(2);
    for (worker, success) in [
        (server.active.get_mut(OUTPUT).unwrap(), true),
        (server.candidates.get_mut(OUTPUT).unwrap(), false),
    ] {
        loop {
            if let Some(exit) = worker.owned.try_wait().unwrap() {
                assert_eq!(exit.success(), success);
                break;
            }
            assert!(Instant::now() < deadline, "owned CPU child did not exit");
            thread::sleep(Duration::from_millis(5));
        }
    }
    send(
        &mut old_peer,
        &json!({"event":"retired","request":old_ticket.request,"clean":true,"ok":true}),
    )
    .unwrap();
    send(
        &mut candidate_peer,
        &json!({"event":"retired","request":ticket.request,"clean":true,"ok":false,
            "exhausted":"memory"}),
    )
    .unwrap();
    server.poll().unwrap();

    let output = &server.state.outputs[OUTPUT];
    let failure = output.last_failure.as_ref().unwrap().clone();
    assert_eq!(failure.code, ProblemCode::ResourceExhausted);
    assert!(server.launch_stop(OUTPUT).is_none());
    assert!(output.pending.is_none());
    assert!(server.active.is_empty());
    assert!(server.candidates.is_empty());
    let events = transaction_events(server);
    assert!(
        matches!(
            events.as_slice(),
            [Event::Transaction {
                output,
                revision,
                phase: TransactionPhase::Failed,
                code: Some(RejectedCode::ActivationFailed),
                message: Some(message),
                applied: None,
            }] if output == OUTPUT && *revision == accepted && message.contains("memory limit reached")
                && failure.message.as_ref() == Some(message)
        ),
        "{events:?}"
    );
    assert_eq!(server.rejections.owed(OUTPUT), None);
    for _ in 0..2 {
        server.poll().unwrap();
        assert_eq!(transaction_events(server), events);
    }
    assert_eq!(
        server.state.outputs[OUTPUT].last_failure.as_ref(),
        Some(&failure)
    );
    let saved = recovery_state(&server.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(saved["failures"][OUTPUT]["code"], "resource-exhausted");
    assert_eq!(saved["failures"][OUTPUT]["message"], json!(failure.message));
}

#[cfg(target_os = "linux")]
#[test]
fn quiesce_stops_live_failed_worker_and_certifies() {
    use wlr_control::protocol::ProblemCode;

    for fenced in [true, false] {
        let mut fixture = Fixture::new();
        let assignment = fixture.assignment("A");
        fixture.install(vec![assignment]);
        let (mut worker, _peer) = if fenced {
            let (worker, peer) = fixture.failing_worker("A");
            (worker, Some(peer))
        } else {
            let (stream, peer) = UnixStream::pair().unwrap();
            (
                fixture.owned_child_worker(
                    "A",
                    "content-fail-on-stop",
                    Stdio::from(OwnedFd::from(peer)),
                    stream,
                ),
                None,
            )
        };
        let failure = if fenced {
            CONTROLLED_OUTPUT_FAILURE
        } else {
            CONTENT_FAILURE_ON_STOP
        };
        worker.stage = Stage::Failed;
        worker.error = Some(failure.into());
        assert!(worker.owned.try_wait().unwrap().is_none());
        let ticket = worker.ticket;
        let server = &mut fixture.server;
        if fenced {
            server
                .recovery
                .test_hold_removable_generation("A", ticket, &fixture.root);
        } else {
            server.recovery.test_hold_unfenced_generation("A", ticket);
        }
        server.recovery.failed_active(&worker);
        server.active.insert("A".into(), worker);
        server.enabled.insert("A".into());
        if fenced {
            server
                .state
                .failed("A", ProblemCode::ProcessExited, failure)
                .unwrap();
        } else {
            server
                .test_stop("A", ProblemCode::ProcessExited, failure)
                .unwrap();
        }
        server.persist(None, true).unwrap();
        let revision = server.revision;

        accept_independent_quiesce(server);
        assert!(
            server
                .active
                .get_mut("A")
                .unwrap()
                .owned
                .try_wait()
                .unwrap()
                .is_none()
        );
        server
            .terminate(None, &wlr_platform::StopToken::default())
            .unwrap();
        assert!(server.owns_nothing());
        assert!(server.owned_processes_reaped().unwrap());
        assert!(!server.recovery.shutdown_unclean());
        let saved = recovery_state(&server.store.read().unwrap().unwrap()).unwrap();
        assert_eq!(saved["runtime_active"], false);
        assert_eq!(saved["revision"], revision + 1);
        // With its scope the output was about to restart by itself: the next
        // start is that restart. Without one it waits for the user.
        assert_eq!(
            saved["failures"]["A"]["recovery_required"]["message"],
            json!((!fenced).then_some(failure))
        );
        let diagnostic = saved["failures"]["A"]["message"].as_str().unwrap();
        assert!(diagnostic.contains(failure), "{diagnostic}");
        if fenced {
            assert_eq!(
                diagnostic, failure,
                "the process's own reason, nothing else"
            );
            let receipt = retirement_receipt(server, "A");
            assert_eq!(receipt["root_exit"], WorkerExit::Code(3).value());
            assert!(receipt["clean_receipt"].is_null());
            assert!(
                !fixture
                    .root
                    .join(format!("worker-{}", ticket.request))
                    .exists()
            );
        } else {
            assert!(
                diagnostic.contains("clean_retirement=Some(true)"),
                "{diagnostic}"
            );
        }
    }
}

#[test]
fn quiesce_refuses_when_failed_worker_outlives_deadline() {
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("A");
    fixture.install(vec![assignment]);
    let (mut worker, _peer) = fixture.hung_worker("A");
    worker.stage = Stage::CleanupUnconfirmed;
    worker.error = Some("failed worker ignoring stop".into());
    let server = &mut fixture.server;
    let ticket = worker.ticket;
    server.recovery.test_hold_unfenced_generation("A", ticket);
    server.quarantine.push(worker);
    server.persist(None, true).unwrap();
    let before = server.store.read().unwrap().unwrap();

    accept_independent_quiesce(server);
    let error = server
        .terminate(None, &wlr_platform::StopToken::default())
        .unwrap_err();
    assert!(format!("{error:#}").contains("shutdown deadline elapsed"));
    assert!(server.recovery.shutdown_unclean());
    assert!(server.owned_processes_reaped().unwrap());
    let saved = server.store.read().unwrap().unwrap();
    assert_eq!(saved, before);
    assert_eq!(recovery_state(&saved).unwrap()["runtime_active"], true);
}

#[test]
fn independent_audio_failure_stays_scoped_to_its_output_before_quiesce() {
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("A");
    let (mut output, events, _commands) = crate::managed_audio::Output::cpu_channel();
    output.cpu_retirement(None);
    let slot = controller_audio::Slot::test_live(output, &assignment.project, None, 1);
    fixture.install(vec![assignment]);
    let server = &mut fixture.server;
    server.audio.insert("A".into(), slot);
    events
        .send(crate::managed_audio::Event::Fault(
            "audio output failed".into(),
        ))
        .unwrap();

    server.poll().unwrap();
    let failure = server.recovery_requirement("A").unwrap();
    assert_eq!(
        failure.code,
        wlr_control::protocol::ProblemCode::AudioFailed
    );
    accept_independent_quiesce(server);
    server
        .terminate(None, &wlr_platform::StopToken::default())
        .unwrap();
    assert!(server.audio.is_empty());
    let saved = recovery_state(&server.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(
        saved["failures"]["A"]["recovery_required"]["code"],
        "audio-failed"
    );
}

#[test]
fn empty_package_quiesce_does_not_fabricate_saved_state() {
    let mut fixture = Fixture::new();
    let (stream, _peer) = UnixStream::pair().unwrap();
    fixture.server.quiesce = Some(Quiesce {
        id: 1,
        stream,
        saved: None,
        from_revision: 0,
    });
    fixture.server.shutdown().unwrap();
    assert!(fixture.server.store.read().unwrap().is_none());
    assert_eq!(fixture.server.revision, 0);
}

#[cfg(target_os = "linux")]
pub(super) fn prepare_independent_ticket(server: &mut Server, assignment: Assignment) -> Ticket {
    let output = assignment.output.clone();
    let now = Instant::now();
    let pending = server.state.begin(assignment, now).unwrap();
    let ticket = server
        .state
        .observed_connection(
            &output,
            pending.request,
            1,
            Some(now + crate::manager::worker_prepare_limit(None)),
        )
        .unwrap();
    assert!(
        server
            .state
            .ready(
                &output,
                RenderReceipt {
                    ticket,
                    width: 1,
                    height: 1,
                    rgba_bytes: 4,
                },
                now
            )
            .unwrap()
    );
    ticket
}

#[cfg(target_os = "linux")]
mod audio_withdrawal {
    use super::*;
    use crate::managed_audio::{Command as AudioCommand, CutReceipt, Event as AudioEvent, Output};
    use crate::manager_runtime::controller_audio::Slot;
    use std::{
        io::{BufReader, ErrorKind},
        num::NonZeroU64,
        sync::mpsc::{Receiver, SyncSender, TryRecvError},
    };
    use wlr_control::protocol::ProblemCode;
    use wlr_platform::{VisualBinding, VisualWithdrawalReceipt, VisualWithdrawalRequest};

    struct Handoff {
        fixture: Fixture,
        old_peer: UnixStream,
        candidate_peer: UnixStream,
        events: SyncSender<AudioEvent>,
        commands: Receiver<AudioCommand>,
        withdrawal: VisualWithdrawalRequest,
    }

    fn withdrawal_event(old: &Worker, request: VisualWithdrawalRequest) -> Value {
        let receipt = crate::manager_visual::receipt_value(VisualWithdrawalReceipt {
            request,
            binding: request.expected,
        });
        json!({"event":"visual-withdrawn", "request":old.ticket.request,
            "sequence":old.sequence, "receipt":receipt})
    }

    impl Handoff {
        fn withdrawing() -> Self {
            Self::withdrawing_with_old_worker(Fixture::hung_worker)
        }

        fn withdrawing_with_old_worker(
            old_worker: fn(&mut Fixture, &str) -> (Worker, UnixStream),
        ) -> Self {
            Self::withdrawing_with_workers(old_worker, Fixture::hung_worker)
        }

        fn withdrawing_with_workers(
            old_worker: fn(&mut Fixture, &str) -> (Worker, UnixStream),
            candidate_worker: fn(&mut Fixture, &str) -> (Worker, UnixStream),
        ) -> Self {
            let mut fixture = Fixture::new();
            let assignment = fixture.assignment("A");
            fixture.install(vec![assignment.clone()]);
            let (mut old, old_peer) = old_worker(&mut fixture, "A");
            let (mut candidate, candidate_peer) = candidate_worker(&mut fixture, "A");
            let server = &mut fixture.server;
            server.enabled.insert("A".into());
            let old_ticket = server.state.reserve_group_root().unwrap();
            let binding = crate::manager_visual::binding(&json!({"connection":7,"surface":1,
                "geometry":1,"physical":[8,4],"logical":[8,4],"scale120":120}))
            .unwrap();
            old.ticket = old_ticket;
            old.visual = VisualRecord::reported(binding, true);
            old.audio_hosted = true;
            server.active.insert("A".into(), old);

            let project = assignment.project.clone();
            let ticket = prepare_independent_ticket(server, assignment);
            candidate.ticket = ticket;
            candidate.stage = Stage::Prepared;
            candidate.audio_hosted = true;
            server.candidates.insert("A".into(), candidate);
            let (output, events, commands) = Output::cpu_channel();
            server.audio.insert(
                "A".into(),
                Slot::test_group_candidate(output, &project, old_ticket.request, ticket.request),
            );
            Self::withdraw_after_readiness(fixture, old_peer, candidate_peer, events, commands)
        }

        fn withdraw_after_readiness(
            mut fixture: Fixture,
            mut old_peer: UnixStream,
            candidate_peer: UnixStream,
            events: SyncSender<AudioEvent>,
            commands: Receiver<AudioCommand>,
        ) -> Self {
            let server = &mut fixture.server;
            let request = NonZeroU64::new(server.candidates["A"].ticket.request).unwrap();
            let epoch = NonZeroU64::new(server.active["A"].ticket.request).unwrap();
            events.send(AudioEvent::CandidateReady(request)).unwrap();
            events.send(AudioEvent::ReserveReady(request)).unwrap();
            server.poll_controller_audio().unwrap();
            assert!(matches!(commands.try_recv().unwrap(),
                AudioCommand::RetireProducer(value) if value == request));
            assert_eq!(server.candidates["A"].stage, Stage::AudioHandoff);

            events
                .send(AudioEvent::ProducerJoined { request, epoch })
                .unwrap();
            server.poll_controller_audio().unwrap();
            assert_eq!(server.audio["A"].status()["phase"], "Withdrawing");
            let command = receive(&mut old_peer, 4096).unwrap();
            assert_eq!(command["command"], "withdraw-visual");
            let withdrawal = crate::manager_visual::request(&command["withdrawal"]).unwrap();
            Self {
                fixture,
                old_peer,
                candidate_peer,
                events,
                commands,
                withdrawal,
            }
        }

        fn withdrawal_event(&self, binding: VisualBinding) -> Value {
            withdrawal_event(
                &self.fixture.server.active["A"],
                VisualWithdrawalRequest {
                    expected: binding,
                    ..self.withdrawal
                },
            )
        }

        fn submit_first_present(&mut self) -> Ticket {
            assert!(matches!(self.commands.try_recv(), Err(TryRecvError::Empty)));
            let ticket = self.present_candidate();
            self.take_cut_window(ticket.request);
            self.assert_fresh_submit(ticket.request);
            ticket
        }

        fn present_candidate(&mut self) -> Ticket {
            let withdrawn = self.withdrawal_event(self.withdrawal.expected);
            let deadline = Instant::now() + Duration::from_secs(10);
            let server = &mut self.fixture.server;
            server.candidates.get_mut("A").unwrap().deadline = Some(deadline);

            send(&mut self.old_peer, &withdrawn).unwrap();
            server.poll().unwrap();
            let activate = receive(&mut self.candidate_peer, 4096).unwrap();
            assert_eq!(activate["command"], "activate");
            assert_eq!(activate["confirmation"], 0);
            let candidate = &server.candidates["A"];
            let ticket = candidate.ticket;
            let request = ticket.request;
            assert!(matches!(self.commands.try_recv().unwrap(),
                AudioCommand::VisualWithdrawn(value) if value.get() == request));
            assert!(matches!(self.commands.try_recv(), Err(TryRecvError::Empty)));
            assert!(server.active["A"].visual.withdrawn);

            send(
                &mut self.candidate_peer,
                &json!({"event":"first-present-submitted", "request":request,
                    "sequence":candidate.sequence, "confirmation":0}),
            )
            .unwrap();
            server.poll().unwrap();
            assert_eq!(server.audio["A"].status()["phase"], "AwaitCut");
            ticket
        }

        fn take_cut_window(&self, request: u64) -> Instant {
            let AudioCommand::VisualWindow {
                request: window_request,
                deadline,
            } = self.commands.try_recv().unwrap()
            else {
                panic!("expected a visual cut window before FreshSubmit");
            };
            assert_eq!(window_request.get(), request);
            deadline
        }

        fn assert_fresh_submit(&self, request: u64) {
            assert!(matches!(self.commands.try_recv().unwrap(),
                AudioCommand::FreshSubmit(value) if value.get() == request));
        }

        fn queue_cut(&self, request: u64) {
            let cut = CutReceipt::parse(
                &json!({"request":request, "generation":1, "output_frame":480,
                    "epoch":request, "origin":0, "ordinal":1}),
                request,
            )
            .unwrap();
            self.events.send(AudioEvent::Cut(cut)).unwrap();
        }

        fn assert_cut_and_stop(&mut self, request: u64) {
            let cut = receive(&mut self.candidate_peer, 4096).unwrap();
            assert_eq!(cut["command"], "audio-cut");
            assert_eq!(cut["cut"]["request"], request);
            assert_eq!(
                receive(&mut self.old_peer, 4096).unwrap()["command"],
                "stop"
            );
        }

        fn assert_no_activation(&mut self) {
            let commands: Vec<_> = self.commands.try_iter().collect();
            assert!(
                commands
                    .iter()
                    .all(|command| matches!(command, AudioCommand::Stop)),
                "unexpected audio commands (by discriminant): {:?}",
                commands
                    .iter()
                    .map(std::mem::discriminant)
                    .collect::<Vec<_>>()
            );
            self.candidate_peer.set_nonblocking(true).unwrap();
            for line in BufReader::new(&mut self.candidate_peer).lines() {
                match line {
                    Ok(line) => {
                        let command: Value = serde_json::from_str(&line).unwrap();
                        assert_ne!(command["command"], "activate", "{command}");
                    }
                    Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                    Err(error) => panic!("reading candidate commands: {error}"),
                }
            }
        }
    }

    #[test]
    fn pointer_settings_supersede_a_withdrawing_handoff() {
        use wlr_control::protocol::{
            Applied, Event, ManagerSettings, RejectedCode, Reply, TransactionPhase,
        };

        let mut handoff =
            Handoff::withdrawing_with_workers(Fixture::cpu_worker, Fixture::cpu_worker);
        let server = &mut handoff.fixture.server;
        fs::write(
            server.desired["A"].project.join("scene.json"),
            br#"{"general":{"cameraparallax":true,"orthogonalprojection":{"width":64,"height":64}},"objects":[]}"#,
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let candidate = server.candidates.get_mut("A").unwrap();
        candidate.deadline = Some(deadline);
        candidate.launched.takes_pointer = true;
        candidate.launched.pointer_enabled = true;
        let superseded_ticket = candidate.ticket;
        assert!(server.desktop.manager().pointer);
        assert!(server.assignment_pointer_use(&server.desired["A"]).takes());
        server.persist(None, true).unwrap();
        server.owe_transactions(&["A".to_owned()].into());
        let superseded_revision = server.revision;

        let reply = run_accepted(
            server,
            changes::service(&ManagerSettings {
                pointer: Some(false),
                ..ManagerSettings::default()
            }),
        )
        .unwrap();
        let revision = match reply {
            ServerFrame::Result {
                reply: Reply::Status(status),
                ..
            } => status.revision,
            ServerFrame::Result {
                reply: Reply::Changed { revision, .. },
                ..
            } => revision,
            reply => panic!("expected accepted settings, got {reply:?}"),
        };
        assert!(revision > superseded_revision);
        let failed = Event::Transaction {
            output: "A".into(),
            phase: TransactionPhase::Failed,
            revision: superseded_revision,
            message: Some(format!(
                "superseded by a newer change (revision {revision})"
            )),
            code: Some(RejectedCode::Superseded),
            applied: None,
        };
        assert_eq!(
            transaction_events(server).as_slice(),
            std::slice::from_ref(&failed)
        );
        assert_eq!(server.rejections.owed("A"), Some(revision));
        assert!(server.recovery_requirement("A").is_none());
        assert_eq!(server.audio["A"].status()["phase"], "Stopping");
        assert!(server.launch_owed_for("A"));
        assert_eq!(server.candidates["A"].ticket, superseded_ticket);

        for (worker, peer) in [
            (server.active.get_mut("A").unwrap(), &mut handoff.old_peer),
            (
                server.candidates.get_mut("A").unwrap(),
                &mut handoff.candidate_peer,
            ),
        ] {
            assert_eq!(worker.stage, Stage::Retiring);
            assert_eq!(receive(peer, 4096).unwrap()["command"], "stop");
            send(
                peer,
                &json!({"event":"retired", "request":worker.ticket.request,
                "sequence":worker.sequence, "clean":true, "ok":true}),
            )
            .unwrap();
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                if let Some(exit) = worker.owned.try_wait().unwrap() {
                    assert!(exit.success());
                    break;
                }
                assert!(Instant::now() < deadline, "worker did not exit after stop");
                thread::yield_now();
            }
        }
        // The active worker stays tracked through the poll that reaps the candidate.
        for _ in 0..2 {
            server.poll().unwrap();
            assert!(server.recovery_requirement("A").is_none());
        }
        assert!(!server.active.contains_key("A"));
        assert!(!server.candidates.contains_key("A"));
        assert!(server.launch_owed_for("A"));

        let (replacement, mut replacement_peer) = handoff.fixture.cpu_worker("A");
        group_runtime::transitions::seam::hand_in_output_candidate(replacement);
        let server = &mut handoff.fixture.server;
        // The synthetic audio channel has no actor to join.
        server.audio.remove("A").unwrap();
        server.poll().unwrap();
        assert!(server.recovery_requirement("A").is_none());
        let candidate = &server.candidates["A"];
        assert_ne!(candidate.ticket, superseded_ticket);
        assert!(candidate.launched.takes_pointer && !candidate.launched.pointer_enabled);
        let request = candidate.ticket.request;
        for event in [
            json!({"event":"configuring","request":request,"sequence":1}),
            json!({"event":"prepared","request":request,"sequence":1,"width":1,"height":1,"rgba_bytes":4}),
            json!({"event":"first-present-submitted","request":request,"sequence":1,"confirmation":0}),
            json!({"event":"first-present-submitted","request":request,"sequence":1,"confirmation":1}),
        ] {
            send(&mut replacement_peer, &event).unwrap();
            server.poll().unwrap();
            assert!(server.recovery_requirement("A").is_none());
        }
        assert_eq!(server.active["A"].ticket.request, request);
        assert_eq!(server.rejections.owed("A"), None);
        assert_eq!(
            transaction_events(server),
            [
                failed,
                Event::Transaction {
                    output: "A".into(),
                    phase: TransactionPhase::Committed,
                    revision,
                    message: None,
                    code: None,
                    applied: Some(Applied::FirstFrame),
                }
            ]
        );
    }

    #[test]
    fn pointer_settings_preserve_the_candidate_awaiting_audio_cut() {
        use wlr_control::protocol::{ManagerSettings, Reply};

        let mut handoff =
            Handoff::withdrawing_with_workers(Fixture::cpu_worker, Fixture::cpu_worker);
        let withdrawn = handoff.withdrawal_event(handoff.withdrawal.expected);
        let server = &mut handoff.fixture.server;
        fs::write(
            server.desired["A"].project.join("scene.json"),
            br#"{"general":{"cameraparallax":true,"orthogonalprojection":{"width":64,"height":64}},"objects":[]}"#,
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let candidate = server.candidates.get_mut("A").unwrap();
        candidate.deadline = Some(deadline);
        candidate.launched.takes_pointer = true;
        candidate.launched.pointer_enabled = true;
        let ticket = candidate.ticket;
        let request = ticket.request;
        let sequence = candidate.sequence;
        assert!(server.desktop.manager().pointer);
        assert!(server.assignment_pointer_use(&server.desired["A"]).takes());
        server.persist(None, true).unwrap();
        server.owe_transactions(&["A".to_owned()].into());
        let previous_revision = server.revision;

        send(&mut handoff.old_peer, &withdrawn).unwrap();
        server.poll().unwrap();
        assert_eq!(
            receive(&mut handoff.candidate_peer, 4096).unwrap()["command"],
            "activate"
        );
        assert!(matches!(handoff.commands.try_recv().unwrap(),
            AudioCommand::VisualWithdrawn(value) if value.get() == request));
        send(
            &mut handoff.candidate_peer,
            &json!({"event":"first-present-submitted", "request":request,
                "sequence":sequence, "confirmation":0}),
        )
        .unwrap();
        server.poll().unwrap();
        assert!(matches!(handoff.commands.try_recv().unwrap(),
            AudioCommand::VisualWindow { request: value, .. } if value.get() == request));
        assert!(matches!(handoff.commands.try_recv().unwrap(),
            AudioCommand::FreshSubmit(value) if value.get() == request));
        assert_eq!(server.audio["A"].status()["phase"], "AwaitCut");
        server
            .audio
            .get_mut("A")
            .unwrap()
            .test_set_cut_deadline(deadline);

        let reply = run_accepted(
            server,
            changes::service(&ManagerSettings {
                pointer: Some(false),
                ..ManagerSettings::default()
            }),
        )
        .unwrap();
        let revision = match reply {
            ServerFrame::Result {
                reply: Reply::Changed { status, .. },
                ..
            } => status.revision,
            reply => panic!("expected settings status, got {reply:?}"),
        };
        assert!(revision > previous_revision);
        assert_eq!(server.candidates["A"].stage, Stage::AudioHandoff);
        handoff.candidate_peer.set_nonblocking(true).unwrap();
        assert_eq!(
            handoff.candidate_peer.read(&mut [0]).unwrap_err().kind(),
            ErrorKind::WouldBlock,
            "settings supersession sent a command to the presenting candidate"
        );

        let cut = CutReceipt::parse(
            &json!({"request":request, "generation":1, "output_frame":480,
                "epoch":request, "origin":0, "ordinal":1}),
            request,
        )
        .unwrap();
        handoff.events.send(AudioEvent::Cut(cut)).unwrap();
        server.poll_controller_audio().unwrap();
        assert_eq!(
            receive(&mut handoff.candidate_peer, 4096).unwrap()["command"],
            "audio-cut"
        );
        assert_eq!(
            receive(&mut handoff.old_peer, 4096).unwrap()["command"],
            "stop"
        );
        let old = server.active.get_mut("A").unwrap();
        assert_eq!(old.stage, Stage::Retiring);
        send(
            &mut handoff.old_peer,
            &json!({"event":"retired", "request":old.ticket.request,
                "sequence":old.sequence, "clean":true, "ok":true}),
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(exit) = old.owned.try_wait().unwrap() {
                assert!(exit.success());
                break;
            }
            assert!(Instant::now() < deadline, "old worker did not retire");
            thread::yield_now();
        }

        server.poll().unwrap();
        assert_eq!(
            receive(&mut handoff.candidate_peer, 4096).unwrap()["command"],
            "confirm-active"
        );
        send(
            &mut handoff.candidate_peer,
            &json!({"event":"first-present-submitted", "request":request,
                "sequence":sequence, "confirmation":1}),
        )
        .unwrap();
        server.poll().unwrap();
        assert_eq!(
            receive(&mut handoff.candidate_peer, 4096).unwrap()["command"],
            "permit-audio"
        );
        assert_eq!(server.active["A"].ticket, ticket);
        assert!(server.recovery_requirement("A").is_none());
        // The synthetic audio slot has no actor retirement to unblock the launch.
        assert_eq!(server.rejections.owed("A"), Some(revision));
        assert!(server.launch_owed_for("A"));
    }

    #[test]
    fn slow_visual_handoff_leaves_the_cut_window_for_audio() {
        let mut handoff =
            Handoff::withdrawing_with_workers(Fixture::cpu_worker, Fixture::cpu_worker);
        let early_window = match handoff.commands.try_recv() {
            Ok(AudioCommand::VisualWindow { request, deadline }) => {
                assert_eq!(request.get(), handoff.withdrawal.sequence);
                Some(deadline)
            }
            Err(TryRecvError::Empty) => None,
            _ => panic!("unexpected audio command after ProducerJoined"),
        };
        let ticket = handoff.present_candidate();
        let visual_elapsed = Duration::from_millis(90);
        let audio_elapsed = Duration::from_millis(20);
        // Only a window opened at ProducerJoined includes the visual delay.
        let (deadline, elapsed) = match early_window {
            Some(deadline) => (deadline, visual_elapsed + audio_elapsed),
            None => (handoff.take_cut_window(ticket.request), audio_elapsed),
        };
        handoff.assert_fresh_submit(ticket.request);

        // Move the deadline to simulate elapsed time without waiting for it.
        let server = &mut handoff.fixture.server;
        server
            .audio
            .get_mut("A")
            .unwrap()
            .test_set_cut_deadline(deadline - elapsed);
        // Judge the window at the cut boundary before the actor reports acceptance.
        server.poll_controller_audio().unwrap();
        handoff.queue_cut(ticket.request);
        let server = &mut handoff.fixture.server;
        server.poll_controller_audio().unwrap();
        assert_eq!(server.audio["A"].status()["phase"], "RetiringOld");
        assert!(server.recovery_requirement("A").is_none());
        handoff.assert_cut_and_stop(ticket.request);
    }

    #[test]
    fn missing_visual_withdrawal_times_out_at_handoff_deadline() {
        let mut handoff = Handoff::withdrawing();
        let server = &mut handoff.fixture.server;
        server.candidates.get_mut("A").unwrap().deadline = Some(Instant::now());

        server.poll().unwrap();
        let cause = "owned worker AudioHandoff deadline elapsed";
        let recovery = server.recovery_requirement("A").unwrap();
        assert_eq!(recovery.code, ProblemCode::ActivationFailed);
        assert_eq!(recovery.message.as_deref(), Some(cause));
        assert_eq!(server.audio["A"].status()["phase"], "Stopping");
        assert_eq!(server.candidates["A"].stage, Stage::Failed);
        assert_eq!(server.active["A"].stage, Stage::Retiring);
        assert_eq!(
            receive(&mut handoff.old_peer, 4096).unwrap()["command"],
            "stop"
        );
        handoff.assert_no_activation();
    }

    #[test]
    fn queued_cut_is_delivered_after_manager_cut_deadline() {
        let mut handoff =
            Handoff::withdrawing_with_workers(Fixture::cpu_worker, Fixture::cpu_worker);
        let ticket = handoff.submit_first_present();
        handoff.queue_cut(ticket.request);

        let server = &mut handoff.fixture.server;
        server
            .audio
            .get_mut("A")
            .unwrap()
            .test_set_cut_deadline(Instant::now() - Duration::from_secs(1));
        server.poll_controller_audio().unwrap();
        assert_eq!(server.audio["A"].status()["phase"], "RetiringOld");
        assert!(server.audio["A"].status()["failure"].is_null());
        assert!(server.recovery_requirement("A").is_none());
        handoff.assert_cut_and_stop(ticket.request);
    }

    #[test]
    fn expired_cut_window_without_a_queued_cut_fails_handoff() {
        let mut handoff =
            Handoff::withdrawing_with_workers(Fixture::cpu_worker, Fixture::cpu_worker);
        handoff.submit_first_present();

        let server = &mut handoff.fixture.server;
        server
            .audio
            .get_mut("A")
            .unwrap()
            .test_set_cut_deadline(Instant::now() - Duration::from_secs(1));
        let cause = "visual-to-audio cut budget elapsed";
        assert_eq!(
            server.poll_controller_audio().unwrap_err().to_string(),
            cause
        );
        let audio = server.audio["A"].status();
        assert_eq!(audio["phase"], "Failed");
        assert_eq!(audio["failure"], cause);
        assert_eq!(server.active["A"].stage, Stage::Retiring);
        assert_eq!(server.candidates["A"].stage, Stage::Retiring);
        let recovery = server.recovery_requirement("A").unwrap();
        assert_eq!(recovery.code, ProblemCode::AudioFailed);
        assert_eq!(recovery.message.as_deref(), Some(cause));
    }

    #[test]
    fn later_retired_keeps_cut_as_first_error() {
        use wlr_control::protocol::{Event, RejectedCode, TransactionPhase};

        let mut handoff =
            Handoff::withdrawing_with_workers(Fixture::failing_worker, Fixture::cpu_worker);
        handoff.submit_first_present();
        let server = &mut handoff.fixture.server;
        let revision = server.revision;
        server.owe_transactions(&["A".to_owned()].into());
        server.candidates.get_mut("A").unwrap().transaction_revision = Some(revision);
        server
            .audio
            .get_mut("A")
            .unwrap()
            .test_set_cut_deadline(Instant::now() - Duration::from_secs(1));

        let cause = "visual-to-audio cut budget elapsed";
        assert!(transaction_events(server).is_empty());
        assert_eq!(
            server.poll_controller_audio().unwrap_err().to_string(),
            cause
        );
        let expected = [Event::Transaction {
            output: "A".into(),
            phase: TransactionPhase::Failed,
            revision,
            message: Some(cause.into()),
            code: Some(RejectedCode::ActivationFailed),
            applied: None,
        }];
        assert_eq!(transaction_events(server), expected);

        let old = &server.active["A"];
        send(
            &mut handoff.old_peer,
            &json!({"event":"retired", "request":old.ticket.request, "sequence":old.sequence,
                "clean":true, "ok":false, "error":"later"}),
        )
        .unwrap();
        let candidate = &server.candidates["A"];
        send(
            &mut handoff.candidate_peer,
            &json!({"event":"retired", "request":candidate.ticket.request,
                "sequence":candidate.sequence, "clean":true, "ok":true}),
        )
        .unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        while !server.active.is_empty() || !server.candidates.is_empty() {
            server.poll().unwrap();
            assert!(
                Instant::now() < deadline,
                "owned CPU workers did not retire"
            );
            thread::yield_now();
        }
        // The old worker's nonzero exit exposes both its cleanup receipt and
        // its first error in the output's last failure. The failed cut is what
        // still needs `recover`.
        assert!(server.quarantine.is_empty());
        let exit = WorkerExit::Code(3).value();
        let diagnostic = format!(
            "owned worker cleanup was not acknowledged; exit={exit}; clean_retirement=Some(true); first_error={cause}"
        );
        let status = server.status().unwrap();
        assert_eq!(status["outputs"][0]["recovery"].as_str(), Some(cause));
        assert_eq!(
            server.state.outputs["A"]
                .last_failure
                .as_ref()
                .and_then(|failure| failure.message.as_deref()),
            Some(diagnostic.as_str())
        );
        for _ in 0..2 {
            server.poll().unwrap();
            server.settle_transactions();
            assert_eq!(transaction_events(server), expected);
            assert_eq!(server.rejections.owed("A"), None);
        }
    }

    #[test]
    fn expired_cut_fails_accepted_revision_once() {
        use wlr_control::protocol::{Event, RejectedCode, Reply, TransactionPhase};

        let mut fixture = Fixture::new();
        let previous = fixture.scene_assignment("A");
        // The same wallpaper, louder: the change is its sound.
        let next = previous.clone();
        fixture.install(vec![previous.clone()]);
        fixture.server.set_test_volume(&previous, 40, false);
        let (mut old, old_peer) = fixture.cpu_worker("A");
        let (candidate, mut candidate_peer) = fixture.cpu_worker("A");
        let server = &mut fixture.server;
        server.enabled.insert("A".into());

        let old_ticket = prepare_independent_ticket(server, previous);
        server
            .state
            .activated("A", old_ticket, Instant::now())
            .unwrap();
        server.state.retired_old("A", old_ticket).unwrap();
        server.state.committed("A", old_ticket).unwrap();
        let binding = crate::manager_visual::binding(&json!({"connection":7,"surface":1,
            "geometry":1,"physical":[8,4],"logical":[8,4],"scale120":120}))
        .unwrap();
        old.ticket = old_ticket;
        old.visual = VisualRecord::reported(binding, true);
        old.audio_hosted = true;
        // Its sound cannot change live: the louder one is another process.
        old.sound_rebuild = true;
        server.active.insert("A".into(), old);

        group_runtime::transitions::seam::hand_in_output_candidate(candidate);
        server.set_test_volume(&next, 65, false);
        let request = changes::choose(std::slice::from_ref(&next));
        let reply = run_accepted(server, request).unwrap();
        let ServerFrame::Result {
            reply: Reply::Changed { revision, .. },
            ..
        } = reply
        else {
            panic!("expected apply to be accepted, got {reply:?}");
        };
        assert_eq!(
            server.rejections.owed("A"),
            Some(revision),
            "{:?}",
            server.events
        );

        // The launch seam skips audio bootstrap. Give the candidate a CPU audio actor.
        let candidate = server.candidates.get_mut("A").unwrap();
        candidate.audio_hosted = true;
        let request = candidate.ticket.request;
        let (output, events, commands) = Output::cpu_channel();
        server.audio.insert(
            "A".into(),
            Slot::test_group_candidate(output, &next.project, old_ticket.request, request),
        );
        for event in [
            json!({"event":"configuring", "request":request, "sequence":1}),
            json!({"event":"prepared", "request":request, "sequence":1, "width":1,
                "height":1, "rgba_bytes":4}),
        ] {
            send(&mut candidate_peer, &event).unwrap();
        }
        server.poll().unwrap();

        let mut handoff =
            Handoff::withdraw_after_readiness(fixture, old_peer, candidate_peer, events, commands);
        handoff.submit_first_present();
        let server = &mut handoff.fixture.server;
        assert!(transaction_events(server).is_empty());
        assert_eq!(server.rejections.owed("A"), Some(revision));
        let last_rejected = server.rejections.wire("A");
        server
            .audio
            .get_mut("A")
            .unwrap()
            .test_set_cut_deadline(Instant::now() - Duration::from_secs(1));

        let reason = "visual-to-audio cut budget elapsed";
        assert_eq!(
            server.poll_controller_audio().unwrap_err().to_string(),
            reason
        );
        let expected = [Event::Transaction {
            output: "A".into(),
            phase: TransactionPhase::Failed,
            revision,
            message: Some(reason.into()),
            code: Some(RejectedCode::ActivationFailed),
            applied: None,
        }];
        assert_eq!(transaction_events(server), expected);
        assert_eq!(server.rejections.owed("A"), None);
        let recovery = crate::manager::problem(ProblemCode::AudioFailed, reason);
        assert_eq!(server.recovery_requirement("A"), Some(&recovery));

        for (worker, peer) in [
            (&server.active["A"], &mut handoff.old_peer),
            (&server.candidates["A"], &mut handoff.candidate_peer),
        ] {
            assert_eq!(worker.stage, Stage::Retiring);
            assert_eq!(receive(peer, 4096).unwrap()["command"], "stop");
            send(
                peer,
                &json!({"event":"retired", "request":worker.ticket.request,
                    "sequence":worker.sequence, "clean":true, "ok":true}),
            )
            .unwrap();
        }
        for _ in 0..2 {
            server.poll().unwrap();
            server.settle_transactions();
            assert_eq!(transaction_events(server), expected);
            assert_eq!(server.rejections.owed("A"), None);
            assert_eq!(server.recovery_requirement("A"), Some(&recovery));
        }
        assert_eq!(server.desired["A"], next);
        assert_eq!(server.rejections.wire("A"), last_rejected);
    }

    #[test]
    fn audio_cut_write_failure_fails_accepted_revision_once() {
        use wlr_control::protocol::{Event, RejectedCode, TransactionPhase};

        let mut handoff =
            Handoff::withdrawing_with_workers(Fixture::cpu_worker, Fixture::cpu_worker);
        let ticket = handoff.submit_first_present();
        handoff.queue_cut(ticket.request);
        handoff
            .candidate_peer
            .shutdown(std::net::Shutdown::Both)
            .unwrap();

        let server = &mut handoff.fixture.server;
        let revision = server.revision;
        server.owe_transactions(&["A".to_owned()].into());
        server.candidates.get_mut("A").unwrap().transaction_revision = Some(revision);
        server
            .audio
            .get_mut("A")
            .unwrap()
            .test_set_cut_deadline(Instant::now() + Duration::from_secs(60));
        assert!(transaction_events(server).is_empty());

        let fault = server.poll_controller_audio().unwrap_err();
        assert_eq!(
            fault
                .downcast_ref::<std::io::Error>()
                .map(std::io::Error::kind),
            Some(ErrorKind::BrokenPipe),
            "audio-cut must fail in the socket write: {fault:#}"
        );
        let reason = bounded(&fault);
        let expected = [Event::Transaction {
            output: "A".into(),
            phase: TransactionPhase::Failed,
            revision,
            message: Some(reason.clone()),
            code: Some(RejectedCode::ActivationFailed),
            applied: None,
        }];
        assert_eq!(transaction_events(server), expected);
        assert_eq!(server.rejections.owed("A"), None);
        assert_eq!(server.audio["A"].status()["phase"], "Failed");
        assert_eq!(server.active["A"].stage, Stage::Retiring);
        assert_eq!(server.candidates["A"].stage, Stage::Retiring);
        assert_eq!(
            server.recovery_requirement("A"),
            Some(&crate::manager::problem(ProblemCode::AudioFailed, &reason))
        );

        handoff.queue_cut(ticket.request);
        let server = &mut handoff.fixture.server;
        server.poll_controller_audio().unwrap();
        server.settle_transactions();
        assert_eq!(transaction_events(server), expected);
        assert_eq!(server.rejections.owed("A"), None);
    }

    #[test]
    fn unmute_commits_hosted_scene_while_another_output_waits() {
        use crate::manager::Connection;
        use wlr_control::protocol::{Applied, Event, Reply, TransactionPhase};

        let mut fixture = Fixture::new();
        let muted = fixture.assignment("A");
        fs::write(
            muted.project.join("scene.json"),
            br#"{"general":{"orthogonalprojection":{"width":64,"height":64}},
                "objects":[{"sound":["loop.wav"],"playbackmode":"loop","startsilent":false}]}"#,
        )
        .unwrap();
        let waiting = fixture.scene_assignment("B");
        fixture.install(vec![muted.clone(), waiting.clone()]);
        fixture.server.set_test_volume(&muted, 40, true);
        let (mut old, old_peer) = fixture.cpu_worker("A");
        let (candidate, mut candidate_peer) = fixture.cpu_worker("A");
        let (mut waiting_worker, mut waiting_peer) = fixture.cpu_worker("B");
        let server = &mut fixture.server;
        server.enabled.extend(["A".into(), "B".into()]);

        let old_ticket = prepare_independent_ticket(server, muted.clone());
        server
            .state
            .activated("A", old_ticket, Instant::now())
            .unwrap();
        server.state.retired_old("A", old_ticket).unwrap();
        server.state.committed("A", old_ticket).unwrap();
        let binding = crate::manager_visual::binding(&json!({"connection":7,"surface":1,
            "geometry":1,"physical":[8,4],"logical":[8,4],"scale120":120}))
        .unwrap();
        old.ticket = old_ticket;
        old.visual = VisualRecord::reported(binding, true);
        old.audio_hosted = true;
        server.active.insert("A".into(), old);
        let (output, events, commands) = Output::cpu_channel();
        let mut slot = Slot::test_live(output, &muted.project, None, old_ticket.request);
        slot.test_mute_active_source();
        server.audio.insert("A".into(), slot);

        let waiting_ticket = server.state.begin(waiting.clone(), Instant::now()).unwrap();
        let waiting_ticket = server
            .state
            .observed_connection("B", waiting_ticket.request, 0, None)
            .unwrap();
        waiting_worker.ticket = waiting_ticket;
        waiting_worker.sequence = 0;
        waiting_worker.stage = Stage::Waiting;
        server.candidates.insert("B".into(), waiting_worker);

        // The same wallpaper, unmuted.
        let unmuted = muted.clone();
        server.set_test_volume(&unmuted, 40, false);
        group_runtime::transitions::seam::hand_in_output_candidate(candidate);
        let reply = run_accepted(server, changes::choose([&unmuted])).unwrap();
        let ServerFrame::Result {
            reply: Reply::Changed { revision, .. },
            ..
        } = reply
        else {
            panic!("expected unmute to be accepted, got {reply:?}");
        };
        assert_eq!(server.desired["A"], unmuted);
        assert_eq!(server.state.outputs["A"].confirmed.as_ref(), Some(&muted));
        assert!(!server.audio["A"].serves_audible_playback());

        // The worker-launch seam bypasses the hosted audio bootstrap.
        let ticket = server.candidates["A"].ticket;
        let _clock = server
            .prepare_controller_audio(&unmuted, ticket, "00000000000000000000000000000000")
            .unwrap()
            .expect("hosted audio clock");
        server.candidates.get_mut("A").unwrap().audio_hosted = true;
        let request = ticket.request;
        let AudioCommand::Prepare(preparation) = commands.try_recv().unwrap() else {
            panic!("expected audio Prepare for the unmute candidate");
        };
        assert_eq!(preparation.clock.identity().request.get(), request);
        for event in [
            json!({"event":"configuring", "request":request, "sequence":1}),
            json!({"event":"prepared", "request":request, "sequence":1, "width":1,
                "height":1, "rgba_bytes":4}),
        ] {
            send(&mut candidate_peer, &event).unwrap();
        }
        server.poll().unwrap();
        assert_eq!(server.candidates["A"].stage, Stage::Prepared);

        let mut handoff =
            Handoff::withdraw_after_readiness(fixture, old_peer, candidate_peer, events, commands);
        let ticket = handoff.submit_first_present();
        assert_eq!(ticket.request, request);
        handoff.queue_cut(request);
        handoff.fixture.server.poll_controller_audio().unwrap();
        handoff.assert_cut_and_stop(request);

        let server = &mut handoff.fixture.server;
        let old = server.active.get_mut("A").unwrap();
        assert_eq!(old.stage, Stage::Retiring);
        send(
            &mut handoff.old_peer,
            &json!({"event":"retired", "request":old_ticket.request,
            "sequence":old.sequence, "clean":true, "ok":true}),
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(exit) = old.owned.try_wait().unwrap() {
                assert!(exit.success());
                break;
            }
            assert!(Instant::now() < deadline, "old worker did not retire");
            thread::yield_now();
        }
        server.poll().unwrap();
        assert_eq!(
            receive(&mut handoff.candidate_peer, 4096).unwrap()["command"],
            "confirm-active"
        );
        send(
            &mut handoff.candidate_peer,
            &json!({"event":"first-present-submitted", "request":request,
            "sequence":ticket.connection, "confirmation":1}),
        )
        .unwrap();
        server.poll().unwrap();
        assert_eq!(
            receive(&mut handoff.candidate_peer, 4096).unwrap()["command"],
            "permit-audio"
        );

        let active = &server.active["A"];
        assert_eq!(active.ticket, ticket);
        assert_eq!(active.stage, Stage::Active);
        let state = &server.state.outputs["A"];
        assert!(state.running);
        assert_eq!(state.confirmed.as_ref(), Some(&unmuted));
        assert!(server.launch_stop("A").is_none());
        assert_eq!(
            server.audio["A"].test_view(),
            ("Live".to_owned(), request, request, false)
        );
        assert!(server.audio["A"].serves_audible_playback());

        assert!(server.enabled.contains("B"));
        assert_eq!(server.desired["B"], waiting);
        let worker = &server.candidates["B"];
        assert_eq!(worker.ticket, waiting_ticket);
        assert_eq!(worker.stage, Stage::Waiting);
        let state = &server.state.outputs["B"];
        assert_eq!(state.connection, Connection::Absent);
        assert!(state.pending.as_ref().unwrap().awaits_output());
        assert!(server.launch_stop("B").is_none());
        waiting_peer.set_nonblocking(true).unwrap();
        assert_eq!(
            waiting_peer.read(&mut [0]).unwrap_err().kind(),
            ErrorKind::WouldBlock
        );
        assert_eq!(
            transaction_events(server),
            [Event::Transaction {
                output: "A".into(),
                phase: TransactionPhase::Committed,
                revision,
                message: None,
                code: None,
                applied: Some(Applied::FirstFrame),
            }]
        );
    }

    #[test]
    fn withdrawn_old_worker_retires_cleanly_after_audio_cut() {
        let mut handoff = Handoff::withdrawing_with_old_worker(Fixture::cpu_worker);
        let withdrawn = handoff.withdrawal_event(handoff.withdrawal.expected);
        let server = &mut handoff.fixture.server;
        let deadline = Instant::now() + Duration::from_secs(10);
        server.candidates.get_mut("A").unwrap().deadline = Some(deadline);

        send(&mut handoff.old_peer, &withdrawn).unwrap();
        server.poll().unwrap();
        assert_eq!(
            receive(&mut handoff.candidate_peer, 4096).unwrap()["command"],
            "activate"
        );
        let candidate = &server.candidates["A"];
        let ticket = candidate.ticket;
        let request = ticket.request;
        assert!(matches!(handoff.commands.try_recv().unwrap(),
            AudioCommand::VisualWithdrawn(value) if value.get() == request));
        let old = &server.active["A"];
        assert!(old.visual.withdrawn);
        assert_eq!(old.stage, Stage::Active);
        assert!(old.exit.is_none() && old.error.is_none());
        assert!(server.recovery_requirement("A").is_none());

        send(
            &mut handoff.candidate_peer,
            &json!({"event":"first-present-submitted", "request":request,
                "sequence":candidate.sequence, "confirmation":0}),
        )
        .unwrap();
        server.poll().unwrap();
        assert!(matches!(handoff.commands.try_recv().unwrap(),
            AudioCommand::VisualWindow { request: value, .. } if value.get() == request));
        assert!(matches!(handoff.commands.try_recv().unwrap(),
            AudioCommand::FreshSubmit(value) if value.get() == request));

        let cut = CutReceipt::parse(
            &json!({"request":request, "generation":1, "output_frame":480,
                "epoch":request, "origin":0, "ordinal":1}),
            request,
        )
        .unwrap();
        handoff.events.send(AudioEvent::Cut(cut)).unwrap();
        // Deliver stop before polling the child exit so the peer can report cleanup.
        server.poll_controller_audio().unwrap();
        assert_eq!(
            receive(&mut handoff.candidate_peer, 4096).unwrap()["command"],
            "audio-cut"
        );
        assert_eq!(
            receive(&mut handoff.old_peer, 4096).unwrap()["command"],
            "stop"
        );
        let old = server.active.get_mut("A").unwrap();
        assert_eq!(old.stage, Stage::Retiring);
        send(
            &mut handoff.old_peer,
            &json!({"event":"retired", "request":old.ticket.request,
                "sequence":old.sequence, "clean":true, "ok":true}),
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        let exit = loop {
            if let Some(exit) = old.owned.try_wait().unwrap() {
                break exit;
            }
            assert!(Instant::now() < deadline, "old worker did not retire");
            thread::yield_now();
        };
        assert!(exit.success());

        server.poll().unwrap();
        assert_eq!(
            receive(&mut handoff.candidate_peer, 4096).unwrap()["command"],
            "confirm-active"
        );
        assert!(server.recovery_requirement("A").is_none());
        let candidate = server
            .candidates
            .get("A")
            .or_else(|| server.active.get("A"))
            .unwrap();
        assert_eq!(candidate.ticket, ticket);
        assert!(matches!(candidate.stage, Stage::Confirming | Stage::Active));
        assert!(candidate.error.is_none());
    }

    /// With sound hosted by the manager the old process parks only once the
    /// handoff ended at the audio cut: before it, it keeps its sound and
    /// gets nothing but the withdrawal.
    #[test]
    fn withdrawn_old_worker_parks_only_after_audio_cut() {
        let mut handoff = Handoff::withdrawing_with_old_worker(Fixture::cpu_worker);
        let root = handoff.fixture.root.clone();
        let server = &mut handoff.fixture.server;
        let project = server.state.outputs["A"]
            .confirmed
            .as_ref()
            .unwrap()
            .project
            .clone();
        fs::write(
            project.join("scene.json"),
            br#"{"general":{"orthogonalprojection":{"width":64,"height":64}},"objects":[]}"#,
        )
        .unwrap();
        server.recovery.test_capability(&root);
        let old_ticket = server.active["A"].ticket;
        server
            .recovery
            .test_hold_removable_generation("A", old_ticket, &root);
        let request = handoff.present_candidate().request;
        handoff.take_cut_window(request);
        handoff.assert_fresh_submit(request);
        let server = &mut handoff.fixture.server;
        server.poll().unwrap();
        handoff.old_peer.set_nonblocking(true).unwrap();
        let mut byte = [0];
        assert!(
            matches!(std::io::Read::read(&mut handoff.old_peer, &mut byte),
                Err(error) if error.kind() == ErrorKind::WouldBlock),
            "nothing reaches the old process before the cut"
        );
        handoff.old_peer.set_nonblocking(false).unwrap();

        handoff.queue_cut(request);
        let server = &mut handoff.fixture.server;
        server.poll_controller_audio().unwrap();
        assert_eq!(
            receive(&mut handoff.candidate_peer, 4096).unwrap()["command"],
            "audio-cut"
        );
        let park = receive(&mut handoff.old_peer, 4096).unwrap();
        assert_eq!(park["command"], "park", "{park}");
        assert_eq!(park["request"], old_ticket.request);
        send(
            &mut handoff.old_peer,
            &json!({"event":"parked","request":old_ticket.request,"nonce":park["nonce"],
                "report":{"gpu_bytes":0,"sound":"released","position_ns":0}}),
        )
        .unwrap();
        let server = &mut handoff.fixture.server;
        server.poll().unwrap();
        assert_eq!(
            receive(&mut handoff.candidate_peer, 4096).unwrap()["command"],
            "confirm-active"
        );
        assert!(!server.active.contains_key("A") || server.active["A"].ticket.request == request);
        assert_eq!(
            server.recovery.parked_outputs(),
            BTreeSet::from(["A".to_owned()])
        );
        assert!(!server.recovery.has_generation(old_ticket.request));
    }

    fn assert_candidate_disconnect_retires_old(receipt_before_disconnect: bool) {
        let mut handoff = Handoff::withdrawing_with_old_worker(Fixture::cpu_worker);
        let withdrawn = handoff.withdrawal_event(handoff.withdrawal.expected);
        let server = &mut handoff.fixture.server;
        let deadline = Instant::now() + Duration::from_secs(10);
        server.candidates.get_mut("A").unwrap().deadline = Some(deadline);

        if receipt_before_disconnect {
            send(&mut handoff.old_peer, &withdrawn).unwrap();
            server.poll().unwrap();
            assert_eq!(
                receive(&mut handoff.candidate_peer, 4096).unwrap()["command"],
                "activate"
            );
            assert!(matches!(
                handoff.commands.try_recv().unwrap(),
                AudioCommand::VisualWithdrawn(_)
            ));
        }
        let old = &server.active["A"];
        let ticket = old.ticket;
        let sequence = old.sequence;
        assert_eq!(old.visual.withdrawn, receipt_before_disconnect);
        assert_eq!(old.stage, Stage::Active);
        assert!(old.exit.is_none());

        handoff
            .candidate_peer
            .shutdown(std::net::Shutdown::Both)
            .unwrap();
        server.poll().unwrap();
        let old = &server.active["A"];
        assert_eq!(old.stage, Stage::Retiring);
        assert!(old.deadline.is_some());
        assert_eq!(
            receive(&mut handoff.old_peer, 4096).unwrap()["command"],
            "stop"
        );
        let recovery = server.recovery_requirement("A").cloned().unwrap();
        assert_eq!(recovery.code, ProblemCode::ActivationFailed);

        if !receipt_before_disconnect {
            send(&mut handoff.old_peer, &withdrawn).unwrap();
            server.poll().unwrap();
            let old = &server.active["A"];
            assert!(old.visual.withdrawn);
            assert_eq!(old.stage, Stage::Retiring);
            assert!(old.error.is_none());
            assert!(matches!(
                handoff.commands.try_recv(),
                Ok(AudioCommand::Stop)
            ));
            assert!(matches!(
                handoff.commands.try_recv(),
                Err(TryRecvError::Empty)
            ));
        }

        send(
            &mut handoff.old_peer,
            &json!({"event":"retired", "request":ticket.request,
                "sequence":sequence, "clean":true, "ok":true}),
        )
        .unwrap();
        // The hung candidate keeps the old slot in the map. Confirm the
        // manager still observed and reaped the old child with clean retirement.
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            server.poll().unwrap();
            let old = &server.active["A"];
            if let Some(exit) = old.exit {
                assert!(exit.success());
                assert!(old.retirement_confirmed());
                assert!(old.error.is_none());
                break;
            }
            assert!(Instant::now() < deadline, "old worker did not retire");
            thread::yield_now();
        }
        assert_eq!(server.launch_stop("A").cloned(), Some(recovery));
    }

    #[test]
    fn candidate_disconnect_before_withdrawal_receipt_retires_old() {
        assert_candidate_disconnect_retires_old(false);
    }

    #[test]
    fn candidate_disconnect_after_withdrawal_receipt_retires_old() {
        assert_candidate_disconnect_retires_old(true);
    }

    #[test]
    fn compositor_loss_during_withdrawal_allows_restart_without_recovery() {
        use group_runtime::transitions::seam;
        use wlr_control::protocol::{Event, RejectedCode, TransactionPhase};

        let mut handoff =
            Handoff::withdrawing_with_workers(Fixture::cpu_worker, Fixture::failing_worker);
        let server = &mut handoff.fixture.server;
        fs::write(
            server.desired["A"].project.join("scene.json"),
            br#"{"general":{"orthogonalprojection":{"width":64,"height":64}},"objects":[]}"#,
        )
        .unwrap();
        server.persist(None, true).unwrap();
        server.owe_transactions(&["A".to_owned()].into());
        let revision = server.revision;
        let deadline = Instant::now() + Duration::from_secs(10);
        let candidate = server.candidates.get_mut("A").unwrap();
        candidate.deadline = Some(deadline);
        let reason = "controlled Wayland transport failure";
        send(
            &mut handoff.candidate_peer,
            &json!({"event":"retired", "request":candidate.ticket.request,
                "sequence":candidate.sequence, "clean":true, "ok":false,
                "error":reason, "cause":"compositor-lost"}),
        )
        .unwrap();
        // The fake candidate exits with an error after its clean receipt.
        candidate.owned.request_stop().unwrap();

        server.poll().unwrap();
        let old = &server.active["A"];
        assert_eq!(old.stage, Stage::Retiring);
        assert_eq!(
            receive(&mut handoff.old_peer, 4096).unwrap()["command"],
            "stop"
        );
        send(
            &mut handoff.old_peer,
            &json!({"event":"retired", "request":old.ticket.request,
                "sequence":old.sequence, "clean":true, "ok":true}),
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while server.active.contains_key("A") || server.candidates.contains_key("A") {
            assert!(Instant::now() < deadline, "handoff workers did not retire");
            server.poll().unwrap();
            thread::yield_now();
        }
        assert!(server.quarantine.is_empty());

        server.audio.get_mut("A").unwrap().test_actor_retired();
        let stop = wlr_platform::StopToken::default();
        server.terminate(None, &stop).unwrap();
        assert_eq!(
            transaction_events(server),
            [Event::Transaction {
                output: "A".into(),
                phase: TransactionPhase::Failed,
                revision,
                message: Some(reason.into()),
                code: Some(RejectedCode::ActivationFailed),
                applied: None,
            }]
        );
        let saved = recovery_state(&server.store.read().unwrap().unwrap()).unwrap();
        assert_eq!(saved["runtime_active"], false);

        let directory = server.directory.clone();
        let fixture = &mut handoff.fixture;
        let spare = fixture.root.join("spare-restore");
        let placeholder = Server::restore(
            Store::open(&spare).unwrap(),
            &spare,
            crate::desktop_id::DesktopId::for_test(1),
        )
        .unwrap();
        drop(std::mem::replace(&mut fixture.server, placeholder));
        fixture.server = Server::restore(
            Store::reopen(&directory).unwrap(),
            &directory,
            crate::desktop_id::DesktopId::for_test(1),
        )
        .unwrap();
        fixture.server.memory_roots = memory_roots(&fixture.root);
        fixture.server.installation = install::Installation::fixture(&fixture.root);
        let server = &mut fixture.server;
        let output = &server.state.outputs["A"];
        assert!(server.launch_stop("A").is_none(), "{saved}");
        assert_eq!(
            output.last_failure.as_ref(),
            Some(&crate::manager::problem(
                ProblemCode::ActivationFailed,
                reason
            ))
        );

        seam::record_separate_starts();
        server.restore_intent(&stop).unwrap();
        let starts = seam::separate_starts();
        assert!(
            matches!(starts.as_slice(), [(output, _)] if output == "A"),
            "{starts:?}"
        );
    }

    #[test]
    fn late_withdrawal_after_audio_failure_preserves_retirement_and_first_failure() {
        let mut handoff = Handoff::withdrawing();
        handoff
            .events
            .send(AudioEvent::Fault("controlled audio handoff failure".into()))
            .unwrap();
        let server = &mut handoff.fixture.server;
        let old = &server.active["A"];
        let retired = json!({"event":"retired", "request":old.ticket.request,
            "sequence":old.sequence, "clean":true, "ok":true});
        let withdrawn = handoff.withdrawal_event(handoff.withdrawal.expected);
        handoff
            .old_peer
            .write_all(format!("{withdrawn}\n{retired}\n").as_bytes())
            .unwrap();

        let server = &mut handoff.fixture.server;
        server.poll().unwrap();
        let cause =
            "controller audio: controlled audio handoff failure; final accepted boundary: None";
        let old = &server.active["A"];
        assert_eq!(old.error.as_deref(), Some(cause));
        assert_eq!(old.clean, Some(true));
        assert!(old.visual.withdrawn);
        let audio = server.audio["A"].status();
        assert_eq!(audio["phase"], "Failed");
        assert_eq!(audio["failure"], cause);
        let recovery = server.recovery_requirement("A").unwrap();
        assert_eq!(recovery.code, ProblemCode::AudioFailed);
        assert_eq!(recovery.message.as_deref(), Some(cause));
        handoff.assert_no_activation();
    }

    #[test]
    fn withdrawal_receipt_survives_stop_drain() {
        let mut handoff = Handoff::withdrawing();
        let withdrawn = handoff.withdrawal_event(handoff.withdrawal.expected);
        send(&mut handoff.old_peer, &withdrawn).unwrap();

        let server = &mut handoff.fixture.server;
        assert!(!server.active["A"].visual.withdrawn);
        assert!(server.owners("A").showing.is_some());
        server.cancel_controller_candidate("A");

        let old = &server.active["A"];
        assert_eq!(old.stage, Stage::Retiring);
        assert!(
            old.visual.withdrawn,
            "stop must account for the queued receipt"
        );
        assert!(server.owners("A").showing.is_none());
        assert_eq!(
            receive(&mut handoff.old_peer, 4096).unwrap()["command"],
            "stop"
        );
        handoff.assert_no_activation();
    }

    #[test]
    fn unsolicited_withdrawal_preserves_visual_owner() {
        use group_runtime::output_owners::{IndependentSlot, Owner};

        let mut handoff = Handoff::withdrawing();
        let foreign = VisualWithdrawalRequest {
            sequence: handoff.withdrawal.sequence + 1,
            ..handoff.withdrawal
        };
        let server = &mut handoff.fixture.server;
        stop_worker(
            server.candidates.get_mut("A").unwrap(),
            crate::manager_runtime::leave::Leave::test(),
        )
        .unwrap();
        let old = &server.active["A"];
        let old_ticket = old.ticket;
        let unsolicited = withdrawal_event(old, foreign);
        let requested = withdrawal_event(old, handoff.withdrawal);
        drop(server.audio.remove("A").unwrap());

        send(&mut handoff.old_peer, &unsolicited).unwrap();
        server.poll().unwrap();
        assert!(
            !server.active["A"].visual.withdrawn,
            "foreign nonce after slot removal"
        );
        assert!(matches!(server.owners("A").showing,
            Some(Owner::Independent { slot: IndependentSlot::Active, ticket }) if ticket == old_ticket));

        send(&mut handoff.old_peer, &requested).unwrap();
        server.poll().unwrap();
        assert!(server.active["A"].visual.withdrawn);
        assert!(server.owners("A").showing.is_none());

        let mut fixture = Fixture::new();
        let assignment = fixture.assignment("A");
        let (output, _events, _commands) = Output::cpu_channel();
        let (mut old, mut peer) = fixture.hung_worker("A");
        old.visual = VisualRecord::reported(foreign.expected, true);
        old.audio_hosted = true;
        let old_ticket = old.ticket;
        let unsolicited = withdrawal_event(&old, foreign);
        let slot = Slot::test_live(output, &assignment.project, None, old_ticket.request);
        fixture.install(vec![assignment]);
        let server = &mut fixture.server;
        server.audio.insert("A".into(), slot);
        server.enabled.insert("A".into());
        server.active.insert("A".into(), old);

        send(&mut peer, &unsolicited).unwrap();
        server.poll().unwrap();
        let old = &server.active["A"];
        assert_eq!(old.stage, Stage::Active);
        assert!(!old.visual.withdrawn);
        assert!(old.error.is_none());
        assert!(matches!(server.owners("A").showing,
            Some(Owner::Independent { slot: IndependentSlot::Active, ticket }) if ticket == old_ticket));
    }

    #[test]
    fn foreign_binding_in_batch_preserves_handoff_until_requested_withdrawal() {
        use group_runtime::output_owners::{IndependentSlot, Owner};

        let mut handoff =
            Handoff::withdrawing_with_workers(Fixture::cpu_worker, Fixture::cpu_worker);
        let mut foreign_binding = handoff.withdrawal.expected;
        foreign_binding.surface_generation += 1;
        let foreign = handoff.withdrawal_event(foreign_binding);
        let server = &mut handoff.fixture.server;
        let old_ticket = server.active["A"].ticket;
        let interval =
            json!({"event":"frame-interval", "request":old_ticket.request, "interval_ns":42});
        let audio_before = server.audio["A"].status();
        drop(take_journal());
        handoff
            .old_peer
            .write_all(format!("{interval}\n{foreign}\n").as_bytes())
            .unwrap();

        server.poll().unwrap();
        let old = &server.active["A"];
        assert_eq!(old.stage, Stage::Active);
        assert_eq!(old.applied_interval, Some(Duration::from_nanos(42)));
        assert!(old.error.is_none());
        assert!(!old.visual.withdrawn);
        assert_eq!(old.visual.withdrawal.unwrap().request, handoff.withdrawal);
        assert!(matches!(server.owners("A").showing,
            Some(Owner::Independent { slot: IndependentSlot::Active, ticket }) if ticket == old_ticket));
        assert_eq!(server.audio["A"].status(), audio_before);
        assert_eq!(server.candidates["A"].stage, Stage::AudioHandoff);
        assert!(server.recovery_requirement("A").is_none());
        assert_eq!(
            take_journal(),
            [
                "manager output \"A\": ignoring visual-withdrawn: stale/mismatched native withdrawal receipt"
            ]
        );
        handoff.assert_no_activation();

        handoff.submit_first_present();
    }

    #[test]
    fn withdrawal_on_candidate_socket_preserves_active_workers_pending_receipt() {
        let mut handoff =
            Handoff::withdrawing_with_workers(Fixture::cpu_worker, Fixture::cpu_worker);
        let withdrawn = handoff.withdrawal_event(handoff.withdrawal.expected);
        send(&mut handoff.candidate_peer, &withdrawn).unwrap();

        let server = &mut handoff.fixture.server;
        server.poll().unwrap();
        let old = &server.active["A"];
        assert_eq!(old.stage, Stage::Active);
        assert!(!old.visual.withdrawn);
        assert_eq!(old.visual.withdrawal.unwrap().request, handoff.withdrawal);
        assert!(server.controller_withdrawal_pending("A"));
        let candidate = &server.candidates["A"];
        assert_eq!(candidate.stage, Stage::AudioHandoff);
        assert!(candidate.error.is_none());
        assert!(server.recovery_requirement("A").is_none());

        handoff.submit_first_present();
    }

    #[test]
    fn stop_drain_ignores_stale_sequence_and_records_requested_withdrawal() {
        let mut handoff =
            Handoff::withdrawing_with_workers(Fixture::cpu_worker, Fixture::cpu_worker);
        let withdrawn = handoff.withdrawal_event(handoff.withdrawal.expected);
        let mut stale = withdrawn.clone();
        stale["sequence"] = json!(handoff.fixture.server.active["A"].sequence + 1);
        handoff
            .old_peer
            .write_all(format!("{stale}\n{withdrawn}\n").as_bytes())
            .unwrap();

        let old = handoff.fixture.server.active.get_mut("A").unwrap();
        stop_worker(old, crate::manager_runtime::leave::Leave::test()).unwrap();
        assert_eq!(old.stage, Stage::Retiring);
        assert!(old.visual.withdrawal.is_none());
        assert!(old.visual.withdrawn);
        handoff.assert_no_activation();
    }
}

#[test]
fn malformed_worker_event_preserves_status_prefix_and_later_retirement() {
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("A");
    fixture.install(vec![assignment]);
    let (worker, mut peer) = fixture.cpu_worker("A");
    let request = worker.ticket.request;
    fixture.server.active.insert("A".into(), worker);
    let interval = json!({"event":"frame-interval", "request":request, "interval_ns":42});
    let retired = json!({"event":"retired", "request":request, "clean":true, "ok":true});
    peer.write_all(format!("{interval}\ninvalid JSON\n{retired}\n").as_bytes())
        .unwrap();

    let server = &mut fixture.server;
    server.poll().unwrap();
    let worker = &server.active["A"];
    assert_eq!(worker.applied_interval, Some(Duration::from_nanos(42)));
    assert_eq!(worker.clean, Some(true));
    assert!(worker.input.is_empty());
    assert!(worker.error.is_some());
    assert_eq!(worker.stage, Stage::Retiring);
}

#[test]
fn closed_recovery_worker_records_retirement_after_malformed_event() {
    let mut fixture = Fixture::new();
    let (worker, mut peer) = fixture.cpu_worker("A");
    let ticket = worker.ticket;
    let server = &mut fixture.server;
    server.recovery.test_hold_unfenced_generation("A", ticket);
    server
        .recovery
        .close(ticket, "recovery requested", Instant::now());
    assert!(server.recovery.closed(ticket));
    server.active.insert("A".into(), worker);

    let malformed = "invalid JSON";
    let retired = json!({"event":"retired","request":ticket.request,"clean":true,"ok":false,
        "error":"later worker failure"});
    peer.write_all(format!("{malformed}\n{retired}\n").as_bytes())
        .unwrap();

    server.poll_owned_recovery().unwrap();
    let worker = &server.active["A"];
    let parse_error = serde_json::from_str::<Value>(malformed)
        .unwrap_err()
        .to_string();
    assert_eq!(worker.clean, Some(true));
    assert_eq!(worker.error.as_deref(), Some(parse_error.as_str()));
}

fn retirement_receipt(server: &Server, name: &str) -> Value {
    let status = server.recovery.status();
    let receipts = status["receipts"].as_array().unwrap();
    let mut own = receipts.iter().filter(|receipt| receipt["output"] == name);
    let receipt = own.next().expect("a receipt of the output");
    assert!(own.next().is_none(), "{status}");
    receipt.clone()
}

/// The reason a process gives reaches the status, the Store and the receipt
/// whole: it was cut to 64 characters inside a JSON of receipts.
#[cfg(target_os = "linux")]
#[test]
fn the_reason_of_a_crash_is_kept_whole() {
    let reason = format!(
        "GPU initialization failed: no suitable graphics adapter found; {}",
        "é".repeat(400)
    );
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("A");
    fixture.install(vec![assignment]);
    let (mut worker, peer) = fixture.failing_worker("A");
    let server = &mut fixture.server;
    server.enabled.insert("A".into());
    server
        .recovery
        .test_hold_removable_generation("A", worker.ticket, &fixture.root);
    worker.owned.request_stop().unwrap();
    wait_for_cpu_worker_exit(&mut worker);
    worker.exit = None;
    server.active.insert("A".into(), worker);
    let mut peer = peer;
    send(
        &mut peer,
        &json!({"event":"retired","request":1,"clean":false,"ok":false,"error":reason}),
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while server.recovery.generation_history(1).is_none() {
        assert!(Instant::now() < deadline, "the generation did not retire");
        let _ = server.poll();
        thread::sleep(Duration::from_millis(5));
    }
    let status = server.wire_status(&mut Default::default());
    let output = &status.outputs[0];
    let shown = output.last_failure.as_ref().unwrap();
    assert_eq!(shown.message.as_deref(), Some(reason.as_str()));
    assert!(output.recovery.is_none(), "the manager restarts it itself");
    assert_eq!(retirement_receipt(server, "A")["failure"], reason);
    let saved: Value = serde_json::from_slice(&server.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(saved["failures"]["A"]["message"], reason);
}

/// `ContentError` shows its source in its own text and as its source.
#[test]
fn a_cause_is_told_once() {
    let cause = std::io::Error::from_raw_os_error(2);
    let error = anyhow::Error::new(wlr_content::ContentError::Io {
        asset: "project directory".into(),
        source: cause,
    })
    .context("wallpaper /w");
    assert_eq!(
        crate::manager::error_text(&error),
        "wallpaper /w: project directory: No such file or directory (os error 2)"
    );
}

#[test]
fn a_cut_reason_ends_between_characters_with_a_mark() {
    assert_eq!(crate::manager::bounded_text("éé", 4), "éé");
    assert_eq!(crate::manager::bounded_text("ééé", 5), "é…");
    let long = "é".repeat(4096);
    let problem = crate::manager::problem(ProblemCode::ProcessExited, &long);
    let message = problem.message.unwrap();
    assert!(message.len() <= wlr_control::protocol::MAX_PROBLEM_MESSAGE_BYTES);
    assert!(message.ends_with("é…"));
}

fn settled_quiesce_fixture() -> (Fixture, UnixStream, UnixStream) {
    let mut fixture = Fixture::new();
    let active = fixture.assignment("A");
    let absent = fixture.assignment("B");
    fixture.install(vec![active.clone()]);
    let ticket = fixture.server.state.begin(active, Instant::now()).unwrap();
    let active_ticket = fixture
        .server
        .state
        .observed_connection(
            "A",
            ticket.request,
            1,
            Some(Instant::now() + crate::manager::worker_prepare_limit(None)),
        )
        .unwrap();
    fixture.server.state.cancel("A");
    fixture.server.state.outputs.get_mut("A").unwrap().running = true;
    let ticket = fixture
        .server
        .state
        .begin(absent.clone(), Instant::now())
        .unwrap();
    let absent_ticket = fixture
        .server
        .state
        .observed_connection("B", ticket.request, 0, None)
        .unwrap();
    fixture.server.desired.insert("B".into(), absent);
    fixture.server.enabled.extend(["A".into(), "B".into()]);
    fixture
        .server
        .state
        .failed(
            "A",
            wlr_control::protocol::ProblemCode::InternalError,
            "historical diagnostic",
        )
        .unwrap();
    let (mut active, active_peer) = fixture.cpu_worker("A");
    active.ticket = active_ticket;
    let (mut absent, absent_peer) = fixture.cpu_worker("B");
    absent.ticket = absent_ticket;
    absent.sequence = 0;
    absent.stage = Stage::Waiting;
    fixture.server.active.insert("A".into(), active);
    fixture.server.candidates.insert("B".into(), absent);
    fixture.server.persist(None, true).unwrap();
    let mut saved: Value =
        serde_json::from_slice(&fixture.server.store.read().unwrap().unwrap()).unwrap();
    saved["previous_confirmed"] = json!({"version":11,"assignments":[]});
    saved["desired"]["assignments"]
        .as_array_mut()
        .unwrap()
        .reverse();
    fixture
        .server
        .store
        .replace(&serde_json::to_vec(&saved).unwrap())
        .unwrap();
    (fixture, active_peer, absent_peer)
}

/// An independent process is stopped at whatever stage it is, and the
/// certificate follows the proof of its end alone (decision
/// `manager/quiesce-refuses-by-fact`). What it reports meanwhile grants
/// nothing: the saved intent is the next start's.
#[test]
fn quiesce_stops_an_independent_candidate_at_any_stage_by_its_receipt() {
    let stages = [
        Stage::Waiting,
        Stage::Launched,
        Stage::Content,
        Stage::Preparing,
        Stage::Prepared,
        Stage::Submitted,
        Stage::RetiringOld,
        Stage::Confirming,
        Stage::AudioHandoff,
    ];
    for (stage, clean) in stages
        .into_iter()
        .map(|stage| (stage, true))
        .chain([(Stage::Waiting, false), (Stage::Preparing, false)])
    {
        let (mut fixture, mut active_peer, mut absent_peer) = settled_quiesce_fixture();
        let original = fixture.server.store.read().unwrap().unwrap();
        let saved: Value = serde_json::from_slice(&original).unwrap();
        fixture.server.candidates.get_mut("B").unwrap().stage = stage;
        let request = fixture.server.candidates["B"].ticket.request;
        let active_request = fixture.server.active["A"].ticket.request;
        let (controller, mut client) = UnixStream::pair().unwrap();
        let (accepted, wait_accepted) = mpsc::channel();
        let peer = thread::spawn(move || {
            accept_offer(&mut client);
            wait_accepted.recv_timeout(Duration::from_secs(10)).unwrap();
            // The output appears AFTER acceptance. None of these synthetic
            // frames can grant activation or replace the saved confirmation.
            for event in [
                json!({"event":"configuring","request":request,"sequence":1}),
                json!({"event":"prepared","request":request,"sequence":1,"width":1,"height":1,"rgba_bytes":4}),
                json!({"event":"first-present-submitted","request":request,"sequence":1,"confirmation":1}),
            ] {
                send(&mut absent_peer, &event).unwrap();
            }
            if clean {
                send(
                    &mut absent_peer,
                    &json!({"event":"retired","request":request,"clean":true,"ok":true}),
                )
                .unwrap();
            }
            send(
                &mut active_peer,
                &json!({"event":"retired","request":active_request,"clean":true,"ok":true}),
            )
            .unwrap();
            // Dropping the requester AFTER acceptance must not undo retirement.
            (active_peer, absent_peer)
        });
        dispatch_request(&mut fixture.server, &controller, Request::Quiesce {}).unwrap();
        accepted.send(()).unwrap();
        let (_active_peer, mut absent_peer) = peer.join().unwrap();
        assert!(fixture.server.quiesce.is_some());
        let result = fixture.server.shutdown();
        assert!(fixture.server.state.outputs["B"].pending.is_none());
        assert!(fixture.server.state.outputs["B"].confirmed.is_none());
        assert_eq!(fixture.server.candidates["B"].sequence, 0);
        assert_eq!(fixture.server.candidates["B"].stage, Stage::Retiring);
        assert!(fixture.server.candidates["B"].exit.unwrap().success());
        assert!(fixture.server.active["A"].exit.unwrap().success());
        assert_eq!(
            fixture.server.enabled,
            BTreeSet::from(["A".into(), "B".into()])
        );
        absent_peer.set_nonblocking(true).unwrap();
        let mut unexpected = [0; 4096];
        assert_eq!(
            absent_peer.read(&mut unexpected).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock,
            "no Activate/Confirm may be sent after accepted quiesce"
        );
        if clean {
            result.unwrap();
            let mut expected = saved;
            expected["revision"] =
                json!(fixture.server.quiesce.as_ref().unwrap().from_revision + 1);
            expected["runtime_active"] = json!(false);
            let actual: Value =
                serde_json::from_slice(&fixture.server.store.read().unwrap().unwrap()).unwrap();
            assert_eq!(
                actual, expected,
                "original intent/history/order must survive"
            );
            assert!(!fixture.server.has_unconfirmed_work());
        } else {
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("cleanup is unconfirmed")
            );
            assert_eq!(fixture.server.store.read().unwrap().unwrap(), original);
            assert!(fixture.server.candidates["B"].clean.is_none());
            assert!(
                fixture.server.needs_recovery_hold(),
                "exit without ACK cannot certify quiescence"
            );
        }
    }
}

/// The report of the process that shows is a fact about the output, whatever
/// ticket is next to it: it outlives a candidate that fails before its first
/// report, and does not take back what a candidate has prepared. A candidate
/// that has not had the output yet does not contradict it.
#[test]
fn a_showing_process_reports_its_monitor_next_to_a_candidate() {
    use crate::manager::Connection;

    let mut fixture = Fixture::new();
    let a = fixture.assignment("A");
    fixture.install(vec![a.clone()]);
    let (active, mut active_peer) = fixture.cpu_worker("A");
    let (mut candidate, candidate_peer) = fixture.cpu_worker("A");
    let server = &mut fixture.server;
    let request = active.ticket.request;
    server.enabled.insert("A".into());
    server.active.insert("A".into(), active);
    let output = server.state.outputs.get_mut("A").unwrap();
    output.connection = Connection::Present;
    output.running = true;

    let now = Instant::now();
    let ticket = server.state.begin(a.clone(), now).unwrap();
    let connection = |server: &Server| server.state.outputs["A"].connection;
    server
        .state
        .observed_connection("A", ticket.request, 0, None)
        .unwrap();
    assert_eq!(connection(server), Connection::Present, "not had it yet");
    let bound = server
        .state
        .observed_connection("A", ticket.request, 1, Some(now + Duration::from_secs(30)))
        .unwrap();
    server.state.shown_connection("A", false);
    assert!(
        server
            .state
            .ready(
                "A",
                RenderReceipt {
                    ticket: bound,
                    width: 1,
                    height: 1,
                    rgba_bytes: 4,
                },
                now,
            )
            .unwrap(),
        "the candidate's own loss is still to be reported"
    );
    server
        .state
        .observed_connection("A", ticket.request, 1, None)
        .unwrap();
    assert_eq!(connection(server), Connection::Absent);
    server.state.cancel("A");

    // The monitor blinks: the candidate reports the return first, the late
    // loss of the process it replaces is read after it, and that process
    // stops before it reports its own return.
    let ticket = server.state.begin(a.clone(), now).unwrap();
    let bound = server
        .state
        .observed_connection("A", ticket.request, 1, Some(now + Duration::from_secs(30)))
        .unwrap();
    let receipt = RenderReceipt {
        ticket: bound,
        width: 1,
        height: 1,
        rgba_bytes: 4,
    };
    assert!(server.state.ready("A", receipt, now).unwrap());
    server.state.shown_connection("A", false);
    server.state.activated("A", bound, now).unwrap();
    assert_eq!(connection(server), Connection::Present, "its frame shows");
    server.state.cancel("A");

    candidate.ticket = server.state.begin(a, now).unwrap();
    candidate.sequence = 0;
    candidate.stage = Stage::Launched;
    server.candidates.insert("A".into(), candidate);
    send(
        &mut active_peer,
        &json!({"event":"waiting-for-output","request":request,"preflight":"monitor unplugged"}),
    )
    .unwrap();
    server.poll().unwrap();
    assert_eq!(connection(server), Connection::Absent);
    drop(candidate_peer);
    let deadline = Instant::now() + Duration::from_secs(5);
    while server.state.outputs["A"].pending.is_some() {
        assert!(Instant::now() < deadline, "the candidate did not fail");
        let _ = server.poll();
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(connection(server), Connection::Absent);
}

/// A monitor unplugged under a running wallpaper leaves its process waiting
/// for the monitor (decision `manager/quiesce-waits-for-output`). It holds
/// nothing the stop has to finish: neither the kind of wallpaper, nor its
/// sound, nor an earlier picture on that monitor refuses the stop, whether
/// the manager has read the report already or it is still on the socket.
#[cfg(target_os = "linux")]
#[test]
fn quiesce_certifies_workers_whose_monitor_is_unplugged() {
    for (read, preflight) in [
        (true, "retained assignment; native source retired"),
        (false, "video entry access validated; decoder not started"),
        (true, "metadata and web config validated"),
    ] {
        let (mut fixture, mut active_peer, mut absent_peer) = settled_quiesce_fixture();
        let server = &mut fixture.server;
        let (active, absent) = (
            server.active["A"].ticket.request,
            server.candidates["B"].ticket.request,
        );

        // B showed this wallpaper before, with sound, and waits again.
        let b = server.desired["B"].clone();
        server.set_test_volume(&b, 40, false);
        let ticket = server
            .state
            .observed_connection("B", absent, 3, None)
            .unwrap();
        server.state.outputs.get_mut("B").unwrap().confirmed = Some(b.clone());
        let sound = server.wallpaper_audio_for(&b);
        let worker = server.candidates.get_mut("B").unwrap();
        worker.launched.sound = sound;
        worker.ticket = ticket;
        worker.sequence = 3;
        worker.preflight = preflight.into();
        worker.audio_hosted = true;
        let (mut output, _events, _commands) = crate::managed_audio::Output::cpu_channel();
        output.cpu_retirement(None);
        server.audio.insert(
            "B".into(),
            controller_audio::Slot::test_initial(output, &b.project, absent),
        );
        server.persist(None, true).unwrap();
        let before = recovery_state(&server.store.read().unwrap().unwrap()).unwrap();

        // As when B replaces a Shared member there: owed until it shows.

        // A's monitor goes away under its running wallpaper.
        send(
            &mut active_peer,
            &json!({"event":"waiting-for-output","request":active,"preflight":preflight}),
        )
        .unwrap();
        if read {
            server.poll().unwrap();
            assert_eq!(server.active["A"].stage, Stage::Waiting);
        }
        accept_independent_quiesce(server);

        for (peer, request) in [(&mut active_peer, active), (&mut absent_peer, absent)] {
            send(
                peer,
                &json!({"event":"retired","request":request,"clean":true,"ok":true}),
            )
            .unwrap();
        }
        server
            .terminate(None, &wlr_platform::StopToken::default())
            .unwrap();
        let saved = recovery_state(&server.store.read().unwrap().unwrap()).unwrap();
        assert_eq!(saved["runtime_active"], false);
        for key in ["desired", "enabled", "confirmed"] {
            assert_eq!(saved[key], before[key], "{key} survives the stop");
        }
        assert_eq!(saved["enabled"], json!(["A", "B"]));
    }
}

#[test]
fn package_post_rename_sync_uncertainty_retains_store_after_zero_or_clean_workers() {
    for with_worker in [false, true] {
        let mut fixture = Fixture::new();
        let a = fixture.assignment("A");
        fixture.install(vec![a]);
        if with_worker {
            let (worker, mut peer) = fixture.cpu_worker("A");
            send(
                &mut peer,
                &json!({"event":"retired","request":1,"clean":true,"ok":true}),
            )
            .unwrap();
            drop(peer);
            fixture.server.active.insert("A".into(), worker);
            fixture.server.persist(None, true).unwrap();
        }
        let saved: Value =
            serde_json::from_slice(&fixture.server.store.read().unwrap().unwrap()).unwrap();
        let revision = fixture.server.revision;
        let (stream, _peer) = UnixStream::pair().unwrap();
        fixture.server.quiesce = Some(Quiesce {
            id: 1,
            stream,
            saved: Some(saved),
            from_revision: revision,
        });
        fixture.server.store.fail_next_directory_sync();
        assert!(fixture.server.shutdown().is_err());
        assert!(
            !fixture.server.has_unconfirmed_work(),
            "native/child cleanup has actually finished in CPU fixture"
        );
        assert!(fixture.server.uncertain && fixture.server.needs_recovery_hold());
        assert!(
            Store::open(&fixture.server.directory).is_err(),
            "uncertain owner retains actual writer lock"
        );
        let visible = fixture.server.store.read().unwrap().unwrap();
        let value: Value = serde_json::from_slice(&visible).unwrap();
        assert_eq!(value["runtime_active"], false);
        assert_eq!(value["revision"], revision + 1);
        assert!(
            fixture.server.shutdown().is_err(),
            "must not replace/increment again while uncertain"
        );
        assert_eq!(fixture.server.store.read().unwrap().unwrap(), visible);
    }
}

#[test]
fn source_degraded_is_bounded_nonterminal_and_does_not_claim_cleanup() {
    let mut fixture = Fixture::new();
    let (mut worker, _peer) = fixture.cpu_worker("A");
    record_retirement(
        &mut worker,
        &json!({"request":1,"event":"source-degraded","sequence":1,"generation":1,"reason":"script budget exceeded"}),
    )
    .unwrap();
    assert_eq!(worker.stage, Stage::Active);
    assert_eq!(worker.degraded.as_deref(), Some("script budget exceeded"));
    assert_eq!(worker.clean, None);
    assert!(worker.exit.is_none());
    fixture.server.active.insert("A".into(), worker);
}

#[test]
fn status_distinguishes_old_retirement_from_post_retirement_confirmation() {
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("CPU-1");
    fixture.install(vec![assignment]);
    let (mut old, _old_peer) = fixture.cpu_worker("CPU-1");
    old.clean = Some(false);
    fixture.server.active.insert("CPU-1".into(), old);
    let (mut candidate, _candidate_peer) = fixture.cpu_worker("CPU-1");
    candidate.ticket.request = 2;
    candidate.stage = Stage::RetiringOld;
    fixture.server.candidates.insert("CPU-1".into(), candidate);
    let status = fixture.server.status().unwrap();
    assert_eq!(status["outputs"][0]["handoff_phase"], "retiring-old");
    assert_eq!(status["outputs"][0]["retiring_old"]["clean"], false);
    assert_eq!(status["outputs"][0]["retiring_old"]["exit_observed"], false);
    fixture.server.candidates.get_mut("CPU-1").unwrap().stage = Stage::Confirming;
    let status = fixture.server.status().unwrap();
    assert_eq!(
        status["outputs"][0]["handoff_phase"],
        "confirming-post-retirement-submit"
    );
    // Artificial stages are diagnostic controls only, never real retirement proof.
    assert!(status["outputs"][0]["retiring_old"].is_object());
}

/// The status shows the spacing the worker reports, not one derived from the
/// assignment: absent before the report, cleared while the output is gone.
#[test]
fn status_reports_the_worker_applied_interval() {
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("CPU-1");
    fixture.install(vec![assignment]);
    let (mut worker, _peer) = fixture.cpu_worker("CPU-1");
    let applied = |fixture: &Fixture| {
        let status = fixture
            .server
            .wire_status(&mut super::control::WireCache::default());
        let output = &status.outputs[0];
        (output.applied_interval_ms, output.applied_hz)
    };
    fixture.server.active.insert("CPU-1".into(), worker);
    assert_eq!(applied(&fixture), (None, None));
    worker = fixture.server.active.remove("CPU-1").unwrap();
    // Two periods of 144.001 Hz: divisor 2.
    let nanos = 13_888_792_u64;
    record_interval(
        &mut worker,
        &json!({"request":1,"event":"frame-interval","interval_ns":nanos}),
    )
    .unwrap();
    fixture.server.active.insert("CPU-1".into(), worker);
    let (ms, hz) = applied(&fixture);
    assert!((ms.unwrap() - 13.888_792).abs() < 1e-9, "{ms:?}");
    assert!((hz.unwrap() - 72.000_5).abs() < 1e-3, "{hz:?}");
    let wire = serde_json::to_value(fixture.server.wire_status(&mut Default::default())).unwrap();
    assert!(wire["outputs"][0]["applied_hz"].is_f64(), "{wire}");
    let mut worker = fixture.server.active.remove("CPU-1").unwrap();
    for bad in [json!(0), json!(-1), json!(60_000_000_001_u64), json!("x")] {
        assert!(
            record_interval(
                &mut worker,
                &json!({"event":"frame-interval","interval_ns":bad})
            )
            .is_err(),
            "{bad}"
        );
    }
    record_interval(&mut worker, &json!({"event":"prepared"})).unwrap();
    assert_eq!(worker.applied_interval, Some(Duration::from_nanos(nanos)));
    record_interval(&mut worker, &json!({"event":"waiting-for-output"})).unwrap();
    fixture.server.active.insert("CPU-1".into(), worker);
    assert_eq!(applied(&fixture), (None, None));
}

/// The status shows the frame rate the worker measured (decision
/// `protocol/status-frame-stats`), as sent by `WorkerControl::frame_stats`:
/// absent before the report, cleared while the output is gone; a malformed
/// report is a worker defect.
#[test]
fn status_reports_the_worker_measured_frame_rate() {
    use wlr_control::protocol::{FrameSource, FrameStats};
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("CPU-1");
    fixture.install(vec![assignment]);
    let (mut worker, _peer) = fixture.cpu_worker("CPU-1");
    let frames = |fixture: &Fixture| {
        fixture
            .server
            .wire_status(&mut super::control::WireCache::default())
            .outputs[0]
            .frames
            .clone()
    };
    fixture.server.active.insert("CPU-1".into(), worker);
    assert_eq!(frames(&fixture), None);
    worker = fixture.server.active.remove("CPU-1").unwrap();
    // The event exactly as the worker control emits it.
    let (control, events) = crate::manager::WorkerControl::for_test(worker.ticket);
    control
        .frame_stats(wlr_platform::FrameStats {
            fps_tenths: 599,
            discarded_tenths: Some(12),
            source: wlr_platform::FrameSource::Presentation,
        })
        .unwrap();
    let event = events.try_recv().unwrap();
    assert_eq!(event["event"], "frame-stats");
    record_frame_stats(&mut worker, &event).unwrap();
    fixture.server.active.insert("CPU-1".into(), worker);
    assert_eq!(
        frames(&fixture),
        Some(FrameStats {
            fps: 59.9,
            discarded_fps: Some(1.2),
            source: FrameSource::Presentation,
        })
    );
    let wire = serde_json::to_value(fixture.server.wire_status(&mut Default::default())).unwrap();
    assert_eq!(
        wire["outputs"][0]["frames"],
        json!({"fps":59.9,"discarded_fps":1.2,"source":"presentation"})
    );
    let mut worker = fixture.server.active.remove("CPU-1").unwrap();
    for bad in [
        json!({"event":"frame-stats","fps_tenths":-1,"discarded_tenths":null,"source":"commit"}),
        json!({"event":"frame-stats","fps_tenths":100_001,"discarded_tenths":null,"source":"commit"}),
        json!({"event":"frame-stats","fps_tenths":300,"discarded_tenths":0,"source":"commit"}),
        json!({"event":"frame-stats","fps_tenths":300,"discarded_tenths":null,"source":"presentation"}),
        json!({"event":"frame-stats","fps_tenths":300,"discarded_tenths":null,"source":"vrr"}),
    ] {
        assert!(record_frame_stats(&mut worker, &bad).is_err(), "{bad}");
    }
    record_frame_stats(
        &mut worker,
        &json!({"event":"frame-stats","fps_tenths":300,"discarded_tenths":null,"source":"commit"}),
    )
    .unwrap();
    record_frame_stats(&mut worker, &json!({"event":"prepared"})).unwrap();
    fixture.server.active.insert("CPU-1".into(), worker);
    assert_eq!(
        frames(&fixture),
        Some(FrameStats {
            fps: 30.0,
            discarded_fps: None,
            source: FrameSource::Commit,
        })
    );
    let mut worker = fixture.server.active.remove("CPU-1").unwrap();
    record_frame_stats(&mut worker, &json!({"event":"waiting-for-output"})).unwrap();
    fixture.server.active.insert("CPU-1".into(), worker);
    assert_eq!(frames(&fixture), None);
}

/// Diagnostics (the legacy status, not Status) show requested surface-local
/// input the display cannot deliver (X11 click-through, decision `platform/x11-pointer-click-through`).
#[test]
fn diagnostics_report_unavailable_pointer_input() {
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("CPU-1");
    fixture.install(vec![assignment]);
    let (mut worker, _peer) = fixture.cpu_worker("CPU-1");
    record_pointer(&mut worker, &json!({"event":"prepared"})).unwrap();
    fixture.server.active.insert("CPU-1".into(), worker);
    let pointer =
        |fixture: &Fixture| fixture.server.status().unwrap()["outputs"][0]["pointer"].clone();
    assert_eq!(pointer(&fixture), serde_json::Value::Null);
    let mut worker = fixture.server.active.remove("CPU-1").unwrap();
    record_pointer(
        &mut worker,
        &json!({"request":1,"event":"pointer-input","state":"unavailable","reason":"x11 click-through"}),
    )
    .unwrap();
    // A later unrelated event keeps the report for the worker's life.
    record_pointer(
        &mut worker,
        &json!({"event":"frame-interval","interval_ns":1}),
    )
    .unwrap();
    fixture.server.active.insert("CPU-1".into(), worker);
    assert_eq!(
        pointer(&fixture),
        json!({"state":"unavailable","reason":"x11 click-through"})
    );
}

#[test]
fn worker_arguments_carry_the_divisor_instead_of_fps() {
    let parse = |assignment: serde_json::Value| {
        Config::parse(
            &serde_json::to_vec(&json!({"version":11,"assignments":[assignment]})).unwrap(),
        )
        .unwrap()
        .assignments
        .remove(0)
    };
    let divided = arguments(
        &parse(json!({"output":"CPU","project":"/fixture",
        "fps_mode":"refresh-divisor","divisor":2})),
        &Default::default(),
        &Default::default(),
        true,
    )
    .unwrap();
    assert!(
        divided
            .windows(4)
            .any(|p| p == ["--fps-mode", "refresh-divisor", "--divisor", "2"]),
        "{divided:?}"
    );
    assert!(!divided.iter().any(|arg| arg == "--fps"), "{divided:?}");
    // A divisor of one forwards every refresh.
    let every_refresh = arguments(
        &parse(
            json!({"output":"CPU","project":"/fixture","fps_mode":"refresh-divisor","divisor":1}),
        ),
        &Default::default(),
        &Default::default(),
        true,
    )
    .unwrap();
    assert!(
        every_refresh
            .windows(4)
            .any(|p| p == ["--fps-mode", "refresh-divisor", "--divisor", "1"]),
        "{every_refresh:?}"
    );
    assert!(
        !every_refresh.iter().any(|arg| arg == "--fps"),
        "{every_refresh:?}"
    );
}

#[test]
fn worker_arguments_preserve_explicit_mode_and_180_upper_cap() {
    let assignment = Config::parse(br#"{"version":11,"assignments":[{"output":"CPU","project":"/fixture","fps":180,"presentation_mode":"fixed"}]}"#)
        .unwrap().assignments.remove(0);
    let args = arguments(&assignment, &Default::default(), &Default::default(), true).unwrap();
    assert!(args.windows(2).any(|p| p == ["--fps", "180"]));
    assert!(
        args.windows(2)
            .any(|p| p == ["--presentation-mode", "fixed"])
    );
}

#[test]
fn worker_arguments_forward_exact_web_renderer_policy() {
    for selection in [None, Some("software"), Some("hardware")] {
        let mut value = json!({"version":11,"assignments":[{"output":"CPU","project":"/fixture",
            "web":{}}]});
        if let Some(name) = selection {
            value["assignments"][0]["web"]["renderer_policy"] = json!(name);
        }
        let config = Config::parse(&serde_json::to_vec(&value).unwrap()).unwrap();
        let restored = Config::parse(&config.encode().unwrap()).unwrap();
        let paths = crate::manager_runtime::install::WorkerPaths {
            web_helper: Some("/fixture/bin/wlr-cef-helper".into()),
            web_runtime: Some("/fixture/cef".into()),
            ..Default::default()
        };
        let args = arguments(&restored.assignments[0], &Default::default(), &paths, true).unwrap();
        assert!(
            args.windows(4).any(|p| p
                == [
                    "--web-helper",
                    "/fixture/bin/wlr-cef-helper",
                    "--web-runtime",
                    "/fixture/cef"
                ]),
            "helper and runtime come from the installation: {args:?}"
        );
        let renderer: Vec<_> = args
            .windows(2)
            .filter(|pair| pair[0] == "--web-renderer")
            .collect();
        assert_eq!(renderer.len(), 1, "exactly one renderer argument");
        assert_eq!(
            renderer[0],
            ["--web-renderer", selection.unwrap_or("hardware")]
        );
    }
}

#[test]
fn script_recovery_requires_matching_request_sequence_and_fresh_generation() {
    let mut fixture = Fixture::new();
    let (mut worker, _peer) = fixture.cpu_worker("A");
    let initial = json!({"request":1,"sequence":1,"event":"script-lifecycle","phase":"ready","generation":1,"elapsed_ns":1});
    for (key, value) in [("request", 2), ("sequence", 0), ("generation", 0)] {
        let mut stale = initial.clone();
        stale[key] = json!(value);
        assert!(record_retirement(&mut worker, &stale).is_err());
        assert_eq!(worker.script_generation, 0);
    }
    record_retirement(&mut worker, &initial).unwrap();
    assert_eq!(worker.script_generation, 1);
    assert!(record_retirement(&mut worker, &initial).is_err());
    record_retirement(&mut worker, &json!({"request":1,"sequence":1,"event":"source-degraded","generation":4,"reason":"script worker Timeout"})).unwrap();
    let event = |phase, generation| json!({"request":1,"sequence":1,"event":"script-lifecycle","phase":phase,"generation":generation,"elapsed_ns":1000000000_u64});
    assert!(record_retirement(&mut worker, &event("ready", 5)).is_err());
    assert_eq!(worker.script_generation, 4);
    assert!(
        worker.degraded.is_some(),
        "initial readiness cannot clear a fault"
    );
    assert!(
        record_retirement(&mut worker, &event("recovered", 4)).is_err(),
        "old generation cannot recover itself"
    );
    assert!(record_retirement(&mut worker, &event("restart", 4)).is_err());
    let mut stale = event("restart", 5);
    stale["sequence"] = json!(0);
    assert!(record_retirement(&mut worker, &stale).is_err());
    stale["sequence"] = json!(1);
    stale["request"] = json!(2);
    assert!(record_retirement(&mut worker, &stale).is_err());
    record_retirement(&mut worker, &event("retired", 4)).unwrap();
    record_retirement(&mut worker, &event("restart", 5)).unwrap();
    assert!(worker.degraded.is_some(), "spawn is not recovery");
    assert!(record_retirement(&mut worker, &event("recovered", 4)).is_err());
    record_retirement(&mut worker, &event("recovered", 5)).unwrap();
    assert!(worker.degraded.is_none());
    assert_eq!(worker.stage, Stage::Active);
    assert_eq!(worker.clean, None);
    assert!(worker.error.is_none());
    assert!(record_retirement(&mut worker, &event("recovered", 5)).is_err());
    fixture.server.active.insert("A".into(), worker);
}

#[test]
fn worker_arguments_forward_only_the_cpu_video_color_opt_out() {
    for (selection, expected) in [
        (None, None),
        (Some("gpu"), None),
        (Some("cpu"), Some("cpu")),
    ] {
        let mut value = json!({"version":11,"assignments":[{"output":"CPU","project":"/fixture"}]});
        if let Some(name) = selection {
            value["assignments"][0]["video_color"] = json!(name);
        }
        let config = Config::parse(&serde_json::to_vec(&value).unwrap()).unwrap();
        let args = arguments(
            &config.assignments[0],
            &Default::default(),
            &Default::default(),
            true,
        )
        .unwrap();
        let color: Vec<_> = args
            .windows(2)
            .filter(|pair| pair[0] == "--video-color")
            .map(|pair| pair[1].as_str())
            .collect();
        assert_eq!(color, expected.into_iter().collect::<Vec<_>>());
    }
}

/// A bound visual of `css` logical size at scale 1 and `revision`.
fn visual_binding(css: [u32; 2], revision: u64) -> wlr_platform::VisualBinding {
    wlr_platform::VisualBinding {
        connection_generation: 1,
        surface_generation: 1,
        geometry_revision: revision,
        size: wlr_platform::SurfaceSize {
            physical: wlr_platform::PhysicalSize {
                width: css[0],
                height: css[1],
            },
            css_size: css,
            scale120: 120,
        },
    }
}

/// The real worker control emits the events; the manager side applies them
/// as `record_visual` and the `configuring` stage handler do (decision `manager/worker-visual-state-per-configure`).
struct ReconfigureWire {
    control: crate::manager::WorkerControl,
    events: std::sync::mpsc::Receiver<Value>,
    sequence: u64,
    visual: VisualRecord,
}

impl ReconfigureWire {
    fn new() -> Self {
        let (control, events) = crate::manager::WorkerControl::channel(
            crate::manager::Ticket {
                request: 7,
                connection: 0,
            },
            wlr_platform::StopToken::default(),
        )
        .unwrap();
        Self {
            control,
            events,
            sequence: 0,
            visual: VisualRecord::default(),
        }
    }

    /// Deliver every pending worker event; returns their kinds.
    fn pump(&mut self) -> Vec<String> {
        let mut kinds = Vec::new();
        while let Ok(event) = self.events.try_recv() {
            self.visual.observe(7, self.sequence, &event).unwrap();
            if event["event"] == "configuring" {
                self.sequence = event["sequence"].as_u64().unwrap();
            }
            kinds.push(event["event"].as_str().unwrap().to_owned());
        }
        kinds
    }
}

#[test]
fn a_same_geometry_reconfigure_restates_the_binding_and_keeps_the_output_size() {
    let mut wire = ReconfigureWire::new();
    let first = visual_binding([1280, 800], 1);
    // configure(seq 1), then the platform delivers the first binding.
    wire.control.geometry_changed(None).unwrap();
    wire.control.visual_state(first, false).unwrap();
    assert_eq!(wire.pump(), ["configuring", "visual-state"]);
    assert_eq!(wire.visual.logical, Some([1280, 800]));
    // sway: configure(seq 2) with the same geometry; the platform does not
    // deliver an unchanged binding again, the presenter restates it.
    wire.control.geometry_changed(Some((first, false))).unwrap();
    assert_eq!(wire.pump(), ["configuring", "visual-state"]);
    assert_eq!(wire.sequence, 2);
    assert_eq!(wire.visual.bound, Some((first, false)));
    assert_eq!(wire.visual.logical, Some([1280, 800]));
}

#[test]
fn a_bare_reconfigure_keeps_the_known_size_until_a_new_binding() {
    let mut wire = ReconfigureWire::new();
    let first = visual_binding([1280, 800], 1);
    wire.control.geometry_changed(None).unwrap();
    wire.control.visual_state(first, true).unwrap();
    wire.pump();
    // configure(seq 2) without a restatement (changed geometry: the new
    // binding is still on its way): the exact binding is no longer current,
    // the output size stays known.
    wire.control.geometry_changed(None).unwrap();
    assert_eq!(wire.pump(), ["configuring"]);
    assert_eq!(wire.visual.bound, None);
    assert_eq!(wire.visual.logical, Some([1280, 800]));
    // The changed binding replaces the size.
    let resized = visual_binding([1920, 1080], 2);
    wire.control.visual_state(resized, true).unwrap();
    assert_eq!(wire.pump(), ["visual-state"]);
    assert_eq!(wire.visual.bound, Some((resized, true)));
    assert_eq!(wire.visual.logical, Some([1920, 1080]));
    // Only a lost surface forgets the size.
    wire.control.waiting("output gone").unwrap();
    wire.pump();
    assert_eq!(wire.visual.logical, None);
}

/// Decision `audio/analysis-enabled-by-default`: the status shows the analysis state the worker reports, and
/// `off` from the assignment without any report; a malformed report is
/// ignored, not fatal.
#[test]
fn status_reports_the_sound_analysis_state() {
    use wlr_control::protocol::{AnalysisState, AudioStatus};
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("CPU-1");
    fixture.install(vec![assignment]);
    let (mut worker, _peer) = fixture.cpu_worker("CPU-1");
    let analysis = |fixture: &Fixture| {
        let status = fixture
            .server
            .wire_status(&mut super::control::WireCache::default());
        status.outputs[0].audio.clone()
    };
    fixture.server.active.insert("CPU-1".into(), worker);
    assert_eq!(analysis(&fixture), None, "unknown until reported");
    worker = fixture.server.active.remove("CPU-1").unwrap();
    for (event, expected) in [
        (
            json!({"event":"audio-analysis","state":"not-needed"}),
            AnalysisState::NotNeeded,
        ),
        (
            // What a display process sends when its capture finds no default sink.
            crate::manager::analysis_event(&crate::audio::AnalysisReport::unavailable(
                &wlr_audio::MonitorFailure {
                    kind: wlr_audio::MonitorFailureKind::NoDefaultSink,
                    reason: "audio backend: default output sink unavailable".into(),
                },
            )),
            AnalysisState::Unavailable {
                code: wlr_control::protocol::AnalysisUnavailableCode::NoDefaultSink,
                reason: "audio backend: default output sink unavailable".into(),
            },
        ),
        (
            json!({"event":"audio-analysis","state":"active"}),
            AnalysisState::Active,
        ),
    ] {
        record_analysis(&mut worker, &event);
        assert_eq!(worker.analysis, Some(expected));
    }
    for bad in [
        json!({"event":"audio-analysis","state":"loud"}),
        json!({"event":"audio-analysis","state":"unavailable"}),
        json!({"event":"audio-analysis","state":"unavailable","reason":"no server"}),
        json!({"event":"prepared","state":"off"}),
    ] {
        record_analysis(&mut worker, &bad);
        assert_eq!(worker.analysis, Some(AnalysisState::Active), "{bad}");
    }
    fixture.server.active.insert("CPU-1".into(), worker);
    assert_eq!(
        analysis(&fixture),
        Some(AudioStatus::analysis(AnalysisState::Active))
    );
    let wire = serde_json::to_value(fixture.server.wire_status(&mut Default::default())).unwrap();
    assert_eq!(
        wire["outputs"][0]["audio"],
        json!({"analysis_state":{"type":"active"}})
    );
    // Off in the wallpaper's sound wins over a stale report.
    fixture.server.persist(None, false).unwrap();
    let key = fixture.server.wallpaper_key_of("CPU-1").unwrap().to_owned();
    fixture.server.wallpapers.set(
        key,
        crate::config::WallpaperAudio {
            analysis: false,
            ..Default::default()
        },
    );
    assert_eq!(
        analysis(&fixture),
        Some(AudioStatus::analysis(AnalysisState::Off))
    );
}

/// Decision `audio/analysis-enabled-by-default`: the worker gets `--audio-source` only for analysis on and
/// an audio-reactive wallpaper; an analysis error keeps the source (the
/// display process decides then).
#[test]
fn worker_gets_the_analysis_source_only_for_an_audio_reactive_wallpaper() {
    use wlr_content::{AudioReactivity, AudioReader};
    let parse = |audio: serde_json::Value| crate::config::WallpaperAudio::parse(&audio).unwrap();
    let assignment = Config::parse(
        &serde_json::to_vec(&json!({"version":11,"assignments":[
            {"output":"CPU","project":"/fixture"}]}))
        .unwrap(),
    )
    .unwrap()
    .assignments
    .remove(0);
    let reactive = || Ok(AudioReactivity::Reactive(AudioReader::Script));
    let quiet = || {
        Ok(AudioReactivity::NotReactive(
            "the scene reads no sound spectrum",
        ))
    };
    let unknown = || Err(anyhow::anyhow!("scene.json unreadable"));
    let default = parse(json!({}));
    let named = parse(json!({"source":"alsa_output.usb.monitor"}));
    let off = parse(json!({"analysis":false,"source":"alsa_output.usb.monitor"}));
    assert_eq!(
        analysis_source(&default, &reactive()),
        Some("default-monitor")
    );
    assert_eq!(
        analysis_source(&named, &reactive()),
        Some("alsa_output.usb.monitor")
    );
    assert_eq!(analysis_source(&default, &quiet()), None);
    assert_eq!(
        analysis_source(&default, &unknown()),
        Some("default-monitor")
    );
    for reactivity in [reactive(), quiet(), unknown()] {
        assert_eq!(analysis_source(&off, &reactivity), None);
    }
    // Off needs no analysis of the project at all (it does not exist here).
    assert!(!audio_reactivity(&assignment, &off).unwrap().is_reactive());
    assert!(audio_reactivity(&assignment, &default).is_err());
    // `arguments` never carries the source itself.
    assert!(
        !arguments(&assignment, &named, &Default::default(), true)
            .unwrap()
            .iter()
            .any(|arg| arg == "--audio-source")
    );
}

/// The static analysis runs on the real project of the assignment.
#[test]
fn audio_reactivity_of_an_assignment_reads_its_project() {
    let root = std::env::temp_dir().join(format!(
        "wlr-manager-reactivity-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    struct Remove(PathBuf);
    impl Drop for Remove {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _remove = Remove(root.clone());
    fs::create_dir_all(root.join("particles")).unwrap();
    fs::write(
        root.join("project.json"),
        br#"{"type":"scene","file":"scene.json"}"#,
    )
    .unwrap();
    fs::write(
        root.join("scene.json"),
        br#"{"general":{"orthogonalprojection":{"width":64,"height":64}},
            "objects":[{"particle":"particles/bars.json"}]}"#,
    )
    .unwrap();
    fs::write(
        root.join("particles/bars.json"),
        br#"{"emitter":[{"audioprocessingmode":1}]}"#,
    )
    .unwrap();
    let assignment = Config::parse(
        &serde_json::to_vec(&json!({"version":11,"assignments":[
            {"output":"CPU","project":root}]}))
        .unwrap(),
    )
    .unwrap()
    .assignments
    .remove(0);
    let sound = crate::config::WallpaperAudio::default();
    let reactivity = audio_reactivity(&assignment, &sound).unwrap();
    assert!(reactivity.is_reactive(), "{reactivity:?}");
    assert_eq!(
        analysis_source(&sound, &Ok(reactivity)),
        Some("default-monitor")
    );
    fs::write(
        root.join("particles/bars.json"),
        br#"{"emitter":[{"audioprocessingmode":0}]}"#,
    )
    .unwrap();
    assert!(!audio_reactivity(&assignment, &sound).unwrap().is_reactive());
}

/// An accepted change of CPU-1 from its running `old` wallpaper (or from no
/// assignment) to `next`. Returns the saved revision that owes a terminal event.
fn failing_change(fixture: &mut Fixture, next: &Assignment) -> u64 {
    stage_failing_change(fixture, next);
    let server = &mut fixture.server;
    server.owe_transactions(&["CPU-1".to_owned()].into());
    server.revision
}

/// Saves and arms the change as the service does (decision
/// `manager/rollback-before-first-frame`). The candidate's preparation deadline
/// has elapsed. The caller can register a terminal event for the saved revision.
fn stage_failing_change(fixture: &mut Fixture, next: &Assignment) {
    let server = &mut fixture.server;
    let previous = server.desired_edit();
    let previous_enabled = server.enabled.clone();
    server.desired.insert("CPU-1".into(), next.clone());
    server.enabled.insert("CPU-1".into());
    server.persist(None, true).unwrap();
    server.arm_rejections(&previous, &previous_enabled, &["CPU-1".to_owned()].into());
    let ticket = server.state.begin(next.clone(), Instant::now()).unwrap();
    let (mut candidate, peer) = fixture.cpu_worker("CPU-1");
    std::mem::forget(peer); // An open control channel, like a live worker.
    candidate.ticket = ticket;
    candidate.stage = Stage::Preparing;
    candidate.deadline = Some(Instant::now() - Duration::from_secs(1));
    fixture.server.candidates.insert("CPU-1".into(), candidate);
}

/// CPU-1 shows `old` (confirmed, enabled, active worker).
fn running_old(fixture: &mut Fixture) -> Assignment {
    let old = fixture.assignment("CPU-1");
    fixture.install(vec![old.clone()]);
    fixture.server.enabled.insert("CPU-1".into());
    let (old_worker, peer) = fixture.cpu_worker("CPU-1");
    std::mem::forget(peer);
    fixture.server.active.insert("CPU-1".into(), old_worker);
    old
}

/// Decision `manager/rollback-before-first-frame`: a new wallpaper of an independent output that fails before
/// its first frame leaves the previous one running (its candidate never
/// retired it), and the saved intent goes back to it under a new revision;
/// status shows the rejection, subscribers get `transaction` `failed`.
#[test]
fn a_wallpaper_failing_before_its_first_frame_rolls_the_output_back() {
    use wlr_control::protocol::{
        Event, RejectedCode, Stage as WireStage, Target, TransactionPhase,
    };
    let mut fixture = Fixture::new();
    let old = running_old(&mut fixture);
    let next = fixture.assignment("CPU-1-next");
    let next = Assignment {
        output: "CPU-1".into(),
        ..next
    };
    let revision = failing_change(&mut fixture, &next);
    assert!(fixture.server.rejections.armed("CPU-1"));
    fixture
        .server
        .poll()
        .expect("a failed candidate is not a manager error");
    // The failed candidate retires with its clean receipt (the CPU fake
    // sends none; a real worker does); the old wallpaper is never touched.
    if let Some(candidate) = fixture.server.candidates.get_mut("CPU-1") {
        candidate.clean = Some(true);
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while !fixture.server.candidates.is_empty() {
        assert!(Instant::now() < deadline, "failed candidate did not retire");
        assert_eq!(fixture.server.candidates["CPU-1"].stage, Stage::Failed);
        std::thread::sleep(Duration::from_millis(5));
        fixture.server.poll().unwrap();
    }

    let server = &mut fixture.server;
    let shown = server.active.get_mut("CPU-1").expect("old wallpaper kept");
    assert!(
        shown.owned.try_wait().unwrap().is_none(),
        "old process alive"
    );
    assert_eq!(server.desired["CPU-1"], old, "intent rolled back");
    assert!(server.revision > revision);
    let saved: Value = serde_json::from_slice(&server.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(saved["revision"], server.revision);
    assert_eq!(
        saved["desired"]["assignments"][0]["project"],
        json!(old.project)
    );
    let status = server.wire_status(&mut super::control::WireCache::default());
    let output = &status.outputs[0];
    assert_eq!(output.stage, WireStage::Active);
    assert!(output.recovery.is_none());
    let rejected = output.last_rejected.as_ref().expect("last_rejected");
    assert_eq!(rejected.target, Target::Output("CPU-1".into()));
    assert_eq!(rejected.code, RejectedCode::ActivationFailed);
    assert_eq!(rejected.project, next.project.display().to_string());
    // The rollback's own revision; the candidate's retirement saves after it.
    assert!(rejected.revision > revision && rejected.revision <= server.revision);
    assert!(
        rejected.message.contains("deadline"),
        "{}",
        rejected.message
    );
    let wire = serde_json::to_value(output).unwrap();
    assert_eq!(wire["last_rejected"]["code"], "activation-failed", "{wire}");
    assert_eq!(wire["last_rejected"]["target"], json!({"output":"CPU-1"}));
    // Decision `protocol/transaction-terminal-event`: the event carries the
    // same code as `last_rejected`.
    assert!(
        server.events.iter().any(|event| matches!(
            event,
            Event::Transaction {
                output,
                phase: TransactionPhase::Failed,
                revision,
                code: Some(RejectedCode::ActivationFailed),
                applied: None,
                ..
            } if output == "CPU-1" && *revision == rejected.revision
        )),
        "{:?}",
        server.events.iter().collect::<Vec<_>>()
    );
    // The next accepted change owes an event when its first frame clears the rejection.
    server.desired.insert("CPU-1".into(), next.clone());
    let chosen = topology_refusals::refusal_key(&next);
    server.attempts_of("CPU-1").unwrap().choose(chosen);
    // As an accepted choice of the person does.
    server.answer_rejection("CPU-1");
    server.persist(None, true).unwrap();
    server.owe_transactions(&["CPU-1".to_owned()].into());
    server.state.outputs.get_mut("CPU-1").unwrap().confirmed = Some(next);
    let shown = server.state.outputs["CPU-1"].confirmed.clone().unwrap();
    server.assignment_committed("CPU-1", &shown);
    let status = server.wire_status(&mut super::control::WireCache::default());
    assert!(status.outputs[0].last_rejected.is_none());
}

#[test]
fn first_paint_stderr_tail_survives_in_failed_transaction() {
    use std::io::Read;
    use wlr_control::protocol::{Event, RejectedCode, TransactionPhase};

    let mut fixture = Fixture::new();
    let old = running_old(&mut fixture);
    let next = Assignment {
        output: "CPU-1".into(),
        ..fixture.assignment("CPU-1-next")
    };
    let (mut worker, mut peer) = fixture.cpu_worker("CPU-1");
    let server = &mut fixture.server;
    let previous = server.desired_edit();
    let previous_enabled = server.enabled.clone();
    let outputs = ["CPU-1".to_owned()].into();
    server.desired.insert("CPU-1".into(), next.clone());
    server.persist(None, true).unwrap();
    server.arm_rejections(&previous, &previous_enabled, &outputs);
    server.owe_transactions(&outputs);
    worker.ticket = server.state.begin(next, Instant::now()).unwrap();
    worker.stage = Stage::Preparing;

    let marker = "[first-paint-tail-marker]";
    let tail_prefix = "Chromium warning: helper stderr é \\\"quoted\\\"\\n".repeat(8);
    let context = format!(
        "Chromium warning: invalid renderer payload \"{}\" at C:\\renderer\\cache\n",
        "💥💥é\"\\".repeat(64)
    )
    .repeat(16);
    let browser = wlr_web::WebError::Browser(format!(
        "CEF authored first paint timeout; stderr_tail=\"{tail_prefix}{marker}\"; {context}"
    ));
    let error = wlr_platform::PlatformError::Presenter {
        stage: "update",
        message: wlr_render::RenderError::Input(browser.to_string()).to_string(),
    };
    let (owned, mut wire_peer) = UnixStream::pair().unwrap();
    wire_peer
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let (control, wire) = crate::manager::WorkerControl::connect(
        owned,
        worker.ticket,
        wlr_platform::StopToken::default(),
    )
    .unwrap();
    control.finish(&Err(error.into())).unwrap();
    let mut frame = String::new();
    wire_peer.read_to_string(&mut frame).unwrap();
    wire.join()
        .unwrap()
        .expect("worker wire delivers retirement");
    let payload = frame
        .strip_suffix('\n')
        .expect("unterminated retirement frame");
    assert!(!payload.contains('\n'), "expected exactly one worker frame");
    assert!(frame.len() <= 4096, "retirement frame exceeds 4096 bytes");
    let receipt: Value = serde_json::from_str(payload).unwrap();
    assert_eq!(receipt["event"], "retired");
    let reason = receipt["error"].as_str().unwrap();
    assert!(reason.len() <= 1024, "retirement error exceeds 1024 bytes");
    assert!(reason.contains(marker), "{reason}");
    peer.write_all(frame.as_bytes()).unwrap();

    server.candidates.insert("CPU-1".into(), worker);
    server.poll().unwrap();
    assert_eq!(server.desired["CPU-1"], old);
    let events = transaction_events(server);
    let [
        Event::Transaction {
            output,
            phase: TransactionPhase::Failed,
            code: Some(RejectedCode::ActivationFailed),
            message: Some(message),
            ..
        },
    ] = events.as_slice()
    else {
        panic!("expected a failed transaction with a reason, got {events:?}");
    };
    assert_eq!(output, "CPU-1");
    assert_eq!(message.as_str(), reason);
}

/// Decision `manager/rollback-before-first-frame`: the very first assignment
/// of an output that fails before its first frame rolls back to no
/// assignment. Nothing was shown before it, so the output is left without
/// one, disabled, under a new revision: a restarted manager does not start
/// the failing wallpaper again.
#[test]
fn a_first_assignment_failing_before_its_first_frame_rolls_back_to_none() {
    use wlr_control::protocol::{Event, TransactionPhase};
    let mut fixture = Fixture::new();
    fixture.install(Vec::new());
    let next = fixture.assignment("CPU-1");
    let revision = failing_change(&mut fixture, &next);
    assert!(fixture.server.rejections.armed("CPU-1"));
    fixture
        .server
        .poll()
        .expect("a failed candidate is not a manager error");
    if let Some(candidate) = fixture.server.candidates.get_mut("CPU-1") {
        candidate.clean = Some(true);
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while !fixture.server.candidates.is_empty() {
        assert!(Instant::now() < deadline, "failed candidate did not retire");
        std::thread::sleep(Duration::from_millis(5));
        fixture.server.poll().unwrap();
    }

    let server = &fixture.server;
    assert!(server.active.is_empty(), "nothing to keep showing");
    assert!(!server.desired.contains_key("CPU-1"), "assignment removed");
    assert!(!server.enabled.contains("CPU-1"), "output disabled again");
    assert!(server.revision > revision);
    let saved: Value = serde_json::from_slice(&server.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(saved["revision"], server.revision);
    assert_eq!(saved["desired"]["assignments"], json!([]), "{saved}");
    assert!(
        server.events.iter().any(|event| matches!(
            event,
            Event::Transaction { output, phase: TransactionPhase::Failed, revision: rolled_back, .. }
                if output == "CPU-1" && *rolled_back > revision
        )),
        "{:?}",
        server.events.iter().collect::<Vec<_>>()
    );
}

/// Decision `manager/last-rejected-in-status`: a rejected assignment with a
/// preset carries the preset's path in `last_rejected.preset` (the GUI shows
/// which preset failed, not only the project).
#[test]
fn a_rejected_assignment_with_a_preset_names_the_preset() {
    let mut fixture = Fixture::new();
    running_old(&mut fixture);
    let preset = fixture.assignment("CPU-1-preset").project;
    let next = Assignment {
        output: "CPU-1".into(),
        preset: Some(preset.clone()),
        ..fixture.assignment("CPU-1-next")
    };
    failing_change(&mut fixture, &next);
    fixture
        .server
        .poll()
        .expect("a failed candidate is not a manager error");
    let status = fixture
        .server
        .wire_status(&mut super::control::WireCache::default());
    let rejected = status.outputs[0]
        .last_rejected
        .as_ref()
        .expect("last_rejected");
    assert_eq!(rejected.project, next.project.display().to_string());
    assert_eq!(rejected.preset.as_deref(), Some(preset.as_path()));
    if let Some(candidate) = fixture.server.candidates.get_mut("CPU-1") {
        candidate.clean = Some(true);
    }
}

/// Decision `protocol/transaction-terminal-event`: an accepted change that
/// armed no fallback (a start, a recover) and fails before its first frame
/// still ends in one `transaction` `failed` with its code; nothing is rolled
/// back, so there is no new revision and no `last_rejected`.
#[test]
fn an_owed_change_failing_without_a_fallback_ends_failed() {
    use wlr_control::protocol::{Event, RejectedCode, TransactionPhase};
    let mut fixture = Fixture::new();
    running_old(&mut fixture);
    let next = Assignment {
        output: "CPU-1".into(),
        ..fixture.assignment("CPU-1-next")
    };
    failing_change(&mut fixture, &next);
    let fixture_revision = fixture.server.revision;
    // Reset the fallbacks and debt, then restore just the debt as after an
    // accepted start or recover.
    fixture.server.rejections = Default::default();
    fixture
        .server
        .owe_transactions(&["CPU-1".to_owned()].into());
    assert_eq!(
        fixture.server.rejections.owed("CPU-1"),
        Some(fixture_revision)
    );
    fixture
        .server
        .poll()
        .expect("a failed candidate is not a manager error");
    if let Some(candidate) = fixture.server.candidates.get_mut("CPU-1") {
        candidate.clean = Some(true);
    }
    let server = &fixture.server;
    assert_eq!(server.desired["CPU-1"], next, "nothing rolled back");
    let status = server.wire_status(&mut super::control::WireCache::default());
    assert!(status.outputs[0].last_rejected.is_none());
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
                message: Some(_),
                applied: None,
            }] if output == "CPU-1" && *revision == fixture_revision
        ),
        "{events:?}"
    );
    assert_eq!(server.rejections.owed("CPU-1"), None, "settled once");
}

/// The `transaction` events queued for subscribers.
fn transaction_events(server: &Server) -> Vec<wlr_control::protocol::Event> {
    server
        .events
        .iter()
        .filter(|event| matches!(event, wlr_control::protocol::Event::Transaction { .. }))
        .cloned()
        .collect()
}

/// A rollback with unknown durability settles the transaction (decision
/// `protocol/transaction-terminal-event`) and retires the candidate while
/// retaining ownership until cleanup is proved.
#[test]
fn an_unsaved_rollback_still_ends_the_change_failed() {
    use wlr_control::protocol::{Event, RejectedCode, TransactionPhase};
    let mut fixture = Fixture::new();
    running_old(&mut fixture);
    let next = Assignment {
        output: "CPU-1".into(),
        ..fixture.assignment("CPU-1-next")
    };
    let accepted = failing_change(&mut fixture, &next);
    let server = &mut fixture.server;
    assert!(server.rejections.armed("CPU-1"));
    let pid = server.candidates["CPU-1"].owned.id();
    server.events = Default::default();
    server.store.fail_next_directory_sync();
    let error = server
        .poll()
        .expect_err("the unsaved rollback is the poll's error");
    assert_eq!(
        error.to_string(),
        "saving the rollback of a rejected assignment"
    );
    assert!(
        format!("{error:#}").contains("injected post-rename directory sync failure"),
        "{error:#}"
    );
    assert!(server.uncertain);
    let worker = server
        .candidates
        .get_mut("CPU-1")
        .into_iter()
        .chain(server.quarantine.iter_mut())
        .find(|worker| worker.owned.id() == pid)
        .expect("manager retains the failed candidate until cleanup is proved");
    assert_eq!(worker.stage, Stage::Failed);
    let deadline = Instant::now() + Duration::from_secs(2);
    while worker.exit.is_none() && worker.owned.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "candidate {pid} did not stop");
        thread::sleep(Duration::from_millis(5));
    }
    let events = transaction_events(server);
    assert!(
        matches!(
            events.as_slice(),
            [Event::Transaction {
                output,
                phase: TransactionPhase::Failed,
                revision,
                code: Some(RejectedCode::ActivationFailed),
                applied: None,
                ..
            }] if output == "CPU-1" && *revision == accepted
        ),
        "{events:?}"
    );
    assert_eq!(server.rejections.owed("CPU-1"), None);
}

/// A candidate whose rollback cannot be saved stays supervised: stopped,
/// failed and still held (in `candidates`, or quarantined once it exited),
/// so its process and scope are retired like any failed candidate's, and
/// the change ends in one `transaction` `failed`. Before, the poll's error
/// left the loop before the worker was put back, and it was lost.
#[test]
fn a_candidate_whose_rollback_is_not_saved_stays_supervised() {
    use wlr_control::protocol::{Event, TransactionPhase};
    let mut fixture = Fixture::new();
    running_old(&mut fixture);
    let next = Assignment {
        output: "CPU-1".into(),
        ..fixture.assignment("CPU-1-next")
    };
    failing_change(&mut fixture, &next);
    let server = &mut fixture.server;
    let request = server.candidates["CPU-1"].ticket.request;
    server.owe_transactions(&["CPU-1".to_owned()].into());
    server.events = Default::default();
    server.uncertain = true;
    server
        .poll()
        .expect_err("the unsaved rollback is the poll's error");
    let held = server
        .candidates
        .get("CPU-1")
        .into_iter()
        .chain(
            server
                .quarantine
                .iter()
                .filter(|worker| worker.output == "CPU-1"),
        )
        .find(|worker| worker.ticket.request == request)
        .expect("the failed candidate stays supervised");
    assert!(
        matches!(held.stage, Stage::Failed | Stage::CleanupUnconfirmed),
        "{:?}",
        held.stage
    );
    assert!(held.error.is_some());
    assert!(
        server.active.contains_key("CPU-1"),
        "the old wallpaper stays"
    );
    let events = transaction_events(server);
    assert!(
        matches!(
            events.as_slice(),
            [Event::Transaction { output, phase: TransactionPhase::Failed, .. }] if output == "CPU-1"
        ),
        "{events:?}"
    );
}

/// Decision `protocol/transaction-terminal-event`: a candidate that fails
/// after it began retiring the previous wallpaper has nothing to roll back
/// to; the output requires recovery and the change ends in one
/// `transaction` `failed` with the code.
#[test]
fn a_change_failing_after_the_old_wallpaper_retired_ends_failed() {
    use wlr_control::protocol::{Event, RejectedCode, TransactionPhase};
    let mut fixture = Fixture::new();
    running_old(&mut fixture);
    let next = Assignment {
        output: "CPU-1".into(),
        ..fixture.assignment("CPU-1-next")
    };
    let accepted = failing_change(&mut fixture, &next);
    let server = &mut fixture.server;
    server.candidates.get_mut("CPU-1").unwrap().stage = Stage::Confirming;
    server.events = Default::default();
    let _ = server.poll();
    assert!(
        server.output_requires_recovery("CPU-1"),
        "nothing to roll back to"
    );
    assert_eq!(server.desired["CPU-1"], next, "nothing rolled back");
    let events = transaction_events(server);
    assert!(
        matches!(
            events.as_slice(),
            [Event::Transaction {
                output,
                phase: TransactionPhase::Failed,
                revision,
                code: Some(RejectedCode::ActivationFailed),
                applied: None,
                ..
            }] if output == "CPU-1" && *revision == accepted
        ),
        "{events:?}"
    );
    assert_eq!(server.rejections.owed("CPU-1"), None);
}

#[test]
fn candidate_reconfigure_after_first_present_reports_recovery_required() {
    use wlr_control::protocol::{Event, ProblemCode, RejectedCode, TransactionPhase};

    const OUTPUT: &str = "eDP-1";
    const REASON: &str = "candidate source changed after destructive retirement started";
    let mut fixture = Fixture::new();
    let old = fixture.scene_assignment(OUTPUT);
    let next = Assignment {
        output: OUTPUT.into(),
        ..fixture.scene_assignment("candidate")
    };
    fixture.install(vec![old.clone()]);
    let (mut active, mut active_peer) = fixture.cpu_worker(OUTPUT);
    let (mut candidate, mut candidate_peer) = fixture.cpu_worker(OUTPUT);
    let server = &mut fixture.server;

    let now = Instant::now();
    let begin_ready = |state: &mut Manager, assignment| {
        let begun = state.begin(assignment, now).unwrap();
        let deadline = Some(now + crate::manager::worker_prepare_limit(None));
        let ticket = state
            .observed_connection(OUTPUT, begun.request, 1, deadline)
            .unwrap();
        let receipt = RenderReceipt {
            ticket,
            width: 1,
            height: 1,
            rgba_bytes: 4,
        };
        assert!(state.ready(OUTPUT, receipt, now).unwrap());
        ticket
    };
    active.ticket = begin_ready(&mut server.state, old);
    server.state.activated(OUTPUT, active.ticket, now).unwrap();
    server.state.retired_old(OUTPUT, active.ticket).unwrap();
    server.state.committed(OUTPUT, active.ticket).unwrap();
    server.active.insert(OUTPUT.into(), active);
    server.enabled.insert(OUTPUT.into());

    let previous = server.desired_edit();
    let previous_enabled = server.enabled.clone();
    let touched = [OUTPUT.to_owned()].into();
    server.desired.insert(OUTPUT.into(), next.clone());
    server.persist(None, true).unwrap();
    server.arm_rejections(&previous, &previous_enabled, &touched);
    server.owe_transactions(&touched);
    let accepted = server.revision;
    assert!(server.rejections.armed(OUTPUT));
    assert_eq!(server.rejections.owed(OUTPUT), Some(accepted));

    candidate.ticket = begin_ready(&mut server.state, next);
    candidate.stage = Stage::Prepared;
    candidate.sequence = candidate.ticket.connection;
    let request = candidate.ticket.request;
    let sequence = candidate.sequence;
    let pid = candidate.owned.id();
    server.candidates.insert(OUTPUT.into(), candidate);
    for event in [
        json!({"event":"first-present-submitted","request":request,"sequence":sequence,"confirmation":1}),
        json!({"event":"configuring","request":request,"sequence":sequence + 1}),
    ] {
        drop(take_journal());
        send(&mut candidate_peer, &event).unwrap();
        server.poll_workers().unwrap();
    }

    let lines = take_journal();
    assert_eq!(lines.len(), 1, "expected one candidate failure: {lines:?}");
    let line = &lines[0];
    for detail in [OUTPUT, REASON, "recovery-required", "RetiringOld"] {
        assert!(line.contains(detail), "missing {detail:?} in {line:?}");
    }
    assert!(line.contains(&format!("pid={pid}")), "{line}");
    assert!(line.contains(&format!("request={request}")), "{line}");
    assert_eq!(
        server.recovery_requirement(OUTPUT).unwrap().code,
        ProblemCode::ActivationFailed
    );
    let events = transaction_events(server);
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
            }] if output == OUTPUT && *revision == accepted && message.contains(REASON)
        ),
        "{events:?}"
    );
    assert_eq!(server.rejections.owed(OUTPUT), None);
    assert_eq!(server.candidates[OUTPUT].stage, Stage::Failed);
    expect_stop_command(&mut candidate_peer);
    assert_eq!(server.active[OUTPUT].stage, Stage::Retiring);
    expect_stop_command(&mut active_peer);
}

#[cfg(target_os = "linux")]
#[test]
fn destructive_candidate_failure_with_confirmed_cleanup_retries_once_and_becomes_active() {
    const OUTPUT: &str = "eDP-1";
    let mut fixture = Fixture::new();
    let old = fixture.scene_assignment(OUTPUT);
    let next = Assignment {
        output: OUTPUT.into(),
        ..fixture.scene_assignment("candidate")
    };
    fixture.install(vec![old.clone()]);
    let (mut active, mut active_peer) = fixture.cpu_worker(OUTPUT);
    let (mut candidate, mut candidate_peer) = fixture.cpu_worker(OUTPUT);
    fs::write(fixture.root.join("cgroup.events"), b"populated 1\n").unwrap();
    let server = &mut fixture.server;
    server.recovery.test_capability(&fixture.root);
    active.ticket = prepare_independent_ticket(server, old);
    active.sequence = active.ticket.connection;
    server
        .state
        .activated(OUTPUT, active.ticket, Instant::now())
        .unwrap();
    server.state.retired_old(OUTPUT, active.ticket).unwrap();
    server.state.committed(OUTPUT, active.ticket).unwrap();
    let old_request = active.ticket.request;
    server
        .recovery
        .test_hold_removable_generation(OUTPUT, active.ticket, &fixture.root);
    server.active.insert(OUTPUT.into(), active);
    server.enabled.insert(OUTPUT.into());
    server.desired.insert(OUTPUT.into(), next.clone());

    candidate.ticket = prepare_independent_ticket(server, next.clone());
    candidate.stage = Stage::Prepared;
    candidate.sequence = candidate.ticket.connection;
    let request = candidate.ticket.request;
    let sequence = candidate.sequence;
    server
        .recovery
        .test_hold_generation(OUTPUT, candidate.ticket, &fixture.root);
    server.candidates.insert(OUTPUT.into(), candidate);
    send(
        &mut candidate_peer,
        &json!({"event":"first-present-submitted","request":request,"sequence":sequence,"confirmation":1}),
    )
    .unwrap();
    server.poll_workers().unwrap();
    assert_eq!(server.candidates[OUTPUT].stage, Stage::RetiringOld);
    // A delegated Scene parks instead of stopping.
    confirm_park_command(&mut active_peer);
    server.poll_workers().unwrap();
    assert!(!server.recovery.has_generation(old_request));
    assert_eq!(server.candidates[OUTPUT].stage, Stage::Confirming);
    candidate_peer
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    assert_eq!(
        receive(&mut candidate_peer, 4096).unwrap()["command"],
        "confirm-active"
    );

    send(
        &mut candidate_peer,
        &json!({"event":"waiting-for-output","request":request,"preflight":"output disappeared"}),
    )
    .unwrap();
    drop(take_journal());
    server.poll_workers().unwrap();
    assert_eq!(server.candidates[OUTPUT].stage, Stage::Failed);
    expect_stop_command(&mut candidate_peer);
    finish_clean_cpu_retirement(
        server.candidates.get_mut(OUTPUT).unwrap(),
        &mut candidate_peer,
    );
    server.poll_workers().unwrap();
    let now = Instant::now();
    let due = now + Duration::from_secs(1);
    assert!(!server.test_restart_due(OUTPUT, due));
    server.test_extinguish(OUTPUT, request, now).unwrap();
    assert!(
        server.launch_owed_for(OUTPUT),
        "confirmed destructive failure should allow one automatic retry"
    );
    let status = server.wire_status(&mut Default::default());
    assert_eq!(
        status.outputs[0].stage,
        wlr_control::protocol::Stage::Failed
    );

    // The fixture cannot admit a real process into its stand-in scope.
    // Consume the retry and prepare a CPU worker for the same assignment.
    server.state.recovered(OUTPUT);
    let (mut retry, mut retry_peer) = fixture.cpu_worker(OUTPUT);
    let server = &mut fixture.server;
    retry.ticket = prepare_independent_ticket(server, next);
    retry.stage = Stage::Prepared;
    retry.sequence = retry.ticket.connection;
    let request = retry.ticket.request;
    let sequence = retry.sequence;
    server
        .recovery
        .test_hold_generation(OUTPUT, retry.ticket, &fixture.root);
    server.candidates.insert(OUTPUT.into(), retry);
    retry_peer
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    for command in ["confirm-active", "permit-audio"] {
        send(
            &mut retry_peer,
            &json!({"event":"first-present-submitted","request":request,"sequence":sequence,"confirmation":1}),
        )
        .unwrap();
        server.poll_workers().unwrap();
        assert_eq!(receive(&mut retry_peer, 4096).unwrap()["command"], command);
    }
    assert_eq!(server.active[OUTPUT].stage, Stage::Active);
    assert!(server.recovery_requirement(OUTPUT).is_none());
    let lines = take_journal();
    assert!(lines.iter().any(|line| line.contains(&format!(
        "manager output {OUTPUT}: automatic retry after destructive retirement succeeded (request={request})"
    ))), "{lines:?}");
}

/// The retry after a destructive failure needs proven extinction of the
/// failed candidate's processes, not a scope that holds its root: a Web
/// candidate whose browser scope is owned by the manager arms it, an
/// unscoped Web candidate does not (decision
/// `manager/retry-once-after-destructive-retirement`).
#[cfg(target_os = "linux")]
#[test]
fn destructive_web_candidate_failure_arms_the_retry_only_with_a_browser_scope() {
    const OUTPUT: &str = "eDP-1";
    for scoped in [true, false] {
        let mut fixture = Fixture::new();
        let old = fixture.scene_assignment(OUTPUT);
        let next = Assignment {
            output: OUTPUT.into(),
            ..fixture.web_assignment("candidate")
        };
        fixture.install(vec![old.clone()]);
        let (mut active, mut active_peer) = fixture.cpu_worker(OUTPUT);
        let (mut candidate, mut candidate_peer) = fixture.cpu_worker(OUTPUT);
        let server = &mut fixture.server;
        // Without delegation the Web candidate is registered without a scope.
        if scoped {
            server.recovery.test_capability(&fixture.root);
        }
        active.ticket = prepare_independent_ticket(server, old);
        active.sequence = active.ticket.connection;
        server
            .state
            .activated(OUTPUT, active.ticket, Instant::now())
            .unwrap();
        server.state.retired_old(OUTPUT, active.ticket).unwrap();
        server.state.committed(OUTPUT, active.ticket).unwrap();
        server
            .recovery
            .test_hold_removable_generation(OUTPUT, active.ticket, &fixture.root);
        server.active.insert(OUTPUT.into(), active);
        server.enabled.insert(OUTPUT.into());
        server.desired.insert(OUTPUT.into(), next.clone());

        candidate.ticket = prepare_independent_ticket(server, next.clone());
        candidate.stage = Stage::Prepared;
        candidate.sequence = candidate.ticket.connection;
        let request = candidate.ticket.request;
        let sequence = candidate.sequence;
        server
            .recovery
            .test_launch_generation(&next, candidate.ticket, &fixture.root)
            .unwrap();
        assert!(!server.recovery.fenced(candidate.ticket));
        assert_eq!(server.recovery.proves_extinction(candidate.ticket), scoped);
        server.candidates.insert(OUTPUT.into(), candidate);
        send(
            &mut candidate_peer,
            &json!({"event":"first-present-submitted","request":request,"sequence":sequence,"confirmation":1}),
        )
        .unwrap();
        server.poll_workers().unwrap();
        assert_eq!(server.candidates[OUTPUT].stage, Stage::RetiringOld);
        if scoped {
            // A delegated Scene parks instead of stopping.
            confirm_park_command(&mut active_peer);
        } else {
            expect_stop_command(&mut active_peer);
            finish_clean_cpu_retirement(server.active.get_mut(OUTPUT).unwrap(), &mut active_peer);
        }
        server.poll_workers().unwrap();
        assert_eq!(server.candidates[OUTPUT].stage, Stage::Confirming);
        candidate_peer
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        assert_eq!(
            receive(&mut candidate_peer, 4096).unwrap()["command"],
            "confirm-active"
        );
        send(
            &mut candidate_peer,
            &json!({"event":"waiting-for-output","request":request,"preflight":"output disappeared"}),
        )
        .unwrap();
        server.poll_workers().unwrap();
        assert_eq!(server.candidates[OUTPUT].stage, Stage::Failed);
        assert_eq!(server.retry_armed(OUTPUT), scoped, "scoped={scoped}");
    }
}

/// Decision `web/browser-scope-at-registration`: under a delegated service
/// whose epoch no longer covers it, an Independent Web generation still holds
/// its browser scope from registration and launches beneath it; after an
/// unclean exit the removed empty scope proves the browser's end, so the
/// output enters the restart backoff instead of waiting for `recover`.
#[cfg(target_os = "linux")]
#[test]
fn independent_web_without_epoch_coverage_restarts_after_an_unclean_exit() {
    use crate::manager::containment::WebContainment;
    let mut fixture = Fixture::new();
    let web = fixture.web_assignment("A");
    let unresolved = Assignment {
        project: fixture.root.join("missing-project"),
        ..fixture.assignment("B")
    };
    fixture.install(vec![web.clone()]);
    let bootstrap = |assignment: &Assignment| {
        let config = Config {
            assignments: vec![assignment.clone()],
        };
        json!({"config":serde_json::from_slice::<Value>(&config.encode().unwrap()).unwrap()})
    };
    let server = &mut fixture.server;
    server.enabled.insert("A".into());
    server.state.outputs.get_mut("A").unwrap().running = true;
    server.recovery.test_capability(&fixture.root);
    let mut epoch = service_recovery::synthetic_bootstrap(&server.store, &server.directory, 100);
    // An earlier launch the epoch could not contain ended its coverage.
    assert!(matches!(
        epoch
            .admit(&unresolved, &bootstrap(&unresolved), false)
            .unwrap(),
        service_recovery::Admission::Unsupported
    ));
    assert_eq!(epoch.status()["coverage"], "unsupported-backend");
    server.service_epoch = Some(epoch);

    let (worker, _peer) = fixture.failing_worker("A");
    let ticket = worker.ticket;
    let scope = fixture.root.join(format!("web-{}", ticket.request));
    let server = &mut fixture.server;
    server
        .recovery
        .test_launch_generation(&web, ticket, &fixture.root)
        .unwrap();
    assert!(!server.recovery.fenced(ticket));
    assert_eq!(
        server
            .launch_containment(&web, ticket, &bootstrap(&web))
            .unwrap(),
        Containment::Web(WebContainment::Beneath(format!("web-{}", ticket.request)))
    );
    server.active.insert("A".into(), worker);

    let worker = server.active.get_mut("A").unwrap();
    worker.owned.request_stop().unwrap();
    revision_wait_unobserved(worker);
    server.poll().unwrap();
    assert!(!server.recovery.has_generation(ticket.request));
    assert!(!scope.exists());
    assert!(!server.recovery.shutdown_unclean());
    assert!(server.restart_deadline(Instant::now()).is_some());
    assert!(server.restart_pending("A") && server.launch_stop("A").is_none());
    assert_eq!(
        retirement_receipt(server, "A")["scope"]["holds_root"],
        false
    );
}

#[cfg(target_os = "linux")]
#[test]
fn second_destructive_failure_after_automatic_retry_requires_recovery() {
    const OUTPUT: &str = "eDP-1";
    let mut fixture = Fixture::new();
    let assignment = fixture.scene_assignment(OUTPUT);
    fixture.install(vec![assignment.clone()]);
    fixture.server.enabled.insert(OUTPUT.into());
    fixture.server.recovery.test_capability(&fixture.root);
    fs::write(fixture.root.join("cgroup.events"), b"populated 1\n").unwrap();

    for retry in [false, true] {
        let (mut worker, mut peer) = fixture.cpu_worker(OUTPUT);
        let server = &mut fixture.server;
        worker.ticket = prepare_independent_ticket(server, assignment.clone());
        worker.stage = Stage::Prepared;
        worker.sequence = worker.ticket.connection;
        let request = worker.ticket.request;
        let sequence = worker.sequence;
        server
            .recovery
            .test_hold_generation(OUTPUT, worker.ticket, &fixture.root);
        server.candidates.insert(OUTPUT.into(), worker);
        send(
            &mut peer,
            &json!({"event":"first-present-submitted","request":request,"sequence":sequence,"confirmation":1}),
        )
        .unwrap();
        server.poll_workers().unwrap();
        assert_eq!(server.candidates[OUTPUT].stage, Stage::Confirming);
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        assert_eq!(
            receive(&mut peer, 4096).unwrap()["command"],
            "confirm-active"
        );

        drop(take_journal());
        send(
            &mut peer,
            &json!({"event":"waiting-for-output","request":request,"preflight":"output disappeared"}),
        )
        .unwrap();
        server.poll_workers().unwrap();
        expect_stop_command(&mut peer);
        finish_clean_cpu_retirement(server.candidates.get_mut(OUTPUT).unwrap(), &mut peer);
        server.poll_workers().unwrap();
        let now = Instant::now();
        server.test_extinguish(OUTPUT, request, now).unwrap();

        if retry {
            assert!(!server.test_restart_due(OUTPUT, now + Duration::from_secs(3600)));
            assert!(server.launch_stop(OUTPUT).is_some());
            assert!(server.output_requires_recovery(OUTPUT));
            let lines = take_journal();
            assert!(
                lines.iter().any(|line| line
                    .contains("recovery-required: previous wallpaper retirement already started")),
                "{lines:?}"
            );
        } else {
            assert!(
                server.launch_owed_for(OUTPUT),
                "confirmed destructive failure should allow one automatic retry"
            );
            server.state.recovered(OUTPUT);
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn destructive_candidate_failure_without_confirmed_cleanup_does_not_retry() {
    const OUTPUT: &str = "eDP-1";
    let mut fixture = Fixture::new();
    let assignment = fixture.scene_assignment(OUTPUT);
    fixture.install(vec![assignment.clone()]);
    let (mut worker, mut peer) = fixture.cpu_worker(OUTPUT);
    fs::write(fixture.root.join("cgroup.events"), b"populated 1\n").unwrap();
    let server = &mut fixture.server;
    server.recovery.test_capability(&fixture.root);
    server.enabled.insert(OUTPUT.into());
    worker.ticket = prepare_independent_ticket(server, assignment);
    worker.stage = Stage::Prepared;
    worker.sequence = worker.ticket.connection;
    let request = worker.ticket.request;
    let sequence = worker.sequence;
    server
        .recovery
        .test_hold_generation(OUTPUT, worker.ticket, &fixture.root);
    server.candidates.insert(OUTPUT.into(), worker);
    send(
        &mut peer,
        &json!({"event":"first-present-submitted","request":request,"sequence":sequence,"confirmation":1}),
    )
    .unwrap();
    server.poll_workers().unwrap();
    assert_eq!(server.candidates[OUTPUT].stage, Stage::Confirming);
    peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    assert_eq!(
        receive(&mut peer, 4096).unwrap()["command"],
        "confirm-active"
    );

    send(
        &mut peer,
        &json!({"event":"waiting-for-output","request":request,"preflight":"output disappeared"}),
    )
    .unwrap();
    server.poll_workers().unwrap();
    expect_stop_command(&mut peer);
    send(
        &mut peer,
        &json!({"event":"retired","request":request,"clean":false,"ok":false,"error":"cleanup refused"}),
    )
    .unwrap();
    let worker = server.candidates.get_mut(OUTPUT).unwrap();
    worker.owned.request_stop().unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while worker.owned.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "owned CPU child did not exit");
        thread::sleep(Duration::from_millis(5));
    }
    server.poll_workers().unwrap();
    let now = Instant::now();
    server.test_extinguish(OUTPUT, request, now).unwrap();
    assert!(!server.test_restart_due(OUTPUT, now + Duration::from_secs(3600)));
    assert!(server.launch_stop(OUTPUT).is_some());
    let required = server.recovery_requirement(OUTPUT);
    assert_eq!(
        required.unwrap().code,
        wlr_control::protocol::ProblemCode::RestartBlocked
    );
}

/// The first choice was not started yet when the second one failed, and it comes back
/// with its own, smaller number. The failure is that of the last choice, and the
/// status keeps telling it when the first one shows.
#[test]
fn a_choice_that_comes_back_keeps_the_failure_of_the_later_one() {
    let mut fixture = Fixture::new();
    let first = fixture.scene_assignment("A");
    let mut second = fixture.scene_assignment("second");
    second.output = "A".into();
    fixture.install(vec![first.clone()]);
    let key = super::topology_refusals::refusal_key;
    let server = &mut fixture.server;
    let ticket = prepare_independent_ticket(server, second.clone());
    server.recovery.test_hold_unfenced_generation("A", ticket);
    server.attempts_of("A").unwrap();
    server.desired.insert("A".into(), second.clone());
    server.attempts_of("A").unwrap().choose(key(&second));
    server.begin_tries(ticket.request, &["A".to_owned()]);
    server.desired.insert("A".into(), first.clone());
    server.attempts_of("A").unwrap().go_back(key(&first));
    assert!(!server.runs_an_earlier_try(ticket.request, "A"));
    let code = ProblemCode::ProcessExited;
    server
        .record_failure(ticket.request, "A", code, "the second one")
        .unwrap();
    server.wallpaper_shown("A");
    let told = server.state.outputs["A"].last_failure.as_ref();
    let told = told.and_then(|problem| problem.message.as_deref());
    assert_eq!(told, Some("the second one"));
}

/// A stop cannot fail because its process is gone already. A living one that does
/// not hear it is an error.
#[test]
fn a_stop_fails_only_for_a_living_process() {
    let mut fixture = Fixture::new();
    let (mut living, peer) = fixture.cpu_worker("A");
    drop(peer);
    let error = stop_worker(&mut living, Leave::test()).unwrap_err();
    assert!(format!("{error:#}").contains("Broken pipe"), "{error:#}");
    assert!(living.stop_error.is_some());

    let (mut dead, peer) = fixture.cpu_worker("B");
    drop(peer);
    dead.owned.force_stop_for_test();
    wait_for_cpu_worker_exit(&mut dead);
    stop_worker(&mut dead, Leave::test()).unwrap();
    assert!(dead.stage == Stage::Retiring && dead.stop_error.is_none());
    assert!(
        !dead.retirement_confirmed(),
        "that says nothing about its cleanup"
    );
}

/// The old process does not leave and is killed; its end is proven before the
/// handoff looks at it. Then the new process fails too, and neither confirmed its
/// cleanup. Nothing runs, so nothing may hold the monitor: the next choice,
/// `start` and `recover` start a process each.
#[cfg(target_os = "linux")]
#[test]
fn a_process_proven_dead_during_the_handoff_holds_no_later_launch() {
    const OUTPUT: &str = "eDP-1";
    let on = |mut assignment: Assignment| {
        assignment.output = OUTPUT.into();
        assignment
    };
    for command in ["another wallpaper", "start", "recover"] {
        let mut fixture = Fixture::new();
        let old = on(fixture.scene_assignment("old"));
        let next = on(fixture.scene_assignment("next"));
        let another = on(fixture.scene_assignment("another"));
        fixture.install(vec![old.clone()]);
        let (mut active, _active_peer) = fixture.hung_worker(OUTPUT);
        let (mut candidate, mut candidate_peer) = fixture.hung_worker(OUTPUT);
        let server = &mut fixture.server;
        server.engine = super::control_tests::recording_engine(&fixture.root);
        active.ticket = prepare_independent_ticket(server, old);
        active.sequence = active.ticket.connection;
        server
            .state
            .activated(OUTPUT, active.ticket, Instant::now())
            .unwrap();
        server.state.retired_old(OUTPUT, active.ticket).unwrap();
        server.state.committed(OUTPUT, active.ticket).unwrap();
        let old_request = active.ticket.request;
        server
            .recovery
            .test_hold_removable_generation(OUTPUT, active.ticket, &fixture.root);
        server.active.insert(OUTPUT.into(), active);
        server.enabled.insert(OUTPUT.into());
        server.desired.insert(OUTPUT.into(), next.clone());

        candidate.ticket = prepare_independent_ticket(server, next);
        candidate.stage = Stage::Prepared;
        candidate.sequence = candidate.ticket.connection;
        let request = candidate.ticket.request;
        let sequence = candidate.sequence;
        server
            .recovery
            .test_hold_removable_generation(OUTPUT, candidate.ticket, &fixture.root);
        server.candidates.insert(OUTPUT.into(), candidate);
        send(
            &mut candidate_peer,
            &json!({"event":"first-present-submitted","request":request,"sequence":sequence,"confirmation":0}),
        )
        .unwrap();
        server.poll_workers().unwrap();
        assert_eq!(server.candidates[OUTPUT].stage, Stage::RetiringOld);

        let killed = |worker: &mut Worker| {
            worker.owned.force_kill().unwrap();
            revision_wait_unobserved(worker);
        };
        killed(server.active.get_mut(OUTPUT).unwrap());
        // The pass over the scopes comes after the one over the processes.
        server.poll_owned_recovery().unwrap();
        assert!(!server.recovery.has_generation(old_request));
        assert_eq!(server.candidates[OUTPUT].stage, Stage::RetiringOld);
        server.poll_workers().unwrap();
        assert_eq!(server.candidates[OUTPUT].stage, Stage::Confirming);

        killed(server.candidates.get_mut(OUTPUT).unwrap());
        for _ in 0..3 {
            server.poll().unwrap();
        }
        assert!(!server.owners(OUTPUT).has_process(), "{command}");

        let selected = outputs(Some(OUTPUT));
        let request = match command {
            "start" => Request::Start { outputs: selected },
            "recover" => Request::Recover { outputs: selected },
            _ => changes::choose(std::slice::from_ref(&another)),
        };
        run_accepted(server, request).unwrap();
        for _ in 0..3 {
            server.poll().unwrap();
        }
        assert!(
            server.candidates.contains_key(OUTPUT),
            "{command} starts nothing: {:?}",
            server.rejections.wire(OUTPUT)
        );
    }
}

/// Decision `protocol/status-published-before-reply`: the snapshot the
/// out-of-queue `status` serves already holds a mutating command's revision
/// when the command answers. Checked on the hub itself after the command,
/// with no client race: before, the loop published only after the command
/// returned, so the hub still held the previous revision here.
#[test]
fn a_mutating_command_publishes_its_snapshot_before_it_answers() {
    let mut fixture = Fixture::new();
    running_old(&mut fixture);
    fixture
        .server
        .state
        .outputs
        .get_mut("CPU-1")
        .unwrap()
        .running = true;
    let revision = fixture.server.revision;
    let hub = std::sync::Arc::new(super::control::Hub::new(
        fixture
            .server
            .wire_status(&mut super::control::WireCache::default()),
    ));
    fixture.server.hub = Some(std::sync::Arc::clone(&hub));
    assert_eq!(hub.latest().1.revision, revision);
    let reply = run_accepted(
        &mut fixture.server,
        Request::Start {
            outputs: outputs(Some("CPU-1")),
        },
    )
    .unwrap();
    let server = &fixture.server;
    assert!(server.revision > revision, "start was accepted: {reply:?}");
    assert_eq!(
        hub.latest().1.revision,
        server.revision,
        "the hub holds the command's revision when it answers"
    );
}

/// Decision `protocol/transaction-terminal-event`: `start` of an output that
/// already shows its assignment launches nothing and still ends in one
/// `committed` with `applied: live` and the accepted revision.
#[test]
fn a_start_of_a_shown_output_ends_in_one_live_committed() {
    use wlr_control::protocol::{Applied, Event, TransactionPhase};
    let mut fixture = Fixture::new();
    running_old(&mut fixture);
    fixture
        .server
        .state
        .outputs
        .get_mut("CPU-1")
        .unwrap()
        .running = true;
    let revision = fixture.server.revision;
    let _reply = run_accepted(
        &mut fixture.server,
        Request::Start {
            outputs: outputs(Some("CPU-1")),
        },
    )
    .unwrap();
    let server = &fixture.server;
    assert!(server.revision > revision, "start was accepted");
    assert!(server.candidates.is_empty(), "nothing launched");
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
                phase: TransactionPhase::Committed,
                revision,
                code: None,
                applied: Some(Applied::Live),
                message: None,
            }] if output == "CPU-1" && *revision == server.revision
        ),
        "{events:?}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn late_removal_scope_failure_preserves_new_start_transaction() {
    use group_runtime::transitions::seam;
    use wlr_control::protocol::{Event, RejectedCode, Reply, TransactionPhase};

    let mut fixture = Fixture::new();
    let assignment = fixture.scene_assignment("A");
    fixture.install(vec![assignment.clone()]);
    let (stream, mut peer) = UnixStream::pair().unwrap();
    let (release, gate) = UnixStream::pair().unwrap();
    let mut worker = fixture.owned_child_worker(
        "A",
        "wait-for-release-on-stop",
        Stdio::from(OwnedFd::from(gate)),
        stream,
    );
    let server = &mut fixture.server;
    let ticket = prepare_independent_ticket(server, assignment);
    server.state.activated("A", ticket, Instant::now()).unwrap();
    server.state.retired_old("A", ticket).unwrap();
    server.state.committed("A", ticket).unwrap();
    worker.ticket = ticket;
    worker.sequence = ticket.connection;
    server.enabled.insert("A".into());
    server.active.insert("A".into(), worker);
    server
        .recovery
        .test_hold_removable_generation("A", ticket, &fixture.root);
    let scope = fixture.root.join(format!("worker-{}", ticket.request));
    let moved_scope = fixture.root.join("moved-worker-scope");

    seam::record_separate_starts();
    let accepted = |server: &mut Server, request| match run_accepted(server, request).unwrap() {
        ServerFrame::Result {
            reply: Reply::Accepted { revision, .. },
            ..
        } => revision,
        frame => panic!("expected accepted, got {frame:?}"),
    };
    let removal_revision = accepted(
        server,
        Request::Stop {
            outputs: outputs(Some("A")),
        },
    );
    expect_stop_command(&mut peer);
    let start_revision = accepted(
        server,
        Request::Start {
            outputs: outputs(Some("A")),
        },
    );
    assert!(start_revision > removal_revision);
    assert_eq!(server.rejections.owed("A"), Some(start_revision));
    assert!(transaction_events(server).is_empty());

    send(
        &mut peer,
        &json!({"event":"retired","request":ticket.request,"clean":true,"ok":true}),
    )
    .unwrap();
    fs::rename(&scope, &moved_scope).unwrap();
    drop(release);
    let worker = server.active.get_mut("A").unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while worker.owned.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "old worker did not exit");
        thread::sleep(Duration::from_millis(5));
    }

    let check_events = |server: &Server| {
        let events = transaction_events(server);
        assert!(
            matches!(
                events.as_slice(),
                [Event::Transaction {
                    output,
                    phase: TransactionPhase::Failed,
                    revision,
                    code: Some(RejectedCode::ActivationFailed),
                    message: Some(reason),
                    applied: None,
                }] if output == "A" && *revision == removal_revision
                    && reason.contains("cleaning up owned worker scope")
            ),
            "{events:?}"
        );
        assert_eq!(server.rejections.owed("A"), Some(start_revision));
    };
    for _ in 0..3 {
        assert!(server.poll().is_err());
        check_events(server);
    }
    assert!(
        server.active.is_empty(),
        "the worker itself retired cleanly"
    );
    assert!(seam::separate_starts().is_empty());
    fs::rename(&moved_scope, &scope).unwrap();
    server.poll().unwrap();
    check_events(server);
    assert!(!server.recovery.has_generation(ticket.request));
    assert_eq!(seam::separate_starts().len(), 1);
}

#[cfg(target_os = "linux")]
#[test]
fn start_while_old_single_retires_commits_after_reap() {
    use group_runtime::transitions::seam;
    use wlr_control::protocol::{Applied, Event, Reply, TransactionPhase};

    const OUTPUT: &str = "CPU-1";
    let mut fixture = Fixture::new();
    let assignment = fixture.scene_assignment(OUTPUT);
    fixture.install(vec![assignment.clone()]);
    let (stream, mut old_peer) = UnixStream::pair().unwrap();
    let (release_old, exit_gate) = UnixStream::pair().unwrap();
    let mut old = fixture.owned_child_worker(
        OUTPUT,
        "wait-for-release-on-stop",
        Stdio::from(OwnedFd::from(exit_gate)),
        stream,
    );
    let server = &mut fixture.server;
    let old_ticket = prepare_independent_ticket(server, assignment);
    server
        .state
        .activated(OUTPUT, old_ticket, Instant::now())
        .unwrap();
    server.state.retired_old(OUTPUT, old_ticket).unwrap();
    server.state.committed(OUTPUT, old_ticket).unwrap();
    old.ticket = old_ticket;
    old.sequence = old_ticket.connection;
    server.enabled.insert(OUTPUT.into());
    server.active.insert(OUTPUT.into(), old);

    seam::record_separate_starts();
    let stopped = run_accepted(
        server,
        Request::Stop {
            outputs: outputs(Some(OUTPUT)),
        },
    )
    .unwrap();
    let ServerFrame::Result {
        reply: Reply::Accepted {
            revision: stop_revision,
            ..
        },
        ..
    } = stopped
    else {
        panic!("expected stop to be accepted, got {stopped:?}");
    };
    expect_stop_command(&mut old_peer);
    let started = run_accepted(
        server,
        Request::Start {
            outputs: outputs(Some(OUTPUT)),
        },
    )
    .unwrap();
    let ServerFrame::Result {
        reply: Reply::Accepted { revision, .. },
        ..
    } = started
    else {
        panic!("expected start to be accepted, got {started:?}");
    };
    assert!(revision > stop_revision);
    server.poll().unwrap();
    assert_eq!(server.active[OUTPUT].ticket, old_ticket);
    assert_eq!(server.active[OUTPUT].stage, Stage::Retiring);
    assert!(server.active[OUTPUT].exit.is_none());
    assert!(server.candidates.is_empty());
    assert!(
        seam::separate_starts().is_empty(),
        "the old worker still owns the output"
    );
    assert!(transaction_events(server).is_empty());

    send(
        &mut old_peer,
        &json!({"event":"retired","request":old_ticket.request,"clean":true,"ok":true}),
    )
    .unwrap();
    drop(release_old);
    let reap_by = Instant::now() + Duration::from_secs(2);
    while server.active.contains_key(OUTPUT) {
        server.poll().unwrap();
        assert!(Instant::now() < reap_by, "the old worker was not reaped");
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        server.quarantine.is_empty(),
        "the old worker retired cleanly"
    );
    let starts = seam::separate_starts();
    let [(output, ticket)] = starts.as_slice() else {
        panic!("expected one replacement launch after reap, got {starts:?}");
    };
    assert_eq!(output, OUTPUT);
    assert_ne!(ticket.request, old_ticket.request);
    assert!(transaction_events(server).is_empty());

    let (mut replacement, mut peer) = fixture.cpu_worker(OUTPUT);
    let server = &mut fixture.server;
    replacement.ticket = *ticket;
    replacement.transaction_revision = server.rejections.owed(OUTPUT);
    replacement.sequence = 0;
    replacement.stage = Stage::Waiting;
    server.candidates.insert(OUTPUT.into(), replacement);
    let request = ticket.request;
    for event in [
        json!({"event":"configuring","request":request,"sequence":1}),
        json!({"event":"prepared","request":request,"sequence":1,"width":1,"height":1,"rgba_bytes":4}),
        json!({"event":"first-present-submitted","request":request,"sequence":1,"confirmation":0}),
        json!({"event":"first-present-submitted","request":request,"sequence":1,"confirmation":1}),
    ] {
        assert!(transaction_events(server).is_empty());
        send(&mut peer, &event).unwrap();
        server.poll().unwrap();
    }
    assert_eq!(server.active[OUTPUT].ticket.request, request);
    let expected = [Event::Transaction {
        output: OUTPUT.into(),
        revision,
        phase: TransactionPhase::Committed,
        code: None,
        message: None,
        applied: Some(Applied::FirstFrame),
    }];
    assert_eq!(transaction_events(server), expected);
    for _ in 0..2 {
        server.poll().unwrap();
        assert_eq!(transaction_events(server), expected);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn apply_while_old_single_retires_launches_after_reap() {
    use group_runtime::transitions::seam;
    use wlr_control::protocol::{Applied, Reply, TransactionPhase};

    const OUTPUT: &str = "CPU-1";
    let mut fixture = Fixture::new();
    let assignment = fixture.scene_assignment(OUTPUT);
    let mut next = fixture.scene_assignment("CPU-1-next");
    next.output = OUTPUT.into();
    fixture.install(vec![assignment.clone()]);
    let (stream, mut old_peer) = UnixStream::pair().unwrap();
    let (release_old, exit_gate) = UnixStream::pair().unwrap();
    let mut old = fixture.owned_child_worker(
        OUTPUT,
        "wait-for-release-on-stop",
        Stdio::from(OwnedFd::from(exit_gate)),
        stream,
    );
    let server = &mut fixture.server;
    let old_ticket = prepare_independent_ticket(server, assignment);
    server
        .state
        .activated(OUTPUT, old_ticket, Instant::now())
        .unwrap();
    server.state.retired_old(OUTPUT, old_ticket).unwrap();
    server.state.committed(OUTPUT, old_ticket).unwrap();
    old.ticket = old_ticket;
    old.sequence = old_ticket.connection;
    server.enabled.insert(OUTPUT.into());
    server.active.insert(OUTPUT.into(), old);

    seam::record_separate_starts();
    let stopped = run_accepted(
        server,
        Request::Stop {
            outputs: outputs(Some(OUTPUT)),
        },
    )
    .unwrap();
    let ServerFrame::Result {
        reply: Reply::Accepted {
            revision: stop_revision,
            ..
        },
        ..
    } = stopped
    else {
        panic!("expected stop to be accepted, got {stopped:?}");
    };
    expect_stop_command(&mut old_peer);
    assert_eq!(server.active[OUTPUT].stage, Stage::Retiring);
    assert!(server.candidates.is_empty());
    assert!(server.audio.is_empty());

    let applied = run_accepted(server, changes::choose(std::slice::from_ref(&next))).unwrap();
    let ServerFrame::Result {
        reply: Reply::Changed { revision, .. },
        ..
    } = applied
    else {
        panic!("expected apply to be accepted, got {applied:?}");
    };
    assert!(revision > stop_revision);
    assert_eq!(server.desired[OUTPUT], next);
    assert!(
        seam::separate_starts().is_empty(),
        "apply must defer while the old worker owns the output"
    );
    assert!(server.candidates.is_empty());
    assert_eq!(server.active[OUTPUT].ticket, old_ticket);
    assert_eq!(server.active[OUTPUT].stage, Stage::Retiring);
    assert!(server.active[OUTPUT].exit.is_none());
    assert!(transaction_events(server).is_empty());

    send(
        &mut old_peer,
        &json!({"event":"retired","request":old_ticket.request,"clean":true,"ok":true}),
    )
    .unwrap();
    server.poll().unwrap();
    assert_eq!(server.active[OUTPUT].clean, Some(true));
    assert!(server.active[OUTPUT].exit.is_none());
    assert!(
        seam::separate_starts().is_empty(),
        "a clean receipt still requires the old worker to be reaped"
    );
    assert!(transaction_events(server).is_empty());

    drop(release_old);
    let reap_by = Instant::now() + Duration::from_secs(2);
    while server.active.contains_key(OUTPUT) {
        server.poll().unwrap();
        assert!(Instant::now() < reap_by, "the old worker was not reaped");
        thread::sleep(Duration::from_millis(5));
    }
    assert!(server.quarantine.is_empty());
    assert!(!server.output_requires_recovery(OUTPUT));
    let starts = seam::separate_starts();
    let [(output, ticket)] = starts.as_slice() else {
        panic!("expected one replacement launch after reap, got {starts:?}");
    };
    assert_eq!(output, OUTPUT);
    assert_ne!(ticket.request, old_ticket.request);

    let (mut replacement, mut peer) = fixture.cpu_worker(OUTPUT);
    let server = &mut fixture.server;
    replacement.ticket = *ticket;
    replacement.transaction_revision = server.rejections.owed(OUTPUT);
    replacement.sequence = 0;
    replacement.stage = Stage::Waiting;
    server.candidates.insert(OUTPUT.into(), replacement);
    let request = ticket.request;
    for event in [
        json!({"event":"configuring","request":request,"sequence":1}),
        json!({"event":"prepared","request":request,"sequence":1,"width":1,"height":1,"rgba_bytes":4}),
        json!({"event":"first-present-submitted","request":request,"sequence":1,"confirmation":0}),
        json!({"event":"first-present-submitted","request":request,"sequence":1,"confirmation":1}),
    ] {
        assert!(transaction_events(server).is_empty());
        send(&mut peer, &event).unwrap();
        server.poll().unwrap();
    }
    assert_eq!(server.active[OUTPUT].ticket.request, request);
    assert!(!server.output_requires_recovery(OUTPUT));
    assert_eq!(
        transaction_events(server),
        [Event::Transaction {
            output: OUTPUT.into(),
            revision,
            phase: TransactionPhase::Committed,
            code: None,
            message: None,
            applied: Some(Applied::FirstFrame),
        }]
    );
    assert_eq!(seam::separate_starts(), starts);
}

/// Decision `manager/rollback-before-first-frame`: a failure of a change that a later change superseded rolls
/// nothing back: the later intent stands, no rejection is recorded.
#[test]
fn a_superseded_change_failing_rolls_nothing_back() {
    use wlr_control::protocol::Event;
    let mut fixture = Fixture::new();
    running_old(&mut fixture);
    let next = Assignment {
        output: "CPU-1".into(),
        ..fixture.assignment("CPU-1-next")
    };
    let later = Assignment {
        output: "CPU-1".into(),
        ..fixture.assignment("CPU-1-later")
    };
    // Keep the stale fallback to exercise the rollback guard with no event owed.
    stage_failing_change(&mut fixture, &next);
    // A later change of the output that this path does not arm.
    fixture.server.desired.insert("CPU-1".into(), later.clone());
    fixture.server.persist(None, true).unwrap();
    let revision = fixture.server.revision;
    fixture
        .server
        .poll()
        .expect("a failed candidate is not a manager error");
    let server = &fixture.server;
    assert_eq!(server.desired["CPU-1"], later, "the later intent stands");
    assert_eq!(server.revision, revision, "nothing saved");
    assert!(server.active.contains_key("CPU-1"));
    let status = server.wire_status(&mut super::control::WireCache::default());
    assert!(status.outputs[0].last_rejected.is_none());
    assert!(
        !server
            .events
            .iter()
            .any(|event| matches!(event, Event::Transaction { .. }))
    );
}

/// A wallpaper whose file cannot be read ends its process with a clean
/// receipt. The output keeps the previous one, and the rejection says why.
#[cfg(target_os = "linux")]
#[test]
fn an_unreadable_wallpaper_is_rejected_with_its_own_reason() {
    use wlr_control::protocol::RejectedCode;
    const REASON: &str = "the media file cannot be read: moov atom not found";

    let mut fixture = Fixture::new();
    let old = running_old(&mut fixture);
    let next = Assignment {
        output: "CPU-1".into(),
        ..fixture.assignment("CPU-1-next")
    };
    stage_failing_change(&mut fixture, &next);
    let staged = fixture.server.candidates.remove("CPU-1").unwrap();
    let ticket = staged.ticket;
    fixture.server.quarantine.push(staged); // Reaped with the fixture.
    let (mut candidate, mut peer) = fixture.failing_worker("CPU-1");
    candidate.ticket = ticket;
    candidate.stage = Stage::Preparing;
    let server = &mut fixture.server;
    server.owe_transactions(&["CPU-1".to_owned()].into());
    send(
        &mut peer,
        &json!({"event":"retired","request":ticket.request,"clean":true,"ok":false,"error":REASON}),
    )
    .unwrap();
    drop(peer);
    candidate.owned.request_stop().unwrap();
    revision_wait_unobserved(&mut candidate);
    server.candidates.insert("CPU-1".into(), candidate);
    let deadline = Instant::now() + Duration::from_secs(5);
    while server.candidates.contains_key("CPU-1") {
        assert!(Instant::now() < deadline, "the candidate did not retire");
        server.poll().unwrap();
        thread::sleep(Duration::from_millis(5));
    }

    assert_eq!(server.desired["CPU-1"], old, "rolled back");
    assert_eq!(server.active["CPU-1"].stage, Stage::Active);
    let status = server.wire_status(&mut super::control::WireCache::default());
    let output = &status.outputs[0];
    assert!(output.recovery.is_none(), "{:?}", output.recovery);
    let rejected = output.last_rejected.as_ref().expect("a rejection");
    assert_eq!(rejected.code, RejectedCode::ActivationFailed);
    assert!(rejected.message.contains(REASON), "{}", rejected.message);
}

/// Contract with the display process: `--fit MODE` and `--position X,Y`
/// (f64 in 0..1, a dot as the separator), each only when not the default.
#[test]
fn worker_arguments_carry_fit_and_position_only_when_chosen() {
    let placement = |fields: serde_json::Value| -> Vec<String> {
        let mut assignment = json!({"output":"CPU","project":"/fixture"});
        for (key, value) in fields.as_object().unwrap() {
            assignment[key] = value.clone();
        }
        let assignment = Config::parse(
            &serde_json::to_vec(&json!({"version":11,"assignments":[assignment]})).unwrap(),
        )
        .unwrap()
        .assignments
        .remove(0);
        let args = arguments(&assignment, &Default::default(), &Default::default(), true).unwrap();
        args.windows(2)
            .filter(|pair| pair[0] == "--fit" || pair[0] == "--position")
            .flat_map(|pair| pair.iter().cloned())
            .collect()
    };
    assert!(placement(json!({})).is_empty());
    assert!(placement(json!({"fit":"cover","position":[0.5,0.5]})).is_empty());
    assert_eq!(placement(json!({"fit":"contain"})), ["--fit", "contain"]);
    assert_eq!(placement(json!({"fit":"stretch"})), ["--fit", "stretch"]);
    assert_eq!(
        placement(json!({"position":[0.25,1]})),
        ["--position", "0.25,1"]
    );
    assert_eq!(
        placement(json!({"position":[0,0.3333]})),
        ["--position", "0,0.3333"]
    );
}

/// Contract with the display process: `--playback-rate R` (shortest decimal)
/// only when not normal speed; the worker reports the rate its own clock runs
/// at (`playback-rate`, hundredths) and the manager keeps it for the status.
#[test]
fn worker_arguments_carry_the_playback_rate_and_the_report_is_recorded() {
    let rate_args = |rate: Option<f64>| -> Vec<String> {
        let mut assignment = json!({"output":"CPU","project":"/fixture"});
        if let Some(rate) = rate {
            assignment["playback_rate"] = json!(rate);
        }
        let assignment = Config::parse(
            &serde_json::to_vec(&json!({"version":11,"assignments":[assignment]})).unwrap(),
        )
        .unwrap()
        .assignments
        .remove(0);
        let args = arguments(&assignment, &Default::default(), &Default::default(), true).unwrap();
        args.windows(2)
            .filter(|pair| pair[0] == "--playback-rate")
            .flat_map(|pair| pair.iter().cloned())
            .collect()
    };
    assert!(rate_args(None).is_empty());
    assert!(rate_args(Some(1.0)).is_empty());
    assert_eq!(rate_args(Some(1.5)), ["--playback-rate", "1.5"]);
    assert_eq!(rate_args(Some(0.25)), ["--playback-rate", "0.25"]);

    let mut fixture = Fixture::new();
    let (mut worker, _peer) = fixture.cpu_worker("CPU");
    record_rate(&mut worker, &json!({"event":"playback-rate","rate":150})).unwrap();
    assert_eq!(
        worker.applied_rate,
        wlr_control::protocol::PlaybackRate::from_hundredths(150)
    );
    record_rate(
        &mut worker,
        &json!({"event":"frame-interval","interval_ns":1}),
    )
    .unwrap();
    assert_eq!(worker.applied_rate.map(|rate| rate.hundredths()), Some(150));
    assert!(record_rate(&mut worker, &json!({"event":"playback-rate","rate":401})).is_err());
}

/// The root of a Shared group gets the group's placement: a V7 group whose
/// members chose `contain` (or a `cover` position) starts its one display
/// process with `--fit contain` (`--position X,Y`), along the path the group
/// worker takes: desired → plan → member tickets → root assignment → argv.
#[test]
fn group_root_argv_carries_the_members_fit_and_position() {
    let root = std::env::temp_dir().join(format!(
        "wlr-manager-group-fit-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    struct Remove(PathBuf);
    impl Drop for Remove {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _remove = Remove(root.clone());
    fs::create_dir_all(&root).unwrap();
    fs::write(
        root.join("project.json"),
        br#"{"type":"scene","file":"scene.json"}"#,
    )
    .unwrap();
    fs::write(root.join("scene.json"), b"{}").unwrap();
    let root_argv = |placement: Value| -> Vec<String> {
        let mut members = Vec::new();
        for (output, fps) in [("A", 60), ("B", 30)] {
            let mut member = json!({"output":output,"project":root,"fps":fps});
            for (key, value) in placement.as_object().unwrap() {
                member[key] = value.clone();
            }
            members.push(member);
        }
        let desired = json!({"version":11,"assignments":members,
            "groups":[{"id":"desk","members":["A","B"]}]});
        // Built the way the topology plan builds a group.
        let shared = Config::parse_shared_v2(&serde_json::to_vec(&desired).unwrap()).unwrap();
        let plan = shared.plan().unwrap();
        let recipe = &plan.groups[0];
        let ticket = Ticket {
            request: 90,
            connection: 1,
        };
        let entries = json!([{"output":"A","request":91,"connection":1},
            {"output":"B","request":92,"connection":1}]);
        let members = project_group_bootstrap(recipe, &entries, ticket, &Value::Null).unwrap();
        let assignment = group_root_assignment(recipe.id.as_str(), &members).unwrap();
        assert_eq!(assignment.output, "@shared:desk");
        arguments(&assignment, &Default::default(), &Default::default(), true)
            .unwrap()
            .windows(2)
            .filter(|pair| pair[0] == "--fit" || pair[0] == "--position")
            .flat_map(|pair| pair.iter().cloned())
            .collect()
    };
    assert!(root_argv(json!({})).is_empty());
    assert_eq!(root_argv(json!({"fit":"contain"})), ["--fit", "contain"]);
    assert_eq!(root_argv(json!({"fit":"stretch"})), ["--fit", "stretch"]);
    assert_eq!(
        root_argv(json!({"position":[0.25,0]})),
        ["--position", "0.25,0"]
    );
}

/// The X11 desktop profile a worker reports reaches Status
/// (`outputs[].desktop`) and diagnostics alike; it is absent before the
/// report (Wayland never reports one) and while the output is gone.
#[test]
fn status_reports_the_worker_desktop_stacking() {
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("CPU-1");
    fixture.install(vec![assignment]);
    let (mut worker, _peer) = fixture.cpu_worker("CPU-1");
    let wire_snapshot = |fixture: &Fixture| {
        serde_json::to_value(fixture.server.wire_status(&mut Default::default())).unwrap()
    };
    fixture.server.active.insert("CPU-1".into(), worker);
    assert!(
        wire_snapshot(&fixture)["outputs"][0]
            .get("desktop")
            .is_none()
    );
    assert!(fixture.server.status().unwrap()["outputs"][0]["desktop_stacking"].is_null());
    worker = fixture.server.active.remove("CPU-1").unwrap();
    let report = json!({"request":1,"event":"desktop-stacking","manager":"caja",
        "rule":"above-manager","held":true,"warnings":["desktop-icons-hidden"]});
    record_desktop_stacking(&mut worker, &report).unwrap();
    fixture.server.active.insert("CPU-1".into(), worker);
    let expected = json!({"manager":"caja","rule":"above-manager","held":true,
        "warnings":["desktop-icons-hidden"]});
    assert_eq!(wire_snapshot(&fixture)["outputs"][0]["desktop"], expected);
    assert_eq!(
        fixture.server.status().unwrap()["outputs"][0]["desktop_stacking"],
        expected
    );
    let mut worker = fixture.server.active.remove("CPU-1").unwrap();
    record_desktop_stacking(
        &mut worker,
        &json!({"request":1,"event":"waiting-for-output"}),
    )
    .unwrap();
    fixture.server.active.insert("CPU-1".into(), worker);
    assert!(
        wire_snapshot(&fixture)["outputs"][0]
            .get("desktop")
            .is_none()
    );
}

/// A profile is about a process on screen: a failed process (its last report
/// kept) and a stopped output (no process) show none.
#[test]
fn status_has_no_desktop_stacking_when_failed_or_stopped() {
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("CPU-1");
    fixture.install(vec![assignment]);
    let (mut worker, _peer) = fixture.cpu_worker("CPU-1");
    let report = json!({"request":1,"event":"desktop-stacking","manager":"caja",
        "rule":"above-manager","held":true,"warnings":["desktop-icons-hidden"]});
    record_desktop_stacking(&mut worker, &report).unwrap();
    worker.stage = Stage::Failed;
    fixture.server.active.insert("CPU-1".into(), worker);
    let status = fixture.server.wire_status(&mut Default::default());
    assert_eq!(
        status.outputs[0].stage,
        wlr_control::protocol::Stage::Failed
    );
    assert_eq!(status.outputs[0].desktop, None, "failed");
    let worker = fixture.server.active.remove("CPU-1").unwrap();
    let status = fixture.server.wire_status(&mut Default::default());
    assert_eq!(
        status.outputs[0].stage,
        wlr_control::protocol::Stage::Stopped
    );
    assert_eq!(status.outputs[0].desktop, None, "stopped");
    fixture.server.quarantine.push(worker);
}

/// The ExecStop budget is derived from the release unit's stop window
/// (decision `manager/quiesce-budget-unit-stop-window`): the constant must
/// follow the shipped unit, or the client would outlive ExecStop's timeout.
#[test]
fn quiesce_budget_follows_the_release_unit_stop_timeout() {
    let unit = fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../dist/systemd/wallarium.service"
    ))
    .unwrap();
    let seconds: Vec<u64> = unit
        .lines()
        .filter_map(|line| line.strip_prefix("TimeoutStopSec="))
        .map(|value| {
            value
                .trim()
                .parse()
                .expect("TimeoutStopSec in whole seconds")
        })
        .collect();
    assert_eq!(seconds, [RELEASE_UNIT_TIMEOUT_STOP.as_secs()]);
    assert!(QUIESCE_CLIENT_BUDGET < RELEASE_UNIT_TIMEOUT_STOP);
}

#[test]
fn quiesce_budget_includes_the_shared_audio_release_bound() {
    let attestations = 2 * (crate::service_supervisor::UNIT_QUERY_WAIT + UNIT_QUERY_REAP_WAIT);
    let exchange = control::QUIESCE_ACCEPT_WAIT + control::QUIESCE_REPLY_WAIT;
    let termination = SHUTDOWN_GRACE
        + ESCALATION_REAP
        + AudioOutput::DROP_JOIN_BOUND
        + crate::thread_stop::OBSERVER_CLOSE_BOUND;
    assert!(QUIESCE_MANAGER_BOUNDED >= attestations + QUIESCE_COMMIT_WAIT + exchange + termination);
    assert!(QUIESCE_CLIENT_BUDGET - QUIESCE_MANAGER_BOUNDED >= Duration::from_secs(1));
}

#[path = "status_codes.rs"]
mod status_codes;

/// A worker whose control socket hit EOF while it retires stays in `active`
/// until its process ends; each poll sees the same observation failure. The
/// journal gets one line for that transition, not one per poll (review
/// a550ecd5).
#[test]
fn retiring_worker_eof_is_journaled_once_across_polls() {
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("CPU-1");
    fixture.install(vec![assignment]);
    let (mut worker, peer) = fixture.hung_worker("CPU-1");
    worker.stage = Stage::Retiring;
    let pid = worker.owned.id();
    fixture.server.active.insert("CPU-1".into(), worker);
    drop(peer);

    drop(take_journal());
    for _ in 0..20 {
        let _ = fixture.server.poll_workers();
    }
    let lines = take_journal();
    let worker = &fixture.server.active["CPU-1"];
    assert!(worker.exit.is_none(), "the hung child must still run");
    assert_eq!(lines.len(), 1, "one failure, one journal line: {lines:?}");
    assert!(lines[0].contains("CPU-1"), "{lines:?}");
    assert!(lines[0].contains(&format!("pid={pid}")), "{lines:?}");
    assert!(
        lines[0].contains("active worker control closed without cleanup receipt"),
        "{lines:?}"
    );
}

/// Decision `manager/launch-containment-one-value`: every reachable pair of what the generation
/// scope holds and how the service epoch admitted the launch has one
/// containment, and the worker permits exactly the kinds the former four
/// bootstrap flags (root fence, admitted kind, contained Web, browser scope)
/// permitted.
#[test]
fn containment_keeps_every_reachable_bootstrap_combination() {
    use crate::manager::containment::{NativeKind, WebContainment};
    use owned_scope::Hold;
    use service_recovery::Admission;
    use wlr_content::ProjectKind::{Scene, Video, Web};
    // The worker check before the containment: each flag narrowed the kinds.
    fn former_permits(
        fenced: bool,
        admitted: Option<wlr_content::ProjectKind>,
        web: bool,
        kind: wlr_content::ProjectKind,
    ) -> bool {
        (!web || kind == Web)
            && admitted.is_none_or(|admitted| admitted == kind)
            && (!fenced || matches!(kind, Scene | Video))
    }
    let scope = "web-7-0011223344556677";
    let native = |root_scoped, admitted| Containment::native(root_scoped, admitted).unwrap();
    let open = || Containment::Open;
    let table = [
        // Independent Scene/Video, or Web, without scope or epoch.
        (
            "independent without scope or epoch",
            Hold::None,
            None,
            open(),
            vec![Scene, Video, Web],
        ),
        (
            "independent, epoch ended",
            Hold::None,
            Some(Admission::Unsupported),
            open(),
            vec![Scene, Video, Web],
        ),
        // Independent Scene/Video with the generation scope.
        (
            "independent with scope",
            Hold::Root,
            None,
            native(true, None),
            vec![Scene, Video],
        ),
        (
            "independent with scope, epoch ended",
            Hold::Root,
            Some(Admission::Unsupported),
            native(true, None),
            vec![Scene, Video],
        ),
        // Independent Scene/Video admitted by the epoch, with and without scope.
        (
            "admitted Scene without scope",
            Hold::None,
            Some(Admission::Contained(Scene)),
            native(false, Some(NativeKind::Scene)),
            vec![Scene],
        ),
        (
            "admitted Video without scope",
            Hold::None,
            Some(Admission::Contained(Video)),
            native(false, Some(NativeKind::Video)),
            vec![Video],
        ),
        // Also every group root and its make-before-break candidate.
        (
            "admitted Scene with scope",
            Hold::Root,
            Some(Admission::Contained(Scene)),
            native(true, Some(NativeKind::Scene)),
            vec![Scene],
        ),
        (
            "admitted Video with scope",
            Hold::Root,
            Some(Admission::Contained(Video)),
            native(true, Some(NativeKind::Video)),
            vec![Video],
        ),
        // Independent Web under the delegated service.
        (
            "Web under the service root",
            Hold::None,
            Some(Admission::Web),
            Containment::Web(WebContainment::Service),
            vec![Web],
        ),
        (
            "Web beneath its browser scope",
            Hold::Browser(scope.into()),
            Some(Admission::Web),
            Containment::Web(WebContainment::Beneath(scope.into())),
            vec![Web],
        ),
        // Held since registration, with or without the epoch's coverage.
        (
            "Web beneath its browser scope without epoch",
            Hold::Browser(scope.into()),
            None,
            Containment::Web(WebContainment::Beneath(scope.into())),
            vec![Web],
        ),
        (
            "Web beneath its browser scope, epoch ended",
            Hold::Browser(scope.into()),
            Some(Admission::Unsupported),
            Containment::Web(WebContainment::Beneath(scope.into())),
            vec![Web],
        ),
    ];
    for (case, hold, admission, expected, permitted) in table {
        let containment = containment_of(hold.clone(), admission).unwrap();
        assert_eq!(containment, expected, "{case}");
        assert_eq!(
            containment.held_by_generation(),
            hold != Hold::None,
            "{case}"
        );
        let admitted = match admission {
            Some(Admission::Contained(kind)) => Some(kind),
            _ => None,
        };
        let web = matches!(admission, Some(Admission::Web)) || matches!(hold, Hold::Browser(_));
        for kind in [Scene, Video, Web] {
            let permits = containment.permits(kind).is_ok();
            assert_eq!(permits, permitted.contains(&kind), "{case}: {kind:?}");
            assert_eq!(
                permits,
                former_permits(hold == Hold::Root, admitted, web, kind),
                "{case}: {kind:?}"
            );
        }
        let bootstrap = json!({crate::manager::containment::KEY: containment.value()});
        assert_eq!(
            Containment::parse(&bootstrap).unwrap(),
            containment,
            "{case}"
        );
    }
    for (hold, admission) in [
        (Hold::Root, Some(Admission::Web)),
        (
            Hold::Browser(scope.into()),
            Some(Admission::Contained(Scene)),
        ),
        (Hold::None, Some(Admission::Contained(Web))),
    ] {
        assert!(
            containment_of(hold.clone(), admission).is_err(),
            "{hold:?} with {admission:?} is not a launch"
        );
    }
}

/// Decision `shared/web-groups`: the root of a Web group launches beneath its
/// generation's browser scope, with or without the service epoch; it takes
/// the pointer of every output's view while input is on (a parallax Scene's
/// group root passes input through); its worker accepts the group only
/// beneath that scope.
#[cfg(target_os = "linux")]
#[test]
fn web_group_bootstrap_carries_its_browser_scope_and_pointer() {
    use crate::manager::containment::WebContainment;
    let mut fixture = Fixture::new();
    let a = fixture.web_assignment("A");
    let mut b = a.clone();
    b.output = "B".into();
    fixture.install(vec![a.clone(), b]);
    let mut owner = a.clone();
    owner.output = "@shared:desk".into();
    let scopes = fixture.root.join("scopes");
    fs::create_dir(&scopes).unwrap();
    let ticket = Ticket {
        request: 40,
        connection: 0,
    };
    let server = &mut fixture.server;
    server.recovery.test_capability(&scopes);
    server
        .recovery
        .test_launch_generation(&owner, ticket, &scopes)
        .unwrap();
    assert!(!server.recovery.fenced(ticket));
    let config = json!({"version":11,"assignments":[
            {"output":"A","project":a.project},{"output":"B","project":a.project}],
        "groups":[{"id":"desk","members":["A","B"]}]});
    let beneath = Containment::Web(WebContainment::Beneath(format!("web-{}", ticket.request)));
    let message = json!({"config":config,"shared_group":"desk"});
    assert_eq!(
        server.launch_containment(&owner, ticket, &message).unwrap(),
        beneath,
        "without the service epoch"
    );
    let directory = server.directory.clone();
    server.service_epoch = Some(service_recovery::synthetic_bootstrap(
        &server.store,
        &directory,
        100,
    ));
    assert_eq!(
        server.launch_containment(&owner, ticket, &message).unwrap(),
        beneath,
        "admitted by the service epoch"
    );
    assert_eq!(
        server.service_epoch.as_ref().unwrap().status()["automatic_supported"],
        true
    );

    assert_eq!(server.launch_pointer(&owner, true), (true, true));
    let mut opted_out = owner.clone();
    opted_out.pointer = false;
    assert_eq!(server.launch_pointer(&opted_out, true), (true, false));
    let parallax = fixture.scene_assignment("C");
    fs::write(
        parallax.project.join("scene.json"),
        br#"{"general":{"cameraparallax":true,"orthogonalprojection":{"width":64,"height":64}},"objects":[]}"#,
    )
    .unwrap();
    assert_eq!(
        fixture.server.launch_pointer(&parallax, false),
        (true, true)
    );
    assert_eq!(
        fixture.server.launch_pointer(&parallax, true),
        (false, false)
    );

    let members = json!([{"output":"A","request":41,"connection":0},
        {"output":"B","request":42,"connection":0}]);
    for (containment, accepted) in [
        (beneath, true),
        (Containment::Web(WebContainment::Service), false),
        (Containment::Open, false),
        (Containment::native(true, None).unwrap(), false),
    ] {
        let bootstrap = json!({"config":config,"shared_group":"desk","members":members,
            "audio":crate::config::WallpaperAudio::default().value(),
            crate::manager::containment::KEY:containment.value()});
        let (control, _events) =
            WorkerControl::channel(ticket, wlr_platform::StopToken::default()).unwrap();
        let launch = prepare_worker_launch(&control, &bootstrap, ticket);
        assert_eq!(
            launch.is_ok(),
            accepted,
            "{containment:?}: {:?}",
            launch.err()
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn content_stage_limit_follows_the_declared_preparation_kind() {
    let limits = [
        (Some("scene"), Some(Duration::from_secs(30))),
        (Some("scripted"), Some(Duration::from_secs(70))),
        (Some("unknown"), None),
        (None, None),
    ];
    for (kind, limit) in limits {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let mut fixture = waiting_candidate("cpu", false, Stdio::null(), stream);
        let server = &mut fixture.server;
        let request = server.candidates["A"].ticket.request;
        let mut event = json!({"event":"preparing-content","request":request,
            "preflight":"scene CPU content preparation; renderer not started"});
        if let Some(kind) = kind {
            event["preparation"] = kind.into();
        }
        send(&mut peer, &event).unwrap();
        let before = Instant::now();
        let _ = server.poll();
        let after = Instant::now();
        let content = server
            .candidates
            .get("A")
            .filter(|worker| worker.stage == Stage::Content);
        match limit {
            Some(limit) => {
                let deadline = content
                    .and_then(|worker| worker.deadline)
                    .unwrap_or_else(|| panic!("{kind:?} enters Content with a deadline"));
                assert!(
                    deadline >= before + limit && deadline <= after + limit,
                    "{kind:?}"
                );
            }
            None => assert!(content.is_none(), "{kind:?} is refused"),
        }
    }
}

#[cfg(target_os = "linux")]
const HANDSHAKE_TOKEN: &str = "0123456789abcdef0123456789abcdef";

/// The real worker entry, run by a re-exec of this test binary so that the
/// test process is its parent and the other end of its handshake.
#[test]
fn worker_handshake_child() {
    let (Ok(connect), Ok(token)) = (
        std::env::var("WLR_MANAGER_WORKER_CONNECT"),
        std::env::var("WLR_MANAGER_WORKER_TOKEN"),
    ) else {
        return;
    };
    children::end_with_the_stand();
    let options = BTreeMap::from([
        ("--connect".to_owned(), connect),
        ("--token".to_owned(), token),
        ("--start".to_owned(), WorkerStart::Launch.arg().to_owned()),
    ]);
    worker(options).unwrap();
}

#[cfg(target_os = "linux")]
/// An engine that closes its output and lives without connecting.
fn silent_engine(fixture: &Fixture) -> File {
    let path = fixture.root.join("silent-engine");
    let lifeline = fixture.children.lifeline_path();
    fs::write(
        &path,
        format!(
            "#!/usr/bin/python3\n\
             import os\n\
             os.close(1)\n\
             os.close(2)\n\
             open({lifeline:?}, 'rb').read()\n"
        ),
    )
    .unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    File::open(&path).unwrap()
}

#[cfg(target_os = "linux")]
fn handshake_sockets(directory: &Path) -> Vec<PathBuf> {
    fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("w-") && name.ends_with(".sock"))
        })
        .collect()
}

#[cfg(target_os = "linux")]
#[test]
fn worker_launch_refuses_a_hello_with_another_token() {
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("A");
    fixture.install(vec![assignment.clone()]);
    let path = fixture.root.join("wrong-token-engine");
    fs::write(
        &path,
        "#!/usr/bin/python3\n\
         import json, os, socket, sys\n\
         args = sys.argv[1:]\n\
         s = socket.socket(socket.AF_UNIX)\n\
         s.connect(args[args.index('--connect') + 1])\n\
         s.sendall((json.dumps({'token': 'not-the-token', 'pid': os.getpid()}) + '\\n').encode())\n",
    )
    .unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    let server = &mut fixture.server;
    server.engine = File::open(path).unwrap();
    let ticket = Ticket {
        request: 21,
        connection: 0,
    };

    let error = server.spawn(&assignment, ticket).err().unwrap();
    let failure = error.downcast_ref::<WorkerHandshakeFailure>().unwrap();
    assert!(!failure.timed_out);
    assert!(format!("{error:#}").contains("worker identity handshake mismatch"));
    assert!(handshake_sockets(&server.directory).is_empty());
}

#[cfg(target_os = "linux")]
#[test]
fn worker_launch_times_out_at_the_manager_deadline() {
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("A");
    fixture.install(vec![assignment.clone()]);
    fixture.server.engine = silent_engine(&fixture);
    let server = &mut fixture.server;
    let ticket = Ticket {
        request: 22,
        connection: 0,
    };

    let started = Instant::now();
    let error = {
        let _limit = ManagerIoDeadline::within(started + Duration::from_millis(300));
        server.spawn(&assignment, ticket).err().unwrap()
    };
    let failure = error.downcast_ref::<WorkerHandshakeFailure>().unwrap();
    assert!(failure.timed_out, "{error:#}");
    assert!(format!("{error:#}").contains("worker handshake timed out"));
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(handshake_sockets(&server.directory).is_empty());
}

#[cfg(target_os = "linux")]
#[test]
fn worker_handshake_poll_does_not_wait_and_sees_an_exit() {
    let mut fixture = Fixture::new();
    let handshake = WorkerHandshake::open(&fixture.server.directory, HANDSHAKE_TOKEN).unwrap();
    let path = handshake.path().to_owned();
    let mut owned = fixture.cpu_worker("A").0.owned;
    let deadline = Instant::now() + Duration::from_secs(30);

    let started = Instant::now();
    assert!(handshake.poll_accept(&owned, deadline).unwrap().is_none());
    assert!(started.elapsed() < Duration::from_secs(1));

    owned.force_kill().unwrap();
    // The exit wakes the wait long before its deadline.
    let error = handshake.accept_until(&owned, deadline).unwrap_err();
    assert!(format!("{error:#}").contains("worker exited during handshake"));
    assert!(started.elapsed() < Duration::from_secs(5));
    owned.try_wait().unwrap().unwrap();

    assert!(path.exists());
    drop(handshake);
    assert!(!path.exists());
}

/// A worker that said hello stops on SIGTERM while it waits for its
/// bootstrap: its termination handler is installed before the hello.
#[cfg(target_os = "linux")]
#[test]
fn worker_waiting_for_its_bootstrap_stops_on_sigterm() {
    let mut fixture = Fixture::new();
    let handshake = WorkerHandshake::open(&fixture.server.directory, HANDSHAKE_TOKEN).unwrap();
    let mut child = fixture
        .children
        .command("manager_runtime::tests::worker_handshake_child")
        .env("WLR_MANAGER_WORKER_CONNECT", handshake.path())
        .env("WLR_MANAGER_WORKER_TOKEN", HANDSHAKE_TOKEN)
        .spawn()
        .unwrap();
    fixture.children.adopt(&mut child);
    let mut owned = OwnedProcess::new(child).unwrap();
    let _stream = handshake
        .accept_until(&owned, Instant::now() + Duration::from_secs(10))
        .unwrap();

    let signalled = Instant::now();
    owned.request_stop().unwrap();
    assert!(
        readable([owned.exit_fd()], Duration::from_secs(4)).unwrap(),
        "worker did not stop before its bootstrap deadline"
    );
    let status = owned.try_wait().unwrap().unwrap();
    assert!(status.success(), "{status:?}");
    assert!(signalled.elapsed() < Duration::from_secs(4));
}

#[cfg(target_os = "linux")]
#[path = "compositor_restart.rs"]
mod compositor_restart;
