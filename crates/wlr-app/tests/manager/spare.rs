//! The spare display process: its own scope from exec, its hello by event,
//! adoption into a launch's generation, and retirement that is never a
//! failure. Scopes are stand-in directories (not kernel proof); the process
//! is the fake engine of the bootstrap tests, which waits for its bootstrap
//! as `manager worker` does.
use super::*;
use crate::manager_runtime::tests::Fixture;

#[cfg(target_os = "linux")]
const DEADLINE: Duration = Duration::from_secs(5);

/// The stand-in delegated parent of `fixture`'s scopes.
#[cfg(target_os = "linux")]
fn scopes(fixture: &Fixture) -> PathBuf {
    let scopes = fixture.root.join("scopes");
    if !scopes.exists() {
        fs::create_dir(&scopes).unwrap();
    }
    scopes
}

/// Opens the switching window of `fixture` (with a stand-in capability) and
/// starts its spare in the stand-in scope `scopes/spare-<n>`. Returns the
/// spare's PID and what its scope's `cgroup.procs` held when spawn returned.
#[cfg(target_os = "linux")]
fn start_spare(fixture: &mut Fixture) -> (u32, String) {
    let scopes = scopes(fixture);
    fixture.server.recovery.test_capability(&fixture.root);
    fixture.server.engine =
        crate::manager_runtime::bootstrap_tests::endpoint_recording_engine(&fixture.root);
    fixture.server.recovery.open_spare_window(Instant::now());
    let handshake =
        WorkerHandshake::open(&fixture.server.directory, &worker_token().unwrap()).unwrap();
    let mut command = fixture
        .server
        .worker_command(&handshake, WorkerStart::Spare)
        .unwrap();
    let procs = std::cell::RefCell::new(None);
    let mut spawned = None;
    fixture
        .server
        .recovery
        .spawn_spare_with(
            handshake,
            &mut command,
            |command| {
                let child = command.spawn()?;
                let path: PathBuf = procs.borrow().clone().expect("scope made before spawn");
                spawned = Some((child.id(), fs::read_to_string(&path)?));
                // The kernel would list the child; the stand-in is told.
                fs::write(&path, format!("{}\n", child.id()))?;
                Ok(child)
            },
            |_, sequence| {
                let name = format!("spare-{sequence}");
                let scope = stand_in_child_scope(&scopes, &name, true);
                fs::write(scopes.join(&name).join("cgroup.procs"), "").unwrap();
                *procs.borrow_mut() = Some(scopes.join(&name).join("cgroup.procs"));
                Ok(scope)
            },
        )
        .unwrap();
    spawned.expect("the spare was spawned")
}

/// Polls `fixture`'s spares until `done` holds.
#[cfg(target_os = "linux")]
fn poll_until(fixture: &mut Fixture, mut done: impl FnMut(&Recovery) -> bool) {
    let deadline = Instant::now() + DEADLINE;
    while !done(&fixture.server.recovery) {
        assert!(
            Instant::now() < deadline,
            "the spare did not settle in time"
        );
        fixture.server.recovery.poll_spares(Instant::now());
        thread::sleep(Duration::from_millis(5));
    }
}

#[cfg(target_os = "linux")]
fn connected(recovery: &Recovery) -> bool {
    recovery
        .spares
        .spare()
        .is_some_and(|spare| matches!(spare.link, Link::Connected(_)))
}

#[cfg(target_os = "linux")]
fn settled(recovery: &Recovery) -> bool {
    !recovery.spares.retiring()
}

#[cfg(target_os = "linux")]
fn kill(pid: u32) {
    rustix::process::kill_process(
        rustix::process::Pid::from_raw(pid as i32).unwrap(),
        rustix::process::Signal::KILL,
    )
    .unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn spare_enters_its_own_scope_on_exec_and_says_hello_by_event() {
    let mut fixture = Fixture::new();
    let (pid, procs_at_spawn) = start_spare(&mut fixture);
    assert_eq!(
        procs_at_spawn, "0",
        "the spare joins its scope before exec, not after"
    );
    let spare = fixture.server.recovery.spares.spare().expect("spare held");
    assert_eq!(spare.root.id(), pid);
    assert_eq!(spare.scope.group.name(), "spare-1");
    assert!(spare.scope.holds_root);
    // Until the hello the loop watches the handshake socket and the pidfd.
    assert_eq!(fixture.server.recovery.spare_fds().count(), 2);
    poll_until(&mut fixture, connected);
    assert_eq!(
        fixture.server.recovery.spare_fds().count(),
        1,
        "only its exit"
    );
    assert!(
        !fixture.root.join(format!("endpoint-{pid}.json")).exists(),
        "a spare gets no bootstrap until a launch adopts it"
    );
    fixture.server.recovery.close_spare_window("test ends");
    poll_until(&mut fixture, settled);
    assert!(!scopes(&fixture).join("spare-1").exists(), "scope removed");
}

/// A change adopts the waiting spare: its scope becomes the generation's,
/// its process receives the launch's bootstrap.
#[cfg(target_os = "linux")]
#[test]
fn a_change_adopts_the_spare_into_its_generation() {
    let mut fixture = Fixture::new();
    let assignment = fixture.scene_assignment("A");
    fixture.install(vec![assignment.clone()]);
    let (pid, _) = start_spare(&mut fixture);
    poll_until(&mut fixture, connected);
    assert!(
        fixture.server.unshown_admits(&assignment),
        "a Scene takes it"
    );
    let ticket = Ticket {
        request: 41,
        connection: 0,
    };
    let scopes = scopes(&fixture);
    let source = fixture
        .server
        .recovery
        .register_launch(
            &assignment,
            ticket,
            Some(&fixture.server.launch_wants(&assignment)),
        )
        .unwrap();
    let LaunchSource::Spare(adopted) = &source else {
        panic!("the ready spare is adopted");
    };
    let token = adopted.token.clone();
    let recovery = &fixture.server.recovery;
    assert_eq!(recovery.hold(ticket), Hold::Root);
    let generation = &recovery.generations[&ticket.request];
    assert_eq!(generation.scope.as_ref().unwrap().group.name(), "spare-1");
    assert!(generation.root_created);
    assert!(!scopes.join("worker-41").exists(), "no scope of its own");
    assert!(recovery.spare_wanted(), "the window wants the next spare");
    let config = Config {
        assignments: vec![assignment.clone()],
    };
    let message = json!({"config":serde_json::from_slice::<Value>(&config.encode().unwrap()).unwrap(),
        "audio":crate::config::WallpaperAudio::default().value(),
        "request":ticket.request,"connection":ticket.connection,"controller_audio":false});
    let (worker, _) = fixture
        .server
        .launch_worker(&assignment, ticket, &token, message, None, source)
        .unwrap();
    assert_eq!(worker.owned.id(), pid, "the launch's worker is the spare");
    fixture.server.candidates.insert("A".into(), worker);
    let note = fixture.root.join(format!("endpoint-{pid}.json"));
    let deadline = Instant::now() + DEADLINE;
    while !note.is_file() {
        assert!(Instant::now() < deadline, "the spare got no bootstrap");
        thread::sleep(Duration::from_millis(10));
    }
    let note: Value = serde_json::from_slice(&fs::read(note).unwrap()).unwrap();
    assert_eq!(note["bootstrap"]["request"], 41, "{note}");
    assert_eq!(note["fds"], 0, "{note}");
}

/// A spare that has not said hello is retired as an unused death (it is not
/// started again before the next change) and the launch goes on to register
/// its own exec in the same transaction.
#[cfg(target_os = "linux")]
#[test]
fn an_unconnected_spare_gives_way_to_an_exec_launch() {
    let mut fixture = Fixture::new();
    let assignment = fixture.scene_assignment("A");
    start_spare(&mut fixture);
    let ticket = Ticket {
        request: 41,
        connection: 0,
    };

    // As `spawn` asks: the window holds a spare and the launch admits one.
    assert!(fixture.server.recovery.spares.spare().is_some());
    assert!(fixture.server.unshown_admits(&assignment));
    let error = fixture
        .server
        .recovery
        .register_launch(
            &assignment,
            ticket,
            Some(&fixture.server.launch_wants(&assignment)),
        )
        .err()
        .expect("the stand-in capability makes no kernel scope");
    // The launch went on to its own exec registration: only that creates a
    // scope, and the CPU stand-in cannot.
    assert!(format!("{error:#}").contains("cgroup I/O"), "{error:#}");
    assert!(!fixture.server.recovery.has_generation(ticket.request));
    assert!(
        fixture.server.recovery.spares.retiring(),
        "the spare retires"
    );
    assert_eq!(fixture.server.recovery.spares.unused_deaths, 1);
    assert_eq!(fixture.server.recovery.spare_deadline(), None);
    poll_until(&mut fixture, settled);
}

/// A registration the manager refuses retires the ready spare.
#[cfg(target_os = "linux")]
#[test]
fn a_refused_registration_retires_the_spare() {
    let mut fixture = Fixture::new();
    let assignment = fixture.scene_assignment("A");
    start_spare(&mut fixture);
    poll_until(&mut fixture, connected);
    let ticket = Ticket {
        request: 41,
        connection: 0,
    };
    fixture
        .server
        .recovery
        .test_hold_unfenced_generation("A", ticket);
    let error = fixture
        .server
        .recovery
        .adopt_spare(&assignment, ticket)
        .err()
        .expect("a second generation 41 is refused");
    assert!(
        format!("{error:#}").contains("already registered"),
        "{error:#}"
    );
    let recovery = &fixture.server.recovery;
    assert!(recovery.spares.retiring(), "the spare retires");
    assert!(recovery.capability.is_some(), "delegated scopes stay");
    assert!(recovery.generations[&41].scope.is_none(), "untouched");
    fixture.server.recovery.test_forget_generation(41);
    poll_until(&mut fixture, settled);
}

/// The spare serves Scene and Video that decodes in software; Web keeps its
/// browser in a scope of its own.
#[test]
fn the_spare_serves_scene_and_software_video_only() {
    let mut fixture = Fixture::new();
    let scene = fixture.scene_assignment("S");
    let web = fixture.web_assignment("W");
    let video = fixture.assignment("V");
    fs::write(
        video.project.join("project.json"),
        br#"{"type":"video","file":"clip.mp4"}"#,
    )
    .unwrap();
    fs::write(video.project.join("clip.mp4"), b"").unwrap();
    assert!(fixture.server.unshown_admits(&scene));
    assert!(!fixture.server.unshown_admits(&web));
    assert!(
        fixture.server.installation.video_hwdec_available(),
        "the fixture installs the decode helper"
    );
    assert!(!fixture.server.unshown_admits(&video), "hardware decode");
    fixture.server.installation = crate::manager_runtime::install::Installation::unconfigured();
    assert!(fixture.server.unshown_admits(&video), "software decode");
}

/// Death while waiting is no failure and no episode; the spare is not
/// started again before the next change, and after two such deaths in a row
/// this manager starts no more.
#[cfg(target_os = "linux")]
#[test]
fn a_spare_that_dies_waiting_is_retired_without_an_episode() {
    let mut fixture = Fixture::new();
    for death in 1..=2 {
        let (pid, _) = start_spare(&mut fixture);
        poll_until(&mut fixture, connected);
        kill(pid);
        poll_until(&mut fixture, |recovery| {
            recovery.spares.spare().is_none() && settled(recovery)
        });
        let recovery = &fixture.server.recovery;
        assert_eq!(recovery.spares.unused_deaths, death);
        assert!(!recovery.spare_wanted(), "not restarted before a change");
        assert_eq!(recovery.spare_deadline(), None, "the window closed");
        assert!(recovery.generations.is_empty() && recovery.failing().next().is_none());
        assert!(!recovery.shutdown_unclean());
        assert!(!scopes(&fixture).join(format!("spare-{death}")).exists());
    }
    fixture.server.recovery.open_spare_window(Instant::now());
    assert!(
        !fixture.server.recovery.spare_wanted(),
        "two unused deaths in a row: no more spares"
    );
}

/// Stop and quiesce retire the spare first and wait for its end: its pidfd
/// and its empty scope.
#[cfg(target_os = "linux")]
#[test]
fn stop_and_quiesce_wait_for_the_spare_to_end() {
    for mode in [Shutdown::Signal, Shutdown::Quiesce] {
        let mut fixture = Fixture::new();
        start_spare(&mut fixture);
        poll_until(&mut fixture, connected);
        let recovery = &mut fixture.server.recovery;
        recovery.stop_all(mode);
        assert!(recovery.spares.spare().is_none(), "retired first");
        assert!(recovery.has_owners());
        assert!(!recovery.processes_extinct().unwrap());
        poll_until(&mut fixture, settled);
        let recovery = &fixture.server.recovery;
        assert!(!recovery.has_owners());
        assert!(recovery.processes_extinct().unwrap());
        assert!(!recovery.shutdown_unclean(), "a retired spare is clean");
        assert!(!scopes(&fixture).join("spare-1").exists());
    }
}

/// The spare lives only while outputs switch: each change extends the
/// window, and the loop's deadline retires it at the window's end.
#[cfg(target_os = "linux")]
#[test]
fn the_idle_window_retires_the_spare() {
    let mut fixture = Fixture::new();
    start_spare(&mut fixture);
    let opened = Instant::now();
    fixture.server.recovery.open_spare_window(opened);
    let later = opened + IDLE_WINDOW / 2;
    fixture.server.recovery.open_spare_window(later);
    assert_eq!(
        fixture.server.recovery.spare_deadline(),
        Some(later + IDLE_WINDOW),
        "a change extends the window"
    );
    fixture
        .server
        .recovery
        .poll_spares(later + IDLE_WINDOW - Duration::from_millis(1));
    assert!(fixture.server.recovery.spares.spare().is_some());
    fixture.server.recovery.poll_spares(later + IDLE_WINDOW);
    assert!(fixture.server.recovery.spares.spare().is_none());
    assert_eq!(fixture.server.recovery.spare_deadline(), None);
    poll_until(&mut fixture, settled);
    assert_eq!(
        fixture.server.recovery.spares.unused_deaths, 0,
        "not a death"
    );
}

/// Memory below the reserve and headroom starts no spare and closes the
/// window.
#[cfg(target_os = "linux")]
#[test]
fn low_memory_starts_no_spare() {
    let mut fixture = Fixture::new();
    let (worker, _peer) = fixture.cpu_worker("A");
    fixture.server.active.insert("A".into(), worker);
    fixture.server.recovery.test_capability(&fixture.root);
    fixture.low_memory();
    fixture.server.recovery.open_spare_window(Instant::now());
    assert!(fixture.server.recovery.spare_wanted());
    fixture.server.replenish_spare();
    assert!(!fixture.server.recovery.spare_wanted());
    assert_eq!(fixture.server.recovery.spare_deadline(), None);
    assert!(fixture.server.recovery.spares.spare().is_none());
    assert!(!fixture.server.recovery.spares.retiring());
}

/// With no independent output left to change the window closes.
#[cfg(target_os = "linux")]
#[test]
fn no_independent_output_left_retires_the_spare() {
    let mut fixture = Fixture::new();
    start_spare(&mut fixture);
    fixture.server.replenish_spare();
    assert!(fixture.server.recovery.spares.spare().is_none());
    assert_eq!(fixture.server.recovery.spare_deadline(), None);
    poll_until(&mut fixture, settled);
}

/// A Shared fit counts the spares' memory (`memory.current` of their
/// scopes) as available.
#[cfg(target_os = "linux")]
#[test]
fn spare_memory_is_what_its_scope_holds() {
    let mut fixture = Fixture::new();
    start_spare(&mut fixture);
    assert_eq!(
        fixture.server.recovery.spare_memory(),
        0,
        "unreadable: none"
    );
    fs::write(
        scopes(&fixture).join("spare-1/memory.current"),
        "70254592\n",
    )
    .unwrap();
    assert_eq!(fixture.server.recovery.spare_memory(), 70_254_592);
    fixture.server.recovery.close_spare_window("test ends");
    assert_eq!(
        fixture.server.recovery.spare_memory(),
        70_254_592,
        "a retired spare holds it until its scope goes"
    );
    poll_until(&mut fixture, settled);
}

/// A settings change retires the spare.
#[cfg(target_os = "linux")]
#[test]
fn a_change_of_the_service_retires_the_spare() {
    let mut fixture = Fixture::new();
    start_spare(&mut fixture);
    poll_until(&mut fixture, connected);
    crate::manager_runtime::tests::run_accepted(
        &mut fixture.server,
        crate::manager_runtime::tests::changes::service(&wlr_control::protocol::ManagerSettings {
            shared_processes: Some(false),
            ..Default::default()
        }),
    )
    .unwrap();
    assert!(fixture.server.recovery.spares.spare().is_none());
    assert_eq!(fixture.server.recovery.spare_deadline(), None);
    poll_until(&mut fixture, settled);
}

/// The worker side: a waiting spare returns only for the manager's write
/// (its bootstrap) or a termination signal.
#[test]
fn a_waiting_spare_wakes_for_its_bootstrap_or_a_stop() {
    let pair = || UnixStream::pair().unwrap();
    let ((stream, mut manager), (wake, woken)) = (pair(), pair());
    let stop = wlr_platform::StopToken::default();
    let waiting = {
        let stop = stop.clone();
        thread::spawn(move || await_spare_assignment(&stream, &woken, &stop).unwrap())
    };
    std::io::Write::write_all(&mut manager, b"{").unwrap();
    assert_eq!(waiting.join().unwrap(), SpareWait::Assigned);

    let ((stream, _manager), (mut wake_writer, woken)) = (pair(), pair());
    drop(wake);
    let waiting = {
        let stop = stop.clone();
        thread::spawn(move || await_spare_assignment(&stream, &woken, &stop).unwrap())
    };
    std::io::Write::write_all(&mut wake_writer, b"s").unwrap();
    assert_eq!(waiting.join().unwrap(), SpareWait::Stopped);

    let ((stream, _manager), (_wake, woken)) = (pair(), pair());
    stop.stop();
    assert_eq!(
        await_spare_assignment(&stream, &woken, &stop).unwrap(),
        SpareWait::Stopped,
        "a signal before the wake was registered"
    );
}

/// What a spare takes of the GPU before its bootstrap, recorded.
struct Recorder(
    std::sync::Mutex<Vec<&'static str>>,
    std::sync::mpsc::Sender<()>,
);

impl GpuBeforeBootstrap for Recorder {
    fn policy(&self) {
        self.0.lock().unwrap().push("policy");
        self.1.send(()).unwrap();
    }
}

/// The real spare path from its hello to its bootstrap takes only the GPU
/// policy step; a launch takes none. The device opens in the display path,
/// which starts after the bootstrap.
#[test]
fn a_waiting_spare_takes_only_the_gpu_policy() {
    for (start, steps) in [
        (WorkerStart::Spare, vec!["policy"]),
        (WorkerStart::Launch, vec![]),
    ] {
        let (mut stream, mut manager) = UnixStream::pair().unwrap();
        let (stepped, step) = std::sync::mpsc::channel();
        let gpu = std::sync::Arc::new(Recorder(Default::default(), stepped));
        let waiting = {
            let gpu = std::sync::Arc::clone(&gpu);
            thread::spawn(move || {
                let stop = wlr_platform::StopToken::default();
                await_bootstrap(start, &mut stream, &stop, &*gpu).unwrap()
            })
        };
        if start == WorkerStart::Spare {
            step.recv().unwrap();
            assert!(!waiting.is_finished(), "the spare waits for its bootstrap");
            assert_eq!(
                *gpu.0.lock().unwrap(),
                ["policy"],
                "nothing more while it waits"
            );
        }
        let frame = encode_frame(&json!({"request":41}), WORKER_BOOTSTRAP_BYTES).unwrap();
        std::io::Write::write_all(&mut manager, &frame).unwrap();
        let (bootstrap, descriptors) = waiting.join().unwrap().expect("assigned");
        assert_eq!(bootstrap["request"], 41);
        assert!(descriptors.is_empty());
        assert_eq!(*gpu.0.lock().unwrap(), steps, "{start:?}");
    }
}

#[test]
fn worker_start_round_trips_its_argument() {
    for start in [WorkerStart::Launch, WorkerStart::Spare] {
        assert_eq!(WorkerStart::parse(start.arg()).unwrap(), start);
    }
    assert!(WorkerStart::parse("parked").is_err());
}
