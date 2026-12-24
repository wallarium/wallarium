//! The event-driven dispatch loop over a CPU-only `Server`: idle cost, and
//! that every wake source (control push, worker socket, deadline, signal)
//! reaches it without a periodic tick. No GPU, compositor or wallpaper.

use super::super::tests::{
    Fixture,
    children::{Children, end_with_the_stand},
};
use super::*;
use std::{
    io::{BufRead, BufReader, Write as _},
    sync::Arc,
};

/// Generous bound for "at once": the loop has no tick to fall back on, so a
/// lost wake would show up as a hang (seconds), not as a few milliseconds.
pub(in super::super) const PROMPT: Duration = Duration::from_millis(50);

/// What the loop thread hands back: the server, the loop's result and the
/// endpoint watch it was given.
type Finished = (Server, Result<()>, Option<EndpointWatch>);

pub(in super::super) struct Running {
    stop: wlr_platform::StopToken,
    waker: Waker,
    sender: ControlSender,
    front: Arc<control::Front>,
    iterations: Arc<AtomicU64>,
    join: Option<thread::JoinHandle<Finished>>,
}

impl Running {
    /// Moves the fixture's server into a loop thread; `finish` puts it back.
    pub(in super::super) fn start(fixture: &mut Fixture) -> Self {
        Self::start_with(fixture, None)
    }

    /// [`Self::start`] with the socket path watch of `serve`.
    fn start_with(fixture: &mut Fixture, mut endpoint: Option<EndpointWatch>) -> Self {
        let spare = fixture.root.join("spare");
        let placeholder = Server::restore(
            Store::open(&spare).unwrap(),
            &spare,
            crate::desktop_id::DesktopId::for_test(1),
        )
        .unwrap();
        let mut server = std::mem::replace(&mut fixture.server, placeholder);
        let (sender, receiver) = mpsc::sync_channel(ControlQueue::MANAGER.capacity);
        let waker = Waker::new().unwrap();
        let sender = ControlSender {
            sender,
            waker: waker.clone(),
        };
        let receiver = ControlReceiver {
            receiver,
            max_wait: ControlQueue::MANAGER.max_wait,
            waker: waker.clone(),
            clock: server.latency.clock.clone(),
        };
        server.waker = waker.clone();
        let stop = wlr_platform::StopToken::default();
        let iterations = Arc::new(AtomicU64::new(0));
        let hub = Arc::new(control::Hub::new(control::initial_snapshot(&server)));
        let front = Arc::new(control::Front::new(
            Arc::clone(&hub),
            Box::new(|_| Ok(Vec::new())),
            crate::scene_admission::Launcher::absent(),
            stop.clone(),
            server.latency.clock.clone(),
            None,
        ));
        let join = {
            let stop = stop.clone();
            let iterations = Arc::clone(&iterations);
            thread::spawn(move || {
                let mut publisher = control::Publisher::new(hub);
                let mut inputs = LoopInputs {
                    receiver: &receiver,
                    signals: None,
                    accept: None,
                    endpoint: endpoint.as_mut(),
                };
                let result = run(&mut server, &mut inputs, &mut publisher, &stop, &iterations);
                (server, result, endpoint)
            })
        };
        Self {
            stop,
            waker,
            sender,
            front,
            iterations,
            join: Some(join),
        }
    }

    pub(in super::super) fn iterations(&self) -> u64 {
        self.iterations.load(Ordering::Relaxed)
    }

    /// Time until the loop runs another iteration, if within `limit`.
    pub(in super::super) fn next_iteration(&self, limit: Duration) -> Option<Duration> {
        self.iteration_after(|| (), limit)
    }

    /// Runs `trigger`, then the time from its return until the loop runs an
    /// iteration after it, if within `limit`. The count is read before the
    /// trigger: the wake it causes may start an iteration on another CPU
    /// before this thread runs again, and a count read after it would wait
    /// for the next iteration instead (the diagnostics flush 1 s later).
    pub(in super::super) fn iteration_after(
        &self,
        trigger: impl FnOnce(),
        limit: Duration,
    ) -> Option<Duration> {
        let base = self.iterations();
        trigger();
        let began = Instant::now();
        while began.elapsed() < limit {
            if self.iterations() > base {
                return Some(began.elapsed());
            }
            thread::sleep(Duration::from_micros(200));
        }
        None
    }

    /// Waits out the start-up iteration and the one diagnostics flush after it.
    pub(in super::super) fn settle(&self) {
        thread::sleep(control::DIAGNOSTICS_REFRESH + Duration::from_millis(200));
    }

    pub(in super::super) fn finish(mut self, fixture: &mut Fixture) -> Option<EndpointWatch> {
        self.stop.stop();
        self.waker.wake();
        let (server, result, endpoint) = self.join.take().unwrap().join().unwrap();
        result.unwrap();
        fixture.server = server;
        endpoint
    }
}

fn active_worker(fixture: &mut Fixture, output: &str) -> UnixStream {
    let assignment = fixture.assignment(output);
    fixture.install(vec![assignment]);
    let (worker, peer) = fixture.cpu_worker(output);
    fixture.server.active.insert(output.into(), worker);
    peer
}

#[test]
fn idle_loop_with_an_active_worker_does_not_wake() {
    let mut fixture = Fixture::new();
    let _peer = active_worker(&mut fixture, "A");
    let running = Running::start(&mut fixture);
    running.settle();
    let before = running.iterations();
    thread::sleep(Duration::from_secs(1));
    let idle = running.iterations() - before;
    eprintln!("idle iterations in 1 s: {idle}");
    assert!(idle <= 1, "idle loop woke {idle} times in 1 s");
    running.finish(&mut fixture);
}

#[test]
fn worker_message_wakes_the_loop_at_once() {
    let mut fixture = Fixture::new();
    let mut peer = active_worker(&mut fixture, "A");
    let running = Running::start(&mut fixture);
    running.settle();
    assert_eq!(running.next_iteration(Duration::from_millis(200)), None);
    let began = Instant::now();
    let woke = running
        .iteration_after(
            || peer.write_all(b"{\"event\":\"noop\"}\n").unwrap(),
            Duration::from_secs(5),
        )
        .unwrap();
    assert!(woke < PROMPT, "worker event waited {woke:?}");
    eprintln!("worker event to iteration: {:?}", began.elapsed());
    running.finish(&mut fixture);
}

#[test]
fn control_push_is_dispatched_without_a_tick() {
    use wlr_control::framing::{FrameReader, write_frame};
    use wlr_control::protocol::{ClientFrame, ClientHello, Reply, Request, ServerFrame};

    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("A");
    fixture.install(vec![assignment]);
    let running = Running::start(&mut fixture);
    running.settle();
    assert_eq!(running.next_iteration(Duration::from_millis(200)), None);
    let (stream, client) = UnixStream::pair().unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut peer = FrameReader::new(client);
    running.front.admit(stream, &running.sender);
    write_frame(
        peer.get_mut(),
        &ClientFrame::Hello(ClientHello::new("loop-test")),
    )
    .unwrap();
    assert!(matches!(peer.read().unwrap(), Some(ServerFrame::Hello(_))));
    let began = Instant::now();
    write_frame(
        peer.get_mut(),
        &ClientFrame::Request {
            id: 1,
            request: Request::Pause { outputs: None },
        },
    )
    .unwrap();
    let reply = peer.read::<ServerFrame>().unwrap();
    let latency = began.elapsed();
    assert!(
        matches!(
            reply,
            Some(ServerFrame::Result {
                id: 1,
                reply: Reply::Status(_)
            })
        ),
        "{reply:?}"
    );
    assert!(latency < PROMPT, "queued pause waited {latency:?}");
    eprintln!("push to reply: {latency:?}");
    running.finish(&mut fixture);
}

#[test]
fn worker_deadline_fires_on_time_without_a_tick() {
    let mut fixture = Fixture::new();
    let _peer = active_worker(&mut fixture, "A");
    let running = Running::start(&mut fixture);
    running.settle();
    running.finish(&mut fixture);
    // Settled again, now with a deadline 300 ms out.
    const AFTER: Duration = Duration::from_millis(300);
    let set = Instant::now();
    fixture.server.active.get_mut("A").unwrap().deadline = Some(set + AFTER);
    let running = Running::start(&mut fixture);
    // The start-up iteration, then nothing until the deadline.
    while running.iterations() == 0 {
        thread::yield_now();
    }
    running.next_iteration(Duration::from_secs(2)).unwrap();
    let at = set.elapsed();
    eprintln!("deadline {AFTER:?} observed after {at:?}");
    assert!(
        at >= AFTER && at < AFTER + PROMPT,
        "deadline iteration at {at:?}"
    );
    // The counter moves at the start of an iteration; the retiring worker's
    // next poll tick proves that iteration got through `poll`.
    running
        .next_iteration(PROMPT)
        .expect("the expired worker is retired on the poll tick");
    running.finish(&mut fixture);
    // The expiry is recorded as the output's cleanup failure.
    let status = fixture.server.status().unwrap().to_string();
    assert!(
        status.contains("deadline elapsed"),
        "deadline expiry not recorded: {status}"
    );
}

#[test]
fn next_poll_sleeps_in_steady_state_and_ticks_in_transitions() {
    let mut fixture = Fixture::new();
    let now = Instant::now();
    assert_eq!(fixture.server.next_poll(now), None, "empty manager sleeps");
    let _peer = active_worker(&mut fixture, "A");
    assert_eq!(fixture.server.next_poll(now), None, "active worker sleeps");
    let deadline = now + Duration::from_secs(7);
    fixture.server.active.get_mut("A").unwrap().deadline = Some(deadline);
    assert_eq!(fixture.server.next_poll(now), Some(deadline));
    fixture.server.active.get_mut("A").unwrap().stage = Stage::Preparing;
    assert_eq!(fixture.server.next_poll(now), Some(now + POLL_TICK));
    fixture.server.active.get_mut("A").unwrap().stage = Stage::Waiting;
    fixture.server.active.get_mut("A").unwrap().deadline = None;
    assert_eq!(
        fixture.server.next_poll(now),
        None,
        "waiting for output sleeps"
    );
}

/// The socket path watch costs no idle wake: a removed endpoint wakes the
/// loop through inotify at once and is reported, and the loop then sleeps.
#[cfg(target_os = "linux")]
#[test]
fn endpoint_removal_wakes_the_idle_loop_without_a_period() {
    let mut fixture = Fixture::new();
    let path = fixture.root.join("watched.sock");
    let _listener = UnixListener::bind(&path).unwrap();
    let endpoint = EndpointWatch::new(&path).unwrap();
    assert!(endpoint.fd().is_some(), "the directory is watched");
    assert_eq!(endpoint.next_check(), None, "no period while watched");
    let running = Running::start_with(&mut fixture, Some(endpoint));
    running.settle();
    let before = running.iterations();
    thread::sleep(Duration::from_secs(1));
    let idle = running.iterations() - before;
    eprintln!("idle iterations in 1 s with the endpoint watch: {idle}");
    assert!(idle <= 1, "idle loop woke {idle} times in 1 s");
    let began = Instant::now();
    let woke = running
        .iteration_after(|| fs::remove_file(&path).unwrap(), Duration::from_secs(5))
        .unwrap();
    eprintln!("endpoint removal to iteration: {:?}", began.elapsed());
    assert!(woke < PROMPT, "endpoint removal waited {woke:?}");
    // Past this iteration and the one diagnostics flush after it.
    running.settle();
    let before = running.iterations();
    thread::sleep(Duration::from_secs(1));
    let idle = running.iterations() - before;
    assert!(idle <= 1, "loop woke {idle} times in 1 s after the removal");
    let endpoint = running.finish(&mut fixture).unwrap();
    assert_eq!(endpoint.reported, Some(None), "the removal was observed");
}

/// Without inotify the watch falls back to its period, and the loop wakes
/// for it: the check still happens in an otherwise idle manager.
#[test]
fn unwatched_endpoint_is_checked_on_its_period() {
    let mut fixture = Fixture::new();
    let path = fixture.root.join("unwatched.sock");
    let _listener = UnixListener::bind(&path).unwrap();
    let mut endpoint = EndpointWatch::new(&path).unwrap();
    endpoint.notify = None;
    let running = Running::start_with(&mut fixture, Some(endpoint));
    running.settle();
    let woke = running
        .iteration_after(
            || fs::remove_file(&path).unwrap(),
            EndpointWatch::PERIOD + PROMPT,
        )
        .expect("the period wakes the idle loop");
    eprintln!("unwatched endpoint check after {woke:?}");
    // The counter moves at the start of an iteration; let it reach the check
    // before the stop, which would end it first.
    thread::sleep(PROMPT);
    let endpoint = running.finish(&mut fixture).unwrap();
    assert_eq!(endpoint.reported, Some(None), "the removal was observed");
}

const SIGNAL_CHILD: &str = "WLR_EVENT_LOOP_SIGNAL_CHILD";

/// Child half of `sigterm_wakes_the_idle_loop`: the real signal wiring of
/// `serve` (stop flag, then self-pipe) in front of an idle loop.
#[test]
fn signal_child() {
    if std::env::var_os(SIGNAL_CHILD).is_none() {
        return;
    }
    end_with_the_stand();
    let mut stop = wlr_platform::StopToken::default();
    let _flag = crate::termination::install(&mut stop).unwrap();
    let (signal_wake, signal_write) = UnixStream::pair().unwrap();
    signal_wake.set_nonblocking(true).unwrap();
    signal_write.set_nonblocking(true).unwrap();
    let _wake = crate::termination::wake_on_termination(&signal_write).unwrap();
    let mut fixture = Fixture::new();
    let (_sender, receiver) = mpsc::sync_channel(1);
    let receiver = ControlReceiver {
        receiver,
        max_wait: ControlQueue::MANAGER.max_wait,
        waker: Waker::new().unwrap(),
        clock: fixture.server.latency.clock.clone(),
    };
    fixture.server.waker = receiver.waker.clone();
    let hub = Arc::new(control::Hub::new(
        fixture
            .server
            .wire_status(&mut control::WireCache::default()),
    ));
    let mut publisher = control::Publisher::new(hub);
    let iterations = AtomicU64::new(0);
    println!("READY");
    std::io::stdout().flush().unwrap();
    let mut inputs = LoopInputs {
        receiver: &receiver,
        signals: Some(&signal_wake),
        accept: None,
        endpoint: None,
    };
    run(
        &mut fixture.server,
        &mut inputs,
        &mut publisher,
        &stop,
        &iterations,
    )
    .unwrap();
    println!("STOPPED {}", iterations.load(Ordering::Relaxed));
    std::io::stdout().flush().unwrap();
}

#[test]
fn sigterm_wakes_the_idle_loop() {
    let children = Children::new();
    let mut child = children
        .command("manager_runtime::event_loop::tests::signal_child")
        .env(SIGNAL_CHILD, "1")
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let ready = loop {
        let line = lines.next().expect("child ended before READY").unwrap();
        if line == "READY" {
            break Instant::now();
        }
    };
    // Past the start-up iteration and the diagnostics flush: fully idle.
    thread::sleep(
        (ready + control::DIAGNOSTICS_REFRESH + Duration::from_millis(300))
            .saturating_duration_since(Instant::now()),
    );
    let pid = rustix::process::Pid::from_raw(child.id() as i32).unwrap();
    let sent = Instant::now();
    rustix::process::kill_process(pid, rustix::process::Signal::TERM).unwrap();
    let (sender, stopped) = mpsc::channel();
    let reader = thread::spawn(move || {
        for line in lines {
            let line = line.unwrap();
            if let Some(count) = line.strip_prefix("STOPPED ") {
                let _ = sender.send((Instant::now(), count.to_owned()));
            }
        }
    });
    let result = stopped.recv_timeout(Duration::from_secs(5));
    if result.is_err() {
        let _ = child.kill();
    }
    child.wait().unwrap();
    reader.join().unwrap();
    let (at, iterations) = result.expect("SIGTERM did not end the idle loop");
    let latency = at - sent;
    eprintln!("SIGTERM to loop exit: {latency:?}; iterations {iterations}");
    assert!(latency < PROMPT, "SIGTERM waited {latency:?}");
    let iterations: u64 = iterations.parse().unwrap();
    assert!(iterations <= 3, "idle loop iterated {iterations} times");
}

/// E1 with every automatic reason on and a layout source connected: a storm
/// of niri events that leaves the classification unchanged (windows opening,
/// closing, moving and taking focus on an inactive workspace) never wakes
/// the idle loop; a change that matters wakes it at once. Idle and lock are
/// wanted but unreachable here, which costs no wake either.
#[cfg(target_os = "linux")]
#[test]
fn idle_loop_sleeps_through_a_niri_storm_that_changes_nothing() {
    use wlr_platform::desktop::{
        LayoutEndpoint,
        test_support::{tiled, workspace},
    };
    let directory = std::env::temp_dir().join(format!(
        "wlr-event-loop-niri-{}-{:?}",
        std::process::id(),
        thread::current().id()
    ));
    fs::create_dir_all(&directory).unwrap();
    let path = directory.join("niri.sock");
    let _ = fs::remove_file(&path);
    let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
    let (send, lines) = mpsc::channel::<String>();
    let (connected, accepted) = mpsc::channel();
    let niri = thread::spawn(move || {
        let (mut peer, _) = listener.accept().unwrap();
        let mut request = [0u8; 14];
        std::io::Read::read_exact(&mut peer, &mut request).unwrap();
        let workspaces = json!({"WorkspacesChanged":{"workspaces":[
            workspace(1, "A", true, None),
            workspace(2, "A", false, None),
        ]}});
        peer.write_all(
            format!(
                "{{\"Ok\":\"Handled\"}}\n{workspaces}\n{{\"WindowsChanged\":{{\"windows\":[]}}}}\n"
            )
            .as_bytes(),
        )
        .unwrap();
        connected.send(()).unwrap();
        for line in lines {
            peer.write_all(line.as_bytes()).unwrap();
        }
        let mut eof = [0];
        let _ = std::io::Read::read(&mut peer, &mut eof);
    });
    let mut fixture = Fixture::new();
    let _peer = active_worker(&mut fixture, "A");
    fixture.server.active.get_mut("A").unwrap().visual =
        crate::manager_runtime::VisualRecord::reported(
            wlr_platform::VisualBinding {
                connection_generation: 1,
                surface_generation: 1,
                geometry_revision: 1,
                size: wlr_platform::SurfaceSize {
                    physical: wlr_platform::PhysicalSize {
                        width: 1920,
                        height: 1080,
                    },
                    css_size: [1920, 1080],
                    scale120: 120,
                },
            },
            true,
        );
    fixture.server.signals.environment_mut().layout = Some(LayoutEndpoint::Niri(path.clone()));
    fixture
        .server
        .desktop
        .configure(desktop_policy::Mode::Auto)
        .unwrap();
    // The loop's first pass starts the niri adapter with the loop's waker.
    let running = Running::start(&mut fixture);
    accepted.recv_timeout(Duration::from_secs(10)).unwrap();
    running.settle();
    let before = running.iterations();
    let mut storm = String::new();
    for id in 10..210u64 {
        let window = tiled(id, 2, id, (900., 1000.));
        storm.push_str(&format!(
            "{}\n",
            json!({"WindowOpenedOrChanged":{"window":window}})
        ));
        storm.push_str(&format!("{}\n", json!({"WindowFocusChanged":{"id":id}})));
        storm.push_str(&format!(
            "{}\n",
            json!({"WindowLayoutsChanged":{"changes":[[id,window["layout"]]]}})
        ));
        if id % 2 == 0 {
            storm.push_str(&format!("{}\n", json!({"WindowClosed":{"id":id}})));
        }
    }
    send.send(storm).unwrap();
    thread::sleep(Duration::from_millis(500));
    let storm_wakes = running.iterations() - before;
    eprintln!("loop iterations during a 700-event niri storm: {storm_wakes}");
    assert_eq!(storm_wakes, 0, "an unchanged layout woke the loop");
    // A fullscreen window on the active workspace is a change: at once.
    let window = tiled(1, 1, 1, (1920., 1080.));
    let change = format!(
        "{}\n{}\n",
        json!({"WindowOpenedOrChanged":{"window":window}}),
        json!({"WorkspaceActiveWindowChanged":{"workspace_id":1,"active_window_id":1}})
    );
    let woke = running
        .iteration_after(|| send.send(change).unwrap(), Duration::from_secs(5))
        .expect("a layout change wakes the loop");
    assert!(woke < PROMPT, "layout change waited {woke:?}");
    running.finish(&mut fixture);
    let status = fixture.server.status().unwrap();
    assert_eq!(
        status["desktop_source"]["windows"], 101,
        "the storm reached the adapter: {}",
        status["desktop_source"]
    );
    assert_eq!(
        status["desktop_source"]["outputs"]["A"]["raw"], "fullscreen",
        "{}",
        status["desktop_source"]
    );
    drop(send);
    fixture.server.signals.set_layout(None);
    niri.join().unwrap();
    fs::remove_dir_all(directory).unwrap();
}
