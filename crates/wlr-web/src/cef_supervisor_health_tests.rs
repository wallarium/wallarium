//! CPU peers use actual health/pipe/frame paths and one owned /usr/bin/cat wrapper.
//! Kernel-counter files and verified-ready binding are controlled fixtures, not a
//! claim of cgroup/native qualification. No CEF/compositor/service is launched.
use super::*;
use std::os::unix::net::UnixStream;

struct Peer {
    owner: CefInstance,
    /// The stand-in directory of the owner's contained scope, removed after it.
    scope: Option<StandInScope>,
    status: Option<UnixStream>,
    control: Option<UnixStream>,
    frame: Option<File>,
    time: Instant,
    mono: u64,
    pid: u32,
}
/// Serializes `cat` spawns in this module.
///
/// Between fork and exec a spawned child holds a copy of every descriptor of
/// this test process; CLOEXEC closes it only inside execve, and the kernel wakes
/// the vfork parent slightly before that close. A peer end that one test drops
/// can therefore stay open while a sibling test spawns, and the expected
/// EOF/EPIPE does not arrive. [`close`] first shuts sockets down, which reaches
/// the peer regardless of duplicates, then waits out any in-flight spawn for
/// pipe ends (the wrapper's stdin) that cannot be shut down.
static SPAWN: std::sync::Mutex<()> = std::sync::Mutex::new(());
/// Closes a peer end so the other side observes EOF/EPIPE deterministically.
fn close<T: AsFd>(end: Option<T>) {
    if let Some(end) = end {
        match rustix::net::shutdown(&end, rustix::net::Shutdown::Both) {
            // A pipe has no shutdown; the spawn barrier below covers it. An
            // already disconnected socket needs nothing more.
            Ok(()) | Err(rustix::io::Errno::NOTSOCK | rustix::io::Errno::NOTCONN) => {}
            Err(error) => panic!("shutting down a test peer end: {error}"),
        }
    }
    drop(
        SPAWN
            .lock()
            .expect("a cat spawn panicked while holding the spawn lock"),
    );
}
fn stream_file(stream: UnixStream) -> File {
    File::from(OwnedFd::from(stream))
}
fn counters(bytes: &[u8]) -> File {
    let mut file = File::from(
        rustix::fs::memfd_create("wlr-counters-test", rustix::fs::MemfdFlags::CLOEXEC).unwrap(),
    );
    file.write_all(bytes).unwrap();
    file
}
impl Peer {
    fn new() -> Self {
        let mut owner = super::recovery_tests::inert_owner();
        owner.instance.terminal = None;
        owner.instance.cleanup_failure = None;
        let spawning = SPAWN
            .lock()
            .expect("a cat spawn panicked while holding the spawn lock");
        owner.instance.child = Some(
            Command::new("/usr/bin/cat")
                .env_clear()
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        drop(spawning);
        let pid = owner.instance.child.as_ref().unwrap().id();
        let (status, reader) = UnixStream::pair().unwrap();
        reader.set_nonblocking(true).unwrap();
        owner.instance.output = stream_file(reader);
        let (control, sink) = UnixStream::pair().unwrap();
        control.set_nonblocking(true).unwrap();
        owner.instance.input = Some(stream_file(control));
        let (reader, frame) = crate::cef_frames::pair().unwrap();
        owner.instance.frames = Some(crate::cef_frames::FrameChannel::new(reader));
        owner.views.open[0].frames = Some(crate::cef_frames::FrameReceiver::new(0));
        owner.instance.oom_events = Some(counters(b"oom 0\noom_kill 0\n"));
        owner.instance.pids_events = Some(counters(b"max 0\n"));
        owner.instance.supervisor.bind(pid);
        let time = Instant::now();
        owner.instance.heartbeat = Some(time);
        owner.instance.heartbeat_sent = time;
        Self {
            owner,
            scope: None,
            status: Some(status),
            control: Some(sink),
            frame: Some(frame),
            time,
            mono: 100_000_000_000,
            pid,
        }
    }
    fn send(&mut self, header: Header) {
        self.status
            .as_mut()
            .unwrap()
            .write_all(&header.encode())
            .unwrap();
    }
    fn closing(&self, deadline: u64, cause: u64) -> Header {
        Header {
            kind: crate::cef_ipc::Kind::Supervisor,
            generation: u64::from(self.pid),
            sequence: 2 | (1 << 4) | (cause << 6),
            nanos: deadline,
            width: 0,
            height: 0,
            payload: 0,
        }
    }
    fn final_record(
        &self,
        deadline: u64,
        cause: u64,
        signal: bool,
        status: u64,
        count_bits: [u64; 3],
    ) -> Header {
        Header {
            kind: crate::cef_ipc::Kind::Supervisor,
            generation: u64::from(self.pid),
            sequence: 2
                | (2 << 4)
                | (cause << 6)
                | ((if signal { 2 } else { 1 }) << 10)
                | (status << 12)
                | (count_bits[0] << 20)
                | (count_bits[1] << 34)
                | (count_bits[2] << 48),
            nanos: deadline,
            width: 0,
            height: 0,
            payload: 0,
        }
    }
    fn kill_wrapper(&mut self) {
        let wrapper = self.owner.instance.child.as_mut().unwrap();
        wrapper.kill().unwrap();
        wrapper.wait().unwrap();
    }
    /// The terminal status (kind 5) of an earlier protocol, which no kind
    /// of this one can express.
    fn former_terminal(code: u64) -> [u8; HEADER_BYTES] {
        let mut bytes = Header {
            sequence: code,
            ..Self::heartbeat()
        }
        .encode();
        bytes[10..12].copy_from_slice(&5u16.to_le_bytes());
        bytes
    }
    fn heartbeat() -> Header {
        Header {
            kind: crate::cef_ipc::Kind::Heartbeat,
            generation: 1,
            sequence: 0,
            nanos: 0,
            width: 0,
            height: 0,
            payload: 0,
        }
    }
    fn health(&mut self, millis: u64) -> Result<(), WebError> {
        let time = self.time + Duration::from_millis(millis);
        let mono = self.mono + millis * 1_000_000;
        self.owner
            .instance
            .health_with_clock(&mut self.owner.views, || (time, mono))
            .map_err(|error| self.owner.instance.classify_terminal_error(error))
    }
    fn close_control(&mut self) {
        close(self.control.take());
    }
    fn pcm_pipe(&mut self) -> UnixStream {
        let (writer, reader) = UnixStream::pair().unwrap();
        reader.set_nonblocking(true).unwrap();
        self.owner.instance.local_audio = true;
        self.owner.instance.pcm_output = Some(stream_file(reader));
        writer
    }
    fn poll_pending(&mut self, audio: bool) -> Result<bool, WebError> {
        if audio {
            self.owner.poll_audio().map(|data| data.is_none())
        } else {
            self.owner
                .view_mut(crate::CefViewId::FIRST)
                .unwrap()
                .poll_frame()
                .map(|data| matches!(data, CefPoll::Pending))
        }
    }
    fn retire(&mut self) {
        if let Some(mut child) = self.owner.instance.child.take() {
            let _ = child.kill();
            let _status = child.wait().unwrap();
            assert!(child.try_wait().unwrap().is_some(), "owned wrapper reaped");
        }
        self.owner.stop().unwrap();
        assert!(self.owner.instance.child.is_none() && self.owner.instance.scope().is_none());
    }
}
impl Drop for Peer {
    fn drop(&mut self) {
        // Exact owned child only. No scope/global process discovery or signalling.
        if let Some(mut child) = self.owner.instance.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}
#[test]
fn final_precedes_delayed_wrapper_exit_and_only_authorizes_retirement_entry() {
    let mut peer = Peer::new();
    peer.send(peer.final_record(0, 7, false, 0, [1; 3]));
    assert!(peer.health(0).is_err());
    assert_eq!(
        peer.owner.recovery_reason(),
        Some(CefRecoveryReason::TransportDisconnected)
    );
    assert!(
        peer.owner
            .instance
            .child
            .as_mut()
            .unwrap()
            .try_wait()
            .unwrap()
            .is_none(),
        "Final is not wrapper/scope retirement proof"
    );
    peer.retire();
}

#[test]
fn fatal_final_in_the_last_status_read_suppresses_queued_ready() {
    let mut peer = Peer::new();
    let mut sender = crate::cef_frames::OneViewSender::new(peer.frame.take().unwrap(), 0);
    sender
        .begin_view_damage(
            Header {
                kind: crate::cef_ipc::Kind::Frame,
                generation: 1,
                sequence: 1,
                nanos: 0,
                width: 1,
                height: 1,
                payload: 4,
            },
            crate::cef_frames::Pixels::Cpu(vec![0, 0, 0, 255]),
            crate::cef_damage::Damage::Full,
            1,
            0,
            crate::cef_frames::PublicationFlags {
                document_ready: true,
                activation: 0,
            },
        )
        .unwrap();
    let until = Instant::now() + Duration::from_secs(2);
    while sender.published_sequence() != Some(1) {
        assert!(Instant::now() < until, "bounded Ready publication");
        sender.tick().unwrap();
    }

    for _ in 0..3 {
        peer.send(Peer::heartbeat());
    }
    peer.send(peer.final_record(0, 7, false, 1, [1; 3]));

    assert!(
        peer.owner
            .view_mut(crate::CefViewId::FIRST)
            .unwrap()
            .poll_frame()
            .is_err()
    );
    assert_eq!(peer.owner.instance.supervisor.final_reason(), Some(None));
    assert!(
        peer.owner
            .view(crate::CefViewId::FIRST)
            .unwrap()
            .paint_update_waiting()
    );
    assert!(matches!(
        peer.owner
            .view(crate::CefViewId::FIRST)
            .unwrap()
            .document_state(),
        crate::CefDocumentState::Pending(_)
    ));
    assert_eq!(peer.owner.recovery_reason(), None);
    peer.retire();
}

/// Only the typed Final (kind 7) ends a session; the former kind 5 terminal
/// status is an invalid status record and grants no recovery.
#[test]
fn former_kind5_terminal_status_is_invalid_and_grants_no_recovery() {
    for code in [134, 137, 139] {
        let mut peer = Peer::new();
        peer.status
            .as_mut()
            .unwrap()
            .write_all(&Peer::former_terminal(code))
            .unwrap();
        let health = peer.health(0);
        assert!(
            matches!(&health, Err(WebError::Browser(message)) if message == "invalid CEF IPC message kind or control payload"),
            "{health:?}"
        );
        assert_eq!(peer.owner.recovery_reason(), None);
        peer.retire();
    }
}
#[test]
fn resolved_resource_counts_gate_recovery() {
    for (memory, pids, final_counts, recovered) in [
        (
            b"oom 0\noom_kill 0\n".as_slice(),
            b"max 0\n".as_slice(),
            [0; 3],
            true,
        ),
        (b"oom 1\noom_kill 0\n", b"max 0\n", [1; 3], false),
        (b"oom 0\noom_kill 1\n", b"max 0\n", [1; 3], false),
        (b"oom 0\noom_kill 0\n", b"max 1\n", [1; 3], false),
        (b"oom 0\noom_kill 0\n", b"unavailable\n", [1, 1, 0], false),
        (b"", b"", [1, 2, 1], false),
        (b"", b"", [1; 3], false),
    ] {
        let mut peer = Peer::new();
        peer.owner.instance.oom_events = Some(counters(memory));
        peer.owner.instance.pids_events = Some(counters(pids));
        peer.send(peer.final_record(0, 7, false, 0, final_counts));
        let error = peer.health(0).unwrap_err();
        assert!(matches!(&error, WebError::Browser(_)), "{error:?}");
        assert_eq!(
            error.to_string().contains("browser task limit reached"),
            pids == b"max 1\n"
        );
        assert_eq!(
            peer.owner.recovery_reason(),
            recovered.then_some(CefRecoveryReason::TransportDisconnected),
            "{memory:?}, {pids:?}, {final_counts:?}"
        );
        peer.retire();
    }
}

#[test]
fn oom_before_ready_with_contained_counter_fds() {
    let mut peer = Peer::new();
    peer.owner.instance.caps_verified = false;
    peer.owner.instance.supervisor = cef_caps::supervisor::Observed::default();
    // Stand-ins for the host's controller fds, readable after the wrapper is reaped.
    peer.owner.instance.oom_events = Some(counters(b"oom 1\noom_kill 0\noom_group_kill 3\n"));
    peer.health(0).unwrap();
    assert_eq!(
        peer.owner.instance.known_host_counts,
        ResourceCounts::default()
    );
    peer.kill_wrapper();
    close(peer.status.take());
    peer.health(1).unwrap();
    assert!(matches!(peer.health(202), Err(WebError::MemoryExhausted)));
    assert!(!peer.owner.instance.caps_verified);
    assert!(peer.owner.instance.supervisor.final_reason().is_none());
    assert_eq!(peer.owner.recovery_reason(), None);
    peer.retire();
}

#[test]
fn systemd_final_after_reap_can_supply_counts_before_verified_ready() {
    for (counts, exhausted) in [([3, 4, 1], true), ([1; 3], false)] {
        let mut peer = Peer::new();
        peer.owner.instance.caps_verified = false;
        peer.owner.instance.supervisor = cef_caps::supervisor::Observed::default();
        peer.owner.instance.oom_events = None;
        peer.owner.instance.pids_events = None;
        let wrapper = peer.owner.instance.child.as_mut().unwrap();
        close(wrapper.stdin.take());
        wrapper.wait().unwrap();

        peer.send(Header {
            kind: crate::cef_ipc::Kind::ScopeReady,
            generation: 1,
            sequence: u64::from(peer.pid),
            nanos: 0,
            width: 0,
            height: 0,
            payload: 0,
        });
        peer.send(Peer::heartbeat());
        peer.send(peer.final_record(0, 8, true, if exhausted { 15 } else { 9 }, counts));
        close(peer.status.take());

        let error = peer.health(0).unwrap_err();
        assert_eq!(matches!(error, WebError::MemoryExhausted), exhausted);
        assert!(!peer.owner.instance.caps_verified);
        assert!(peer.owner.instance.supervisor.final_reason().is_some());
        assert_eq!(peer.owner.recovery_reason(), None);
        peer.retire();
    }
}

#[test]
fn failed_host_pread_uses_final_or_leaves_counts_unknown() {
    for final_arrives in [true, false] {
        let mut peer = Peer::new();
        let (memory, _writer) = std::io::pipe().unwrap();
        let memory = File::from(OwnedFd::from(memory));
        assert!(rustix::io::pread(&memory, &mut [0], 0).is_err());
        peer.owner.instance.oom_events = Some(memory);
        peer.owner.instance.pids_events = None;
        if final_arrives {
            peer.send(peer.final_record(0, 8, true, 9, [5, 3, 1]));
        }
        close(peer.status.take());
        let error = if final_arrives {
            peer.health(0).unwrap_err()
        } else {
            peer.health(0).unwrap();
            peer.health(201).unwrap_err()
        };
        if final_arrives {
            assert!(matches!(error, WebError::MemoryExhausted));
        } else {
            assert!(matches!(error, WebError::Browser(_)));
        }
        assert_eq!(peer.owner.recovery_reason(), None);
        peer.retire();
    }
}

#[test]
fn stop_after_oom_propagates_a_typed_error_through_retirement() {
    for use_final in [false, true] {
        let mut peer = Peer::new();
        let expired = u64::try_from(UI_HEARTBEAT_BUDGET.as_millis()).unwrap() + 1;
        let timeout = peer.health(expired).unwrap_err();
        assert!(
            timeout.to_string().contains("CEF UI heartbeat timeout"),
            "{timeout}"
        );
        assert_eq!(
            peer.owner.recovery_reason(),
            Some(CefRecoveryReason::HeartbeatTimeout)
        );
        assert!(peer.owner.instance.known_host_counts.within_limits());
        if use_final {
            let (memory, _writer) = std::io::pipe().unwrap();
            peer.owner.instance.oom_events = Some(File::from(OwnedFd::from(memory)));
            peer.send(peer.final_record(0, 8, true, 15, [3, 4, 1]));
        } else {
            peer.owner.instance.oom_events = Some(counters(b"oom 2\noom_kill 3\n"));
        }
        peer.kill_wrapper();
        close(peer.status.take());

        let mut session = Some(std::mem::replace(&mut peer.owner, CefInstance::inert()));
        let mut recovery = CefRecovery::stop(&mut session).unwrap();
        let until = Instant::now() + Duration::from_secs(2);
        loop {
            match recovery.poll() {
                Ok(CefRecoveryPoll::Pending) => {
                    assert!(Instant::now() < until, "retirement timed out");
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(WebError::MemoryExhausted) => break,
                other => panic!("unexpected retirement result: {other:?}"),
            }
        }
        assert!(recovery.failure().is_none());
        let diagnostic = recovery.take_retired_diagnostics().unwrap();
        assert_eq!(
            diagnostic.stop_error(),
            Some(WebError::MemoryExhausted.to_string().as_str())
        );
        assert!(matches!(recovery.poll().unwrap(), CefRecoveryPoll::Stopped));
    }
}

#[test]
fn stop_drains_full_status_pipe_before_wrapper_exit_to_receive_oom_final() {
    const PROBE: &str = "WLR_TEST_STOP_FULL_STATUS_PIPE";
    const TEST: &str = concat!(
        "cef_session::supervisor_health_tests::",
        "stop_drains_full_status_pipe_before_wrapper_exit_to_receive_oom_final"
    );
    if std::env::var_os(PROBE).is_some() {
        // Wait for the session's shutdown command before attempting Final delivery.
        std::io::stdin().lock().read_exact(&mut [0]).unwrap();
        cef_caps::supervisor_fixture::report_oom_to_status_pipe_and_exit();
    }

    let (output, writer) = std::io::pipe().unwrap();
    let output = File::from(OwnedFd::from(output));
    let writer = File::from(OwnedFd::from(writer));
    for fd in [&output, &writer] {
        let flags = rustix::fs::fcntl_getfl(fd).unwrap();
        rustix::fs::fcntl_setfl(fd, flags | OFlags::NONBLOCK).unwrap();
    }
    let heartbeat = Peer::heartbeat().encode();
    loop {
        match rustix::io::write(&writer, &heartbeat) {
            Ok(HEADER_BYTES) => {}
            Err(rustix::io::Errno::AGAIN) => break,
            result => panic!("filling the status pipe: {result:?}"),
        }
    }

    let mut owner = CefInstance::inert();
    owner.instance.terminal = None;
    owner.instance.cleanup_failure = None;
    owner.instance.output = output;
    let (memory, _memory_writer) = std::io::pipe().unwrap();
    let memory = File::from(OwnedFd::from(memory));
    assert!(rustix::io::pread(&memory, &mut [0], 0).is_err());
    owner.instance.oom_events = Some(memory);

    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", TEST])
        .env(PROBE, "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::from(writer))
        .spawn()
        .unwrap();
    owner.instance.input = Some(File::from(OwnedFd::from(child.stdin.take().unwrap())));
    owner.instance.supervisor.bind(child.id());
    owner.instance.child = Some(child);

    let error = owner.stop().expect_err("the wrapper reported a scope OOM");
    assert!(matches!(error, WebError::MemoryExhausted), "{error:?}");
}

#[test]
fn scope_stop_failure_preserves_typed_oom_cause() {
    use std::error::Error;

    const STOP_FAILURE: &str = "scope stop is unavailable in this fixture";
    let mut owner = CefInstance::inert();
    owner.instance.cleanup_failure = None;
    owner.instance.oom_events = Some(counters(b"oom 1\noom_kill 1\n"));
    owner.instance.pids_events = Some(counters(b"max 0\n"));
    let mut tools = crate::cef_tools::CefTools::unexecuted();
    tools.systemctl = crate::cef_tools::ScopeTool::Unavailable(STOP_FAILURE.into());
    owner.instance.rooted = Some(Rooted {
        recipe: LaunchRecipe {
            instance: owner.instance.id,
            config: CefConfig {
                helper: PathBuf::from("not-executed"),
                runtime: PathBuf::from("not-loaded"),
                lifetime: CefLifetime::Continuous,
                timezone: "UTC".into(),
                local_audio: false,
                contained_service: false,
                contained_parent: None,
                frame_rate: 30,
                properties: None,
                hardware: None,
                gpu_frames: GpuFrameConfig::default(),
                tools,
                injected_fault: None,
            },
            root: Arc::new(File::open("/dev/null").unwrap()),
            entry: "index.html".into(),
            pointer_ordinal: 0,
        },
        scope: Some("wlr-cef-stop-test.scope".into()),
    });

    let error = owner.stop().expect_err("scope retirement failed");
    assert!(error.to_string().contains(STOP_FAILURE), "{error:?}");
    assert!(!matches!(error, WebError::MemoryExhausted), "{error:?}");
    assert!(owner.instance.scope().is_some());
    let has_oom_cause =
        std::iter::successors(error.source(), |&cause| cause.source()).any(|cause| {
            matches!(
                cause.downcast_ref::<WebError>(),
                Some(WebError::MemoryExhausted)
            )
        });
    assert!(
        has_oom_cause,
        "scope stop failure lost the typed OOM cause: {error:?}"
    );
}

fn peer_with_recovery_before_task_limit() -> Peer {
    let mut peer = Peer::new();
    let expired = u64::try_from(UI_HEARTBEAT_BUDGET.as_millis()).unwrap() + 1;
    let timeout = peer.health(expired).unwrap_err();
    assert!(timeout.to_string().contains("CEF UI heartbeat timeout"));
    assert_eq!(
        peer.owner.recovery_reason(),
        Some(CefRecoveryReason::HeartbeatTimeout)
    );
    let events = peer.owner.instance.pids_events.as_ref().unwrap();
    let updated = b"max 1\n";
    assert_eq!(
        rustix::io::pwrite(events, updated, 0).unwrap(),
        updated.len()
    );
    peer
}

#[test]
fn stop_revokes_recovery_after_host_records_task_limit() {
    let mut peer = peer_with_recovery_before_task_limit();
    let child = peer.owner.instance.child.as_mut().unwrap();
    close(child.stdin.take());
    assert!(child.wait().unwrap().success());

    peer.owner.stop().unwrap();
    assert_eq!(peer.owner.recovery_reason(), None);
}

#[test]
fn terminal_error_revokes_recovery_after_host_records_task_limit() {
    let mut peer = peer_with_recovery_before_task_limit();
    let error = peer
        .owner
        .instance
        .classify_terminal_error(WebError::Browser("helper disconnected".into()));
    assert!(error.to_string().contains("browser task limit reached"));
    assert_eq!(peer.owner.recovery_reason(), None);
    peer.retire();
}

#[test]
fn unreadable_host_counters_preserve_the_highest_known_values() {
    let mut peer = Peer::new();
    peer.owner.instance.oom_events = Some(counters(b"oom 4\noom_kill 2\n"));
    peer.owner.instance.pids_events = Some(counters(b"max 5\n"));
    let before = peer.owner.instance.capture_terminal_counts();
    peer.owner.instance.oom_events = None;
    peer.owner.instance.pids_events = None;
    peer.send(peer.final_record(0, 8, true, 9, [2, 4, 2]));
    assert!(matches!(peer.health(0), Err(WebError::MemoryExhausted)));
    assert_eq!(
        peer.owner.instance.terminal_counts(),
        ResourceCounts {
            oom_kill: Some(3),
            ..before
        }
    );
    peer.retire();
}

#[test]
fn late_host_drains_expired_closing_at_budget_edge_then_already_written_final() {
    let mut peer = Peer::new();
    let old_deadline = peer.mono - 10_000_000_000;
    for _ in 0..3 {
        peer.send(Peer::heartbeat());
    }
    peer.send(peer.closing(old_deadline, 3));
    peer.send(peer.final_record(old_deadline, 3, true, 9, [1; 3]));
    peer.health(0).unwrap();
    assert_eq!(peer.owner.recovery_reason(), None);
    assert!(peer.health(1).is_err());
    assert_eq!(
        peer.owner.recovery_reason(),
        Some(CefRecoveryReason::TransportDisconnected)
    );
    peer.retire();
}
#[test]
fn earliest_eof_anchor_duplicate_and_heartbeat_cannot_renew_delivery() {
    let mut peer = Peer::new();
    let expired = peer.mono - 10_000_000_000;
    peer.owner.instance.disconnected_since = Some(peer.time);
    peer.send(peer.closing(expired, 3));
    peer.health(199).unwrap();
    peer.send(peer.closing(expired, 3));
    peer.send(Peer::heartbeat());
    assert!(peer.health(201).is_err());
    assert_eq!(peer.owner.recovery_reason(), None);
    peer.retire();
}
#[test]
fn original_unexpired_grace_bridges_early_eof_but_missing_final_is_fatal() {
    let mut peer = Peer::new();
    let deadline = peer.mono + 2_000_000_000;
    peer.owner.instance.disconnected_since = Some(peer.time - Duration::from_secs(1));
    peer.send(peer.closing(deadline, 3));
    peer.health(0).unwrap();
    peer.health(1999).unwrap();
    peer.health(2200).unwrap();
    assert!(peer.health(2201).is_err());
    assert_eq!(peer.owner.recovery_reason(), None);
    peer.retire();
}
#[test]
fn fresh_record_clock_accepts_closing_created_after_initial_poll_sample() {
    let mut peer = Peer::new();
    peer.send(peer.closing(peer.mono + 2_001_000_000, 3));
    let mut calls = 0;
    let time = peer.time;
    let mono = peer.mono;
    peer.owner
        .instance
        .health_with_clock(&mut peer.owner.views, || {
            calls += 1;
            let offset = if calls == 1 { 0 } else { 1 };
            (
                time + Duration::from_millis(offset),
                mono + offset * 1_000_000,
            )
        })
        .unwrap();
    assert!(calls >= 3);
    peer.retire();
}
#[test]
fn malformed_truncated_wrong_pid_future_and_conflicting_final_are_fatal() {
    for kind in 0..6 {
        let mut peer = Peer::new();
        let deadline = peer.mono + 2_000_000_000;
        let mut header = peer.closing(deadline, 3);
        match kind {
            0 => header.generation += 1,
            1 => header.sequence |= 1 << 63,
            2 => header.nanos += 1,
            3 => {
                peer.send(header);
                header.nanos -= 1;
            }
            4 => {
                peer.send(header);
                header = peer.final_record(deadline, 1, false, 0, [1; 3]);
            }
            5 => header.nanos = u64::MAX,
            _ => unreachable!(),
        }
        peer.send(header);
        assert!(peer.health(0).is_err());
        assert_eq!(peer.owner.recovery_reason(), None);
        peer.retire();
    }
    let mut peer = Peer::new();
    let bytes = peer.final_record(0, 7, false, 0, [1; 3]).encode();
    peer.status
        .as_mut()
        .unwrap()
        .write_all(&bytes[..31])
        .unwrap();
    close(peer.status.take());
    let health = peer.health(0);
    assert!(
        matches!(health, Err(WebError::Limit("truncated CEF status header"))),
        "{health:?}"
    );
    assert_eq!(peer.owner.recovery_reason(), None);
    peer.retire();
}
#[test]
fn partial_status_cannot_become_heartbeat_or_wrapper_success_recovery() {
    for exited in [false, true] {
        let mut peer = Peer::new();
        let bytes = peer.final_record(0, 7, false, 0, [1; 3]).encode();
        peer.status
            .as_mut()
            .unwrap()
            .write_all(&bytes[..31])
            .unwrap();
        if exited {
            let mut wrapper = peer.owner.instance.child.take().unwrap();
            close(wrapper.stdin.take());
            assert!(wrapper.wait().unwrap().success());
            peer.owner.instance.child = Some(wrapper);
        }
        assert!(peer.health(6000).is_err());
        assert_eq!(peer.owner.recovery_reason(), None);
        peer.retire();
    }
}

#[test]
fn unknown_bare_status_and_frame_eof_keep_the_original_200ms_failure() {
    let mut peer = Peer::new();
    close(peer.status.take());
    peer.health(0).unwrap();
    peer.health(200).unwrap();
    assert!(peer.health(201).is_err());
    assert_eq!(peer.owner.recovery_reason(), None);
    peer.retire();
    let mut peer = Peer::new();
    close(peer.frame.take());
    assert!(matches!(
        peer.owner
            .view_mut(crate::CefViewId::FIRST)
            .unwrap()
            .poll_frame()
            .unwrap(),
        CefPoll::Pending
    ));
    peer.owner.instance.disconnected_since = Some(Instant::now() - Duration::from_millis(201));
    assert!(
        peer.owner
            .view_mut(crate::CefViewId::FIRST)
            .unwrap()
            .poll_frame()
            .is_err()
    );
    assert_eq!(peer.owner.recovery_reason(), None);
    peer.retire();
}
#[test]
fn frame_eof_uses_valid_closing_then_final_without_new_wait_window() {
    let mut peer = Peer::new();
    let kernel = crate::audio::monotonic_nanos();
    peer.send(peer.closing(kernel + 2_000_000_000, 3));
    close(peer.frame.take());
    peer.owner.instance.disconnected_since = Some(Instant::now() - Duration::from_millis(201));
    assert!(matches!(
        peer.owner
            .view_mut(crate::CefViewId::FIRST)
            .unwrap()
            .poll_frame()
            .unwrap(),
        CefPoll::Pending
    ));
    peer.send(peer.final_record(kernel + 2_000_000_000, 3, true, 9, [1; 3]));
    assert!(
        peer.owner
            .view_mut(crate::CefViewId::FIRST)
            .unwrap()
            .poll_frame()
            .is_err()
    );
    assert_eq!(
        peer.owner.recovery_reason(),
        Some(CefRecoveryReason::TransportDisconnected)
    );
    peer.retire();
}
#[test]
fn deadline_user_stop_and_forged_stderr_cannot_resurrect() {
    let mut peer = Peer::new();
    peer.owner.instance.deadline = Some(peer.time + Duration::from_millis(1));
    peer.send(peer.final_record(0, 7, false, 0, [1; 3]));
    assert!(matches!(
        peer.health(1),
        Err(WebError::Limit("CEF session deadline exceeded"))
    ));
    assert_eq!(peer.owner.recovery_reason(), None);
    peer.retire();
    let mut peer = Peer::new();
    peer.owner.instance.stop_diagnostics.feed(format!("WLR_CAPS_STOP1 {{\"pid\":{},\"phase\":\"final\",\"first\":\"host_lease_expired\",\"host_age_ms\":6000,\"queued\":0,\"io_errno\":null,\"child_code\":0,\"child_signal\":null,\"oom\":0,\"oom_kill\":0,\"pids_max\":0}}\n", peer.pid).as_bytes());
    close(peer.status.take());
    peer.health(0).unwrap();
    assert!(peer.health(201).is_err());
    assert_eq!(peer.owner.recovery_reason(), None);
    peer.retire();
    let mut peer = Peer::new();
    peer.send(peer.final_record(0, 7, false, 0, [1; 3]));
    // Closing actual owned cat stdin lets stop reap it normally; unread Final must
    // not reopen a stopped owner or confer a retry token after explicit Stop.
    close(peer.owner.instance.child.as_mut().unwrap().stdin.take());
    peer.owner.stop().unwrap();
    assert!(matches!(
        peer.owner
            .view_mut(crate::CefViewId::FIRST)
            .unwrap()
            .poll_frame()
            .unwrap(),
        CefPoll::Stopped
    ));
    assert_eq!(peer.owner.recovery_reason(), None);
    peer.retire();
}
#[test]
fn wrapper_exit0_without_final_recovers_only_with_clean_caps() {
    for clean in [true, false] {
        let mut peer = Peer::new();
        if !clean {
            peer.owner.instance.pids_events = None;
        }
        let mut wrapper = peer.owner.instance.child.take().unwrap();
        close(wrapper.stdin.take());
        assert!(wrapper.wait().unwrap().success());
        peer.owner.instance.child = Some(wrapper);
        peer.health(0).unwrap();
        assert!(peer.health(201).is_err());
        assert_eq!(
            peer.owner.recovery_reason(),
            clean.then_some(CefRecoveryReason::TransportDisconnected)
        );
        peer.retire();
    }
}

#[test]
fn pending_real_priority_does_not_preempt_buffered_final_on_closed_control() {
    let mut peer = Peer::new();
    peer.owner
        .instance
        .priority
        .viewport(
            crate::CefViewId::FIRST,
            cef_ipc::viewport_control(
                crate::CefViewId::FIRST,
                peer.owner.views.open[0].viewport,
                2,
            ),
        )
        .unwrap();
    peer.close_control();
    peer.send(peer.final_record(0, 7, false, 0, [1; 3]));
    assert!(
        peer.owner
            .view_mut(crate::CefViewId::FIRST)
            .unwrap()
            .poll_frame()
            .is_err()
    );
    assert_eq!(
        peer.owner.recovery_reason(),
        Some(CefRecoveryReason::TransportDisconnected)
    );
    assert!(
        peer.owner.instance.priority.pending(),
        "no outgoing flush before Final classification"
    );
    peer.retire();
}
#[test]
fn actual_setters_retain_requests_on_broken_pipe_before_final_classification() {
    for resize in [false, true] {
        let mut peer = Peer::new();
        peer.close_control();
        if resize {
            let viewport = CefViewport::new([2, 2], 120).unwrap();
            peer.owner
                .view_mut(crate::CefViewId::FIRST)
                .unwrap()
                .resize_viewport(viewport)
                .unwrap();
            assert_eq!(peer.owner.views.open[0].viewport, viewport);
            assert_eq!(peer.owner.views.open[0].generation, 2);
        } else {
            peer.owner
                .set_spectrum_state(crate::AudioState::Running, 7)
                .unwrap();
            assert_eq!(
                peer.owner.instance.spectrum_state,
                crate::AudioState::Running
            );
            assert_eq!(peer.owner.instance.spectrum_generation, 7);
        }
        assert!(peer.owner.instance.priority.pending());
        assert!(peer.owner.instance.disconnected_since.is_some());
        assert!(peer.owner.instance.terminal.is_none());
        assert_eq!(peer.owner.recovery_reason(), None);
        peer.send(peer.final_record(0, 7, false, 0, [1; 3]));
        assert!(
            peer.owner
                .view_mut(crate::CefViewId::FIRST)
                .unwrap()
                .poll_frame()
                .is_err()
        );
        assert_eq!(
            peer.owner.recovery_reason(),
            Some(CefRecoveryReason::TransportDisconnected)
        );
        peer.retire();
    }
}
#[test]
fn command_broken_pipe_without_final_is_bounded_and_other_write_error_is_fatal() {
    let mut peer = Peer::new();
    peer.close_control();
    peer.owner
        .set_spectrum_state(crate::AudioState::Running, 7)
        .unwrap();
    peer.owner.instance.disconnected_since = Some(peer.time);
    assert!(peer.health(201).is_err());
    assert_eq!(peer.owner.recovery_reason(), None);
    peer.retire();
    let mut peer = Peer::new();
    peer.owner.instance.input = Some(File::open("/dev/null").unwrap());
    assert!(
        peer.owner
            .set_spectrum_state(crate::AudioState::Running, 7)
            .is_err()
    );
    assert!(peer.owner.instance.terminal.is_some());
    assert_eq!(peer.owner.recovery_reason(), None);
    peer.send(peer.final_record(0, 7, false, 0, [1; 3]));
    assert!(
        peer.owner
            .view_mut(crate::CefViewId::FIRST)
            .unwrap()
            .poll_frame()
            .is_err()
    );
    assert_eq!(peer.owner.recovery_reason(), None);
    peer.retire();
}
#[test]
fn valid_closing_skips_pending_outgoing_and_direct_sample_failure_has_no_retry_token() {
    let mut peer = Peer::new();
    peer.owner
        .set_spectrum_state(crate::AudioState::Running, 7)
        .unwrap();
    peer.close_control();
    assert!(
        !peer
            .owner
            .submit_spectrum(&[0.0; 128], 7, Instant::now())
            .unwrap()
    );
    assert!(peer.owner.instance.disconnected_since.is_some());
    assert!(peer.owner.instance.terminal.is_none());
    assert_eq!(peer.owner.recovery_reason(), None);
    peer.retire();
    let mut peer = Peer::new();
    let kernel = crate::audio::monotonic_nanos();
    peer.owner
        .instance
        .priority
        .viewport(
            crate::CefViewId::FIRST,
            cef_ipc::viewport_control(
                crate::CefViewId::FIRST,
                peer.owner.views.open[0].viewport,
                2,
            ),
        )
        .unwrap();
    peer.close_control();
    peer.send(peer.closing(kernel + 2_000_000_000, 3));
    assert!(peer.poll_pending(false).unwrap());
    assert!(peer.owner.instance.terminal.is_none() && peer.owner.instance.priority.pending());
    peer.send(peer.final_record(kernel + 2_000_000_000, 3, true, 9, [1; 3]));
    assert!(
        peer.owner
            .view_mut(crate::CefViewId::FIRST)
            .unwrap()
            .poll_frame()
            .is_err()
    );
    assert_eq!(
        peer.owner.recovery_reason(),
        Some(CefRecoveryReason::TransportDisconnected)
    );
    peer.retire();
}
fn pcm_header() -> Header {
    Header {
        kind: crate::cef_ipc::Kind::Pcm,
        generation: 1,
        sequence: 0,
        nanos: 0,
        width: 48000,
        height: 1,
        payload: 8,
    }
}
#[test]
fn clean_pcm_eof_during_closing_waits_for_final_in_frame_and_audio_poll() {
    for audio in [false, true] {
        let mut peer = Peer::new();
        let writer = peer.pcm_pipe();
        close(Some(writer));
        close(peer.frame.take());
        let kernel = crate::audio::monotonic_nanos();
        peer.send(peer.closing(kernel + 2_000_000_000, 3));
        assert!(peer.poll_pending(audio).unwrap());
        assert!(peer.owner.instance.terminal.is_none());
        assert_eq!(peer.owner.recovery_reason(), None);
        peer.send(peer.final_record(kernel + 2_000_000_000, 3, true, 9, [1; 3]));
        assert!(peer.poll_pending(audio).is_err());
        assert_eq!(
            peer.owner.recovery_reason(),
            Some(CefRecoveryReason::TransportDisconnected)
        );
        peer.retire();
    }
}
#[test]
fn clean_pcm_eof_without_final_cannot_extend_closing_or_bare_delivery() {
    for audio in [false, true] {
        let mut peer = Peer::new();
        let writer = peer.pcm_pipe();
        close(Some(writer));
        peer.time = Instant::now();
        peer.mono = crate::audio::monotonic_nanos();
        peer.send(peer.closing(peer.mono + 2_000_000_000, 3));
        assert!(peer.poll_pending(audio).unwrap());
        assert!(peer.health(2201).is_err());
        assert_eq!(peer.owner.recovery_reason(), None);
        peer.retire();
        let mut peer = Peer::new();
        let writer = peer.pcm_pipe();
        close(Some(writer));
        assert!(peer.poll_pending(audio).unwrap());
        peer.owner.instance.disconnected_since = Some(Instant::now() - Duration::from_millis(201));
        assert!(peer.poll_pending(audio).is_err());
        assert_eq!(peer.owner.recovery_reason(), None);
        peer.retire();
    }
}
#[test]
fn actual_truncated_pcm_header_and_payload_stay_fatal_even_with_buffered_final() {
    for audio in [false, true] {
        for payload in [false, true] {
            for final_queued in [false, true] {
                let mut peer = Peer::new();
                let mut writer = peer.pcm_pipe();
                let header = pcm_header().encode();
                if payload {
                    writer.write_all(&header).unwrap();
                    writer.write_all(&[0; 4]).unwrap();
                } else {
                    writer.write_all(&header[..31]).unwrap();
                }
                close(Some(writer));
                let kernel = crate::audio::monotonic_nanos();
                peer.send(peer.closing(kernel + 2_000_000_000, 3));
                if final_queued {
                    peer.send(peer.final_record(kernel + 2_000_000_000, 3, true, 9, [1; 3]));
                }
                let polled = peer.poll_pending(audio);
                assert!(
                    polled.is_err(),
                    "{audio} {payload} {final_queued}: {polled:?}"
                );
                assert_eq!(peer.owner.recovery_reason(), None);
                assert!(peer.owner.instance.terminal.is_some());
                peer.retire();
            }
        }
    }
}
#[test]
fn final_defers_non_eof_partial_pcm_then_accepts_completed_valid_packet() {
    for audio in [false, true] {
        let mut peer = Peer::new();
        let mut writer = peer.pcm_pipe();
        let header = pcm_header().encode();
        writer.write_all(&header[..31]).unwrap();
        peer.send(peer.final_record(0, 7, false, 0, [1; 3]));
        assert!(peer.poll_pending(audio).unwrap());
        assert_eq!(peer.owner.instance.pcm_header_bytes.len(), 31);
        assert!(peer.owner.instance.terminal.is_none());
        assert_eq!(peer.owner.recovery_reason(), None);
        writer.write_all(&header[31..]).unwrap();
        writer.write_all(&[0; 8]).unwrap();
        close(Some(writer));
        assert!(peer.poll_pending(audio).is_err());
        assert_eq!(peer.owner.instance.pcm_received_frames, 1);
        assert_eq!(
            peer.owner.recovery_reason(),
            Some(CefRecoveryReason::TransportDisconnected)
        );
        peer.retire();
    }
    // A valid Final cannot wait forever for a non-EOF fragment, either.
    let mut peer = Peer::new();
    let mut writer = peer.pcm_pipe();
    writer.write_all(&pcm_header().encode()[..31]).unwrap();
    peer.send(peer.final_record(0, 7, false, 0, [1; 3]));
    assert!(peer.poll_pending(true).unwrap());
    peer.owner.instance.disconnected_since = Some(peer.time);
    assert!(peer.health(201).is_err());
    assert_eq!(peer.owner.recovery_reason(), None);
    close(Some(writer));
    peer.retire();
}
// Prime through the actual parser, not an inconsistent counter-only fixture.
// Nonblocking writes of at most576 queued bytes are drained between chunks.
fn fill_actual_pcm_fifo(peer: &mut Peer, writer: &mut UnixStream) {
    writer.set_nonblocking(true).unwrap();
    for sequence in 0..3 {
        let mut header = pcm_header();
        header.height = 3200;
        header.payload = header.height * 8;
        header.sequence = sequence;
        header.nanos = crate::audio::pcm_nanos(sequence * 3200).unwrap();
        writer.write_all(&header.encode()).unwrap();
        for _ in 0..50 {
            writer.write_all(&[0; 512]).unwrap();
            assert!(peer.owner.instance.drain_pcm(&peer.owner.views).unwrap());
        }
    }
    assert_eq!(peer.owner.instance.pcm_generation, 1);
    assert_eq!(peer.owner.instance.pcm_frames, 9600);
    assert_eq!(peer.owner.instance.pcm_received_frames, 9600);
    assert_eq!(peer.owner.instance.pcm_packet_sequence, 3);
    assert_eq!(peer.owner.instance.pcm.len(), 3);
    assert!(peer.owner.instance.pcm_header.is_none());
    assert!(peer.owner.instance.pcm_header_bytes.is_empty());
    assert!(peer.owner.instance.pcm_payload.is_empty());
    assert!(peer.owner.instance.terminal.is_none());
    assert_eq!(peer.owner.recovery_reason(), None);
}
#[test]
fn final_does_not_hide_pcm_sequence_failure() {
    for audio in [false, true] {
        let mut peer = Peer::new();
        let mut writer = peer.pcm_pipe();
        let mut header = pcm_header();
        header.sequence = 1;
        writer.write_all(&header.encode()).unwrap();
        writer.write_all(&[0; 8]).unwrap();
        close(Some(writer));
        peer.send(peer.final_record(0, 7, false, 0, [1; 3]));
        let error = peer.poll_pending(audio).unwrap_err();
        assert!(
            matches!(
                error,
                WebError::Limit("CEF PCM packet sequence discontinuity")
            ),
            "{error:?}"
        );
        assert_eq!(peer.owner.recovery_reason(), None);
        assert!(peer.owner.instance.terminal.is_some());
        peer.retire();
    }
}

/// A host that did not take the sound for 200 ms keeps its browser: the backlog is
/// dropped, and the next chunk is the live one, at its own time.
#[test]
fn sound_the_host_fell_behind_is_dropped_and_goes_on_live() {
    let mut peer = Peer::new();
    let mut writer = peer.pcm_pipe();
    fill_actual_pcm_fifo(&mut peer, &mut writer);
    let before = peer.owner.poll_audio().unwrap().expect("queued sound");
    assert_eq!(before.timestamp, Duration::ZERO);
    let mut header = pcm_header();
    header.height = 481;
    header.payload = header.height * 8;
    header.sequence = 3;
    header.nanos = crate::audio::pcm_nanos(9600).unwrap();
    writer.write_all(&header.encode()).unwrap();
    writer.write_all(&[0; 481 * 8]).unwrap();
    let live = peer.owner.poll_audio().unwrap().expect("live sound");
    assert_eq!(
        (live.generation, live.sequence, live.timestamp),
        (1, before.sequence + 1, Duration::from_millis(200)),
        "the jump of the timestamp shows the loss"
    );
    assert_eq!(peer.owner.instance.pcm_frames, 1);
    assert_eq!(peer.owner.instance.pcm.len(), 1);
    assert!(peer.owner.instance.terminal.is_none());
    close(Some(writer));
    peer.retire();
}

#[test]
fn actual_new_pcm_generation_resets_full_fifo_before_approved_final() {
    for audio in [false, true] {
        let mut peer = Peer::new();
        let mut writer = peer.pcm_pipe();
        fill_actual_pcm_fifo(&mut peer, &mut writer);
        let mut header = pcm_header();
        header.generation = 2;
        writer.write_all(&header.encode()).unwrap();
        writer.write_all(&[0; 8]).unwrap();
        assert!(peer.owner.instance.drain_pcm(&peer.owner.views).unwrap());
        assert_eq!(peer.owner.instance.pcm_generation, 2);
        assert_eq!(peer.owner.instance.pcm_frames, 1);
        assert_eq!(peer.owner.instance.pcm_received_frames, 1);
        assert_eq!(peer.owner.instance.pcm_packet_sequence, 1);
        assert_eq!(peer.owner.instance.pcm.len(), 1);
        assert_eq!(
            peer.owner.instance.pcm.front().unwrap().header.generation,
            2
        );
        assert!(peer.owner.instance.terminal.is_none());
        assert_eq!(peer.owner.recovery_reason(), None);
        close(Some(writer));
        peer.send(peer.final_record(0, 7, false, 0, [1; 3]));
        assert!(peer.poll_pending(audio).is_err());
        assert_eq!(
            peer.owner.recovery_reason(),
            Some(CefRecoveryReason::TransportDisconnected)
        );
        peer.retire();
    }
}

#[test]
fn final_pcm_budget_cannot_hide_truncation_after_sixteen_complete_packets() {
    for audio in [false, true] {
        let mut peer = Peer::new();
        let mut writer = peer.pcm_pipe();
        for sequence in 0..16 {
            let mut header = pcm_header();
            header.sequence = sequence;
            header.nanos = crate::audio::pcm_nanos(sequence).unwrap();
            writer.write_all(&header.encode()).unwrap();
            writer.write_all(&[0; 8]).unwrap();
        }
        writer.write_all(&pcm_header().encode()[..31]).unwrap();
        close(Some(writer));
        peer.send(peer.final_record(0, 7, false, 0, [1; 3]));
        assert!(peer.poll_pending(audio).is_err());
        assert_eq!(peer.owner.instance.pcm_received_frames, 16);
        assert_eq!(peer.owner.recovery_reason(), None);
        peer.retire();
    }
}

#[test]
fn deferred_final_rejects_late_completed_pcm_in_frame_and_audio_poll() {
    for audio in [false, true] {
        for closing in [false, true] {
            let mut peer = Peer::new();
            let mut writer = peer.pcm_pipe();
            let header = pcm_header().encode();
            writer.write_all(&header[..31]).unwrap();
            let kernel = crate::audio::monotonic_nanos();
            // Near-expired ORIGINAL producer close deadline: this models an old
            // queued Closing, not a receiver-created replacement two-second grace.
            let deadline = if closing { kernel + 1_000_000 } else { 0 };
            if closing {
                peer.send(peer.closing(deadline, 3));
            }
            peer.send(peer.final_record(deadline, if closing { 3 } else { 7 }, false, 0, [1; 3]));
            assert!(peer.poll_pending(audio).unwrap());
            assert!(peer.owner.instance.final_pcm_deferred);
            let first_anchor = peer.owner.instance.disconnected_since;
            assert!(first_anchor.is_some());
            assert_eq!(peer.owner.recovery_reason(), None);
            // Exercise the actual public poll entry clocks. Wait past the fixed
            // existing bound, without moving/resetting either observation anchor.
            // This CPU test deadline is not a production readiness sleep/heuristic.
            let observed = crate::audio::monotonic_nanos();
            let expired = deadline.max(observed) + 201_000_000;
            let wall_limit = Instant::now() + Duration::from_secs(2);
            loop {
                let now = crate::audio::monotonic_nanos();
                if now >= expired {
                    break;
                }
                assert!(Instant::now() < wall_limit, "bounded owned CPU wait");
                std::thread::sleep(
                    Duration::from_nanos(expired - now).min(Duration::from_millis(10)),
                );
            }
            writer.write_all(&header[31..]).unwrap();
            writer.write_all(&[0; 8]).unwrap();
            close(Some(writer));
            assert!(
                peer.poll_pending(audio).is_err(),
                "late completion cannot renew {audio}/{closing}"
            );
            assert_eq!(
                peer.owner.instance.disconnected_since, first_anchor,
                "earliest anchor never reset"
            );
            assert_eq!(peer.owner.recovery_reason(), None);
            assert_eq!(
                peer.owner.instance.pcm_received_frames, 0,
                "expired continuation fails before late parser work"
            );
            assert!(peer.owner.instance.terminal.is_some());
            peer.retire();
        }
    }
}
/// A property or activity status names the view it answers; a number the host
/// never gave out is a protocol violation, not an answer for the only view.
#[test]
fn status_for_an_unknown_view_is_rejected() {
    for kind in [cef_ipc::Kind::Properties, cef_ipc::Kind::Activity] {
        let mut peer = Peer::new();
        let foreign = peer.owner.views.open[0].id.next().unwrap();
        peer.send(view_status(kind(foreign)));
        let health = peer.health(0);
        assert!(
            matches!(
                health,
                Err(WebError::Limit("CEF status for an unknown view"))
            ),
            "{health:?}"
        );
        assert_eq!(peer.owner.recovery_reason(), None);
        peer.retire();
    }
}

fn second_view() -> crate::CefViewId {
    crate::CefViewId::FIRST.next().unwrap()
}
fn small_viewport() -> CefViewport {
    CefViewport::new([256, 160], 180).unwrap()
}
fn view_status(kind: cef_ipc::Kind) -> Header {
    match kind {
        cef_ipc::Kind::ViewClosed(view) => cef_ipc::view_closed_status(view),
        _ => Header {
            kind,
            generation: 1,
            sequence: 1,
            nanos: if matches!(kind, cef_ipc::Kind::Properties(_)) {
                1
            } else {
                0
            },
            width: 0,
            height: 0,
            payload: 0,
        },
    }
}
/// The answer to the `serial`th activity request of `view`.
fn activity_reply(view: crate::CefViewId, serial: u64, paused: bool, pcm_epoch: u64) -> Header {
    Header {
        kind: crate::cef_ipc::Kind::Activity(view),
        generation: pcm_epoch,
        sequence: serial,
        nanos: 0,
        width: 0,
        height: u32::from(paused),
        payload: 0,
    }
}
/// A plain directory with a group `g` in it whose limit and usage files stand in
/// for a contained browser scope's.
struct StandInScope(PathBuf);
impl StandInScope {
    fn file(&self, name: &str) -> PathBuf {
        self.0.join("g").join(name)
    }
    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.file(name)).unwrap()
    }
    /// Kernel interface files are written without truncation: a value replaces
    /// the whole stand-in file here.
    fn write(&self, name: &str, value: &str) {
        std::fs::write(self.file(name), value).unwrap();
    }
}
impl Drop for StandInScope {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
impl Peer {
    /// A peer whose instance owns a contained scope over a [`StandInScope`],
    /// as every launched instance owns one: views raise and lower its limits.
    fn scoped() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let mut peer = Self::new();
        let scope = StandInScope(std::env::temp_dir().join(format!(
            "wlr-web-peer-scope-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        )));
        std::fs::create_dir_all(scope.file("")).unwrap();
        let one = sandbox::ScopeProfile::SoftwareComposited
            .limits(crate::cef_scope_limits::ViewCount::ONE);
        scope.write("memory.max", &one.memory_max.to_string());
        scope.write("pids.max", &one.pids_max.to_string());
        scope.write("memory.current", "0\n");
        scope.write("pids.current", "0\n");
        peer.owner.instance.owned_scope = Some(sandbox::OwnedScope::Contained(
            crate::cef_contained::Scope::fixture(
                File::open(&scope.0).unwrap(),
                "g",
                (counters(b"oom 0\noom_kill 0\n"), counters(b"max 0\n")),
            ),
        ));
        peer.scope = Some(scope);
        peer
    }
    /// The limits written to the stand-in scope.
    fn scope_limits(&self) -> (String, String) {
        let scope = self.scope.as_ref().unwrap();
        (scope.read("memory.max"), scope.read("pids.max"))
    }
    /// Every control byte the host wrote so far.
    fn written(&mut self) -> Vec<u8> {
        let control = self.control.as_mut().unwrap();
        control.set_nonblocking(true).unwrap();
        let mut output = Vec::new();
        let mut data = [0; 4096];
        loop {
            match control.read(&mut data) {
                Ok(n) if n > 0 => output.extend_from_slice(&data[..n]),
                Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                other => panic!("control read {other:?}"),
            }
        }
        output
    }
    /// Fills the control socket with heartbeats until the kernel refuses more;
    /// returns how many bytes it took.
    fn fill_control(&mut self) -> usize {
        let input = self.owner.instance.input.as_mut().unwrap();
        let mut filled = 0;
        loop {
            match input.write(&cef_ipc::heartbeat()) {
                Ok(count) => filled += count,
                Err(error) if error.kind() == ErrorKind::WouldBlock => return filled,
                Err(error) => panic!("filling control: {error}"),
            }
        }
    }
}
/// Finds the `len` bytes starting with `magic` that name `view`, after `from`.
fn message_at(bytes: &[u8], from: usize, magic: &[u8; 4], view: crate::CefViewId) -> Option<usize> {
    (from..bytes.len().saturating_sub(7)).find(|&at| {
        &bytes[at..at + 4] == magic && bytes[at + 4..at + 8] == view.get().to_le_bytes()
    })
}

/// Under backpressure a new view's `WLVC` and its first `WLVP` wait together;
/// once the helper reads again, creation reaches it first.
#[test]
fn create_view_writes_its_id_before_its_viewport() {
    let mut peer = Peer::scoped();
    let filled = peer.fill_control();
    let created = peer.owner.create_view(small_viewport()).unwrap();
    assert_eq!(created, second_view());
    assert_eq!(
        peer.owner.view_ids().collect::<Vec<_>>(),
        [crate::CefViewId::FIRST, created]
    );
    let resized = CefViewport::new([320, 200], 120).unwrap();
    peer.owner
        .view_mut(created)
        .unwrap()
        .resize_viewport(resized)
        .unwrap();
    assert!(peer.owner.instance.priority.pending());
    let mut written = peer.written();
    assert_eq!(written.len(), filled, "nothing beyond the backlog yet");
    peer.health(0).unwrap();
    written.extend(peer.written());
    let create = message_at(&written, filled, b"WLVC", created).expect("WLVC sent");
    let viewport = message_at(&written, filled, b"WLVP", created).expect("WLVP sent");
    assert_eq!(
        create, filled,
        "creation is the first control after the backlog"
    );
    assert!(create < viewport);
    let decoded = cef_ipc::CreateView::decode(&written[create..])
        .unwrap()
        .unwrap();
    assert_eq!(decoded.view, created);
    assert_eq!(decoded.viewport, small_viewport());
    assert_eq!(
        decoded.generation,
        peer.owner.views.open[1].generation - 1,
        "the resize advanced the generation WLVC started from"
    );
    assert!(decoded.startup_deadline > Duration::ZERO);
    assert_eq!(
        peer.owner.view(created).unwrap().generation(),
        decoded.generation + 1
    );
    peer.retire();
}

/// The scope's limits are raised for a new view before its `WLVC` is queued;
/// after the view closed they drop back only once usage is under them, and a
/// pending lower is checked at most once a second.
#[test]
fn view_limits_rise_before_creation_and_drop_under_usage_after_close() {
    let mut peer = Peer::scoped();
    let (one, two) = (
        ("1073741824".to_owned(), "192".to_owned()),
        ("1879048192".to_owned(), "256".to_owned()),
    );
    assert_eq!(peer.scope_limits(), one);
    let created = peer.owner.create_view(small_viewport()).unwrap();
    assert_eq!(peer.scope_limits(), two);
    let written = peer.written();
    assert!(message_at(&written, 0, b"WLVC", created).is_some());
    peer.owner.close_view(created).unwrap();
    assert_eq!(peer.scope_limits(), two, "closing writes nothing");
    let scope = peer.scope.as_ref().unwrap();
    scope.write("memory.current", "1073741825\n");
    scope.write("pids.current", "100\n");
    peer.health(0).unwrap();
    assert_eq!(
        peer.scope_limits(),
        ("1879048192".to_owned(), "192".to_owned()),
        "tasks drop under their usage, memory stays above it"
    );
    let scope = peer.scope.as_ref().unwrap();
    scope.write("memory.current", "1073741824\n");
    peer.health(999).unwrap();
    assert_eq!(peer.scope_limits().0, "1879048192", "checked once a second");
    peer.health(1000).unwrap();
    assert_eq!(peer.scope_limits(), one);
    peer.retire();
}

/// A raise that cannot be written refuses the view before the helper learns
/// of it; a lower that cannot be read fails the instance.
#[test]
fn scope_limit_failures_refuse_the_view_or_fail_the_instance() {
    let mut peer = Peer::scoped();
    let before = peer.owner.views.ids.clone();
    let scope = peer.scope.as_ref().unwrap();
    std::fs::remove_file(scope.file("memory.max")).unwrap();
    assert!(matches!(
        peer.owner.create_view(small_viewport()),
        Err(WebError::Io(_) | WebError::IsolationUnavailable(_))
    ));
    assert_eq!(peer.owner.views.ids, before);
    assert!(!peer.owner.instance.priority.pending());
    assert!(peer.written().is_empty());
    // The failed raise may have reached the kernel in part: the pending lower
    // writes the limits of the open view again.
    let scope = peer.scope.as_ref().unwrap();
    scope.write("memory.max", "1879048192");
    scope.write("pids.max", "256");
    peer.health(0).unwrap();
    assert_eq!(
        peer.scope_limits(),
        ("1073741824".to_owned(), "192".to_owned())
    );
    let created = peer.owner.create_view(small_viewport()).unwrap();
    peer.owner.close_view(created).unwrap();
    std::fs::remove_file(peer.scope.as_ref().unwrap().file("pids.current")).unwrap();
    assert!(matches!(
        peer.health(1000),
        Err(WebError::IsolationUnavailable(reason)) if reason.contains("browser scope limits")
    ));
    peer.retire();
}

/// A stand-in user manager for a systemd scope: a `systemctl` script in a
/// fresh directory that appends each call to `calls` and refuses to change a
/// unit, as the user manager does, until `registered` exists.
struct StandInUserManager(PathBuf);
impl StandInUserManager {
    fn new() -> Self {
        use std::os::unix::fs::PermissionsExt;
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let directory = std::env::temp_dir().join(format!(
            "wlr-web-user-manager-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let script = directory.join("systemctl");
        let quoted = directory.display();
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\n\
                 echo \"$*\" >> '{quoted}/calls'\n\
                 [ -e '{quoted}/registered' ] && exit 0\n\
                 echo \"Failed to set unit properties on $4: Unit $4 not found.\" >&2\n\
                 exit 1\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        Self(directory)
    }
    /// `systemd-run` has started the unit.
    fn register(&self) {
        std::fs::write(self.0.join("registered"), "").unwrap();
    }
    /// The `set-property` calls so far, one argument line each.
    fn limit_writes(&self) -> Vec<String> {
        std::fs::read_to_string(self.0.join("calls"))
            .unwrap_or_default()
            .lines()
            .filter(|line| line.contains("set-property"))
            .map(str::to_owned)
            .collect()
    }
}
impl Drop for StandInUserManager {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A view created right after a systemd launch, before `systemd-run` started
/// the scope, writes no limit into a unit the user manager does not know yet:
/// it fails without a write, leaves the applied limits as they were, and once
/// the start finished the next view raises them.
#[test]
fn create_view_writes_systemd_scope_limits_only_after_the_scope_started() {
    const UNIT: &str = "wlr-web-00000000000000000000000000000000.scope";
    let manager = StandInUserManager::new();
    let mut peer = Peer::new();
    let mut tools = crate::cef_tools::CefTools::unexecuted();
    tools.systemctl = crate::cef_tools::ScopeTool::Resolved(manager.0.join("systemctl"));
    peer.owner.instance.rooted = Some(Rooted {
        recipe: LaunchRecipe {
            instance: peer.owner.instance.id,
            config: CefConfig {
                helper: PathBuf::from("not-executed"),
                runtime: PathBuf::from("not-loaded"),
                lifetime: CefLifetime::Continuous,
                timezone: "UTC".into(),
                local_audio: false,
                contained_service: false,
                contained_parent: None,
                frame_rate: 30,
                properties: None,
                hardware: None,
                gpu_frames: GpuFrameConfig::default(),
                tools,
                injected_fault: None,
            },
            root: Arc::new(File::open("/dev/null").unwrap()),
            entry: "index.html".into(),
            pointer_ordinal: 0,
        },
        scope: Some(UNIT.into()),
    });
    // The bootstrap has not run yet: the write end of the notice is open here.
    let (notice, notifier) = std::io::pipe().unwrap();
    let mut closed = notice.try_clone().unwrap();
    peer.owner.instance.owned_scope = Some(sandbox::OwnedScope::Systemd(
        sandbox::SystemdStart::new(File::from(OwnedFd::from(notice)), Duration::ZERO),
    ));
    let before = peer.owner.views.ids.clone();

    let error = peer
        .owner
        .create_view(small_viewport())
        .expect_err("the scope has not started");
    assert!(
        matches!(&error, WebError::IsolationUnavailable(reason) if reason.contains("start timed out")),
        "{error:?}"
    );
    assert_eq!(manager.limit_writes(), Vec::<String>::new());
    assert_eq!(peer.owner.views.ids, before);
    assert!(peer.written().is_empty());

    manager.register();
    drop(notifier);
    // A child that another test spawned holds a copy of the write end until it
    // executes its program: wait for the end of file, not for some time.
    assert_eq!(closed.read(&mut [0]).unwrap(), 0);
    let created = peer.owner.create_view(small_viewport()).unwrap();
    assert_eq!(created, second_view());
    assert_eq!(
        manager.limit_writes(),
        [format!(
            "--user set-property --runtime {UNIT} MemoryMax=1879048192 TasksMax=256"
        )]
    );
    peer.retire();
}

/// Open and closing views hold places: a closed view's place is free only after
/// the helper reports its browser gone, and a refusal writes nothing.
#[test]
fn create_view_beyond_max_views_is_refused_without_writing() {
    let mut peer = Peer::scoped();
    let mut created = Vec::new();
    for _ in 1..cef_ipc::MAX_VIEWS {
        created.push(peer.owner.create_view(small_viewport()).unwrap());
    }
    assert_eq!(peer.owner.view_ids().count(), cef_ipc::MAX_VIEWS);
    peer.written();
    let refused = |peer: &mut Peer| {
        let before = peer.owner.views.ids.clone();
        assert!(matches!(
            peer.owner.create_view(small_viewport()),
            Err(WebError::Limit("browser view limit reached"))
        ));
        assert_eq!(peer.owner.views.ids, before);
        assert!(!peer.owner.instance.priority.pending());
        assert!(peer.written().is_empty());
    };
    refused(&mut peer);
    let closed = created[0];
    peer.owner.close_view(closed).unwrap();
    assert!(peer.owner.view(closed).is_none());
    assert_eq!(peer.owner.view_ids().count(), cef_ipc::MAX_VIEWS - 1);
    peer.written();
    refused(&mut peer);
    peer.send(view_status(cef_ipc::Kind::ViewClosed(closed)));
    peer.health(0).unwrap();
    assert_eq!(
        peer.owner.views.ids.state(closed),
        cef_ipc::ViewState::Closed
    );
    let next = peer.owner.create_view(small_viewport()).unwrap();
    assert_eq!(
        next.get(),
        cef_ipc::MAX_VIEWS as u32 + 1,
        "numbers are not reused"
    );
    peer.retire();
}

#[test]
fn close_of_the_last_view_is_refused() {
    let mut peer = Peer::scoped();
    assert!(matches!(
        peer.owner.close_view(crate::CefViewId::FIRST),
        Err(WebError::Limit("the last view closes with its instance"))
    ));
    assert!(matches!(
        peer.owner.close_view(second_view()),
        Err(WebError::Limit("unknown CEF view"))
    ));
    let created = peer.owner.create_view(small_viewport()).unwrap();
    peer.owner.close_view(created).unwrap();
    assert!(matches!(
        peer.owner.close_view(created),
        Err(WebError::Limit("unknown CEF view"))
    ));
    assert!(matches!(
        peer.owner.close_view(crate::CefViewId::FIRST),
        Err(WebError::Limit("the last view closes with its instance"))
    ));
    assert_eq!(
        peer.owner.view_ids().collect::<Vec<_>>(),
        [crate::CefViewId::FIRST]
    );
    assert!(peer.owner.instance.terminal.is_none());
    peer.retire();
}

/// A view closed with its controls still queued sends neither its viewport nor
/// its activity; its creation and closing still reach the helper in order.
#[test]
fn close_view_drops_its_unsent_controls() {
    let mut peer = Peer::scoped();
    let filled = peer.fill_control();
    let created = peer.owner.create_view(small_viewport()).unwrap();
    let mut view = peer.owner.view_mut(created).unwrap();
    view.resize_viewport(CefViewport::new([320, 200], 120).unwrap())
        .unwrap();
    view.request_browser_activity(crate::CefBrowserActivity::Paused)
        .unwrap();
    peer.owner
        .view_mut(crate::CefViewId::FIRST)
        .unwrap()
        .resize_viewport(CefViewport::new([64, 64], 120).unwrap())
        .unwrap();
    peer.owner.close_view(created).unwrap();
    let mut written = peer.written();
    peer.health(0).unwrap();
    written.extend(peer.written());
    let create = message_at(&written, filled, b"WLVC", created).expect("WLVC sent");
    let close = message_at(&written, filled, b"WLVX", created).expect("WLVX sent");
    assert_eq!(close, create + cef_ipc::CREATE_VIEW_BYTES);
    assert_eq!(
        cef_ipc::closed_view(&written[close..]).unwrap(),
        Some(created)
    );
    assert!(message_at(&written, filled, b"WLVP", created).is_none());
    assert!(message_at(&written, filled, b"WLBA", created).is_none());
    assert!(
        message_at(&written, filled, b"WLVP", crate::CefViewId::FIRST).is_some(),
        "the other view's controls still go"
    );
    assert!(!peer.owner.instance.priority.pending());
    peer.retire();
}

/// A paint the caller holds belongs to the view's frame queue; the view closes
/// only after it came back.
#[test]
fn close_of_a_view_holding_its_paint_is_refused() {
    let mut peer = Peer::scoped();
    let created = peer
        .owner
        .create_view(CefViewport::new([1, 1], 120).unwrap())
        .unwrap();
    let mut sender = crate::cef_frames::OneViewSender {
        channel: crate::cef_frames::PublishChannel::new(peer.frame.take().unwrap()),
        sender: crate::cef_frames::FrameSender::new(created, 0),
    };
    let generation = peer.owner.view(created).unwrap().generation();
    sender
        .begin_view_damage(
            Header {
                kind: crate::cef_ipc::Kind::Frame,
                generation,
                sequence: 1,
                nanos: 0,
                width: 1,
                height: 1,
                payload: 4,
            },
            crate::cef_frames::Pixels::Cpu(vec![0, 0, 0, 255]),
            crate::cef_damage::Damage::Full,
            1,
            0,
            crate::cef_frames::PublicationFlags {
                document_ready: true,
                activation: 0,
            },
        )
        .unwrap();
    let until = Instant::now() + Duration::from_secs(2);
    let paint = loop {
        assert!(Instant::now() < until, "bounded paint delivery");
        sender.tick().unwrap();
        if let CefPoll::Frame(paint) = peer.owner.view_mut(created).unwrap().poll_frame().unwrap() {
            break paint;
        }
    };
    assert!(matches!(
        peer.owner.close_view(created),
        Err(WebError::Limit("return the view's paint before closing it"))
    ));
    assert!(peer.owner.view(created).is_some());
    peer.owner
        .view_mut(created)
        .unwrap()
        .recycle_paint(paint)
        .unwrap();
    peer.owner.close_view(created).unwrap();
    peer.retire();
}

/// Statuses the helper wrote before it learned of a closing are dropped; the
/// closing finishes only by its own report; a view never issued is a fault.
#[test]
fn status_of_a_closed_view_is_dropped_and_of_an_unissued_view_rejected() {
    let mut peer = Peer::scoped();
    let created = peer.owner.create_view(small_viewport()).unwrap();
    peer.owner.close_view(created).unwrap();
    assert_eq!(
        peer.owner.views.ids.state(created),
        cef_ipc::ViewState::Closing
    );
    peer.send(view_status(cef_ipc::Kind::Activity(created)));
    peer.send(view_status(cef_ipc::Kind::Properties(created)));
    peer.health(0).unwrap();
    peer.send(view_status(cef_ipc::Kind::ViewClosed(created)));
    peer.send(view_status(cef_ipc::Kind::Activity(created)));
    peer.health(0).unwrap();
    assert_eq!(
        peer.owner.views.ids.state(created),
        cef_ipc::ViewState::Closed
    );
    assert!(peer.owner.instance.terminal.is_none());
    let unissued = created.next().unwrap();
    peer.send(view_status(cef_ipc::Kind::Activity(unissued)));
    assert!(matches!(
        peer.health(0),
        Err(WebError::Limit("CEF status for an unknown view"))
    ));
    peer.retire();

    // A second report for a view already closed is a protocol violation.
    let mut peer = Peer::scoped();
    let created = peer.owner.create_view(small_viewport()).unwrap();
    peer.owner.close_view(created).unwrap();
    peer.send(view_status(cef_ipc::Kind::ViewClosed(created)));
    peer.send(view_status(cef_ipc::Kind::ViewClosed(created)));
    assert!(peer.health(0).is_err());
    peer.retire();
}

/// Only the launch view is heard: a created view answers activity with PCM
/// epoch 0 and never moves the instance's PCM epoch.
#[test]
fn created_view_reply_with_a_pcm_epoch_is_rejected() {
    let mut peer = Peer::scoped();
    let created = peer.owner.create_view(small_viewport()).unwrap();
    let pcm_generation = peer.owner.instance.pcm_generation;
    peer.owner
        .view_mut(created)
        .unwrap()
        .request_browser_activity(crate::CefBrowserActivity::Paused)
        .unwrap();
    peer.send(activity_reply(created, 1, true, 0));
    peer.health(0).unwrap();
    assert_eq!(
        peer.owner
            .view(created)
            .unwrap()
            .browser_activity()
            .unwrap(),
        crate::CefBrowserActivityStatus::Paused
    );
    assert_eq!(peer.owner.instance.pcm_generation, pcm_generation);
    peer.owner
        .view_mut(created)
        .unwrap()
        .request_browser_activity(crate::CefBrowserActivity::Active)
        .unwrap();
    peer.send(activity_reply(created, 2, false, pcm_generation + 7));
    assert!(matches!(
        peer.health(0),
        Err(WebError::Limit(
            "CEF view that does not sound answered activity with a PCM epoch"
        ))
    ));
    assert_eq!(peer.owner.instance.pcm_generation, pcm_generation);
    peer.retire();
}

/// The PCM the instance holds is the launch view's: pausing a created view
/// leaves it, pausing the launch view clears it.
#[test]
fn pause_of_a_created_view_keeps_the_heard_pcm() {
    let mut peer = Peer::scoped();
    let mut writer = peer.pcm_pipe();
    writer.write_all(&pcm_header().encode()).unwrap();
    writer.write_all(&[0; 8]).unwrap();
    assert!(peer.owner.instance.drain_pcm(&peer.owner.views).unwrap());
    assert_eq!(
        (
            peer.owner.instance.pcm.len(),
            peer.owner.instance.pcm_frames
        ),
        (1, 1)
    );
    let created = peer.owner.create_view(small_viewport()).unwrap();
    peer.owner
        .view_mut(created)
        .unwrap()
        .request_browser_activity(crate::CefBrowserActivity::Paused)
        .unwrap();
    assert_eq!(
        (
            peer.owner.instance.pcm.len(),
            peer.owner.instance.pcm_frames
        ),
        (1, 1),
        "a created view is not heard"
    );
    peer.owner
        .view_mut(crate::CefViewId::FIRST)
        .unwrap()
        .request_browser_activity(crate::CefBrowserActivity::Paused)
        .unwrap();
    assert_eq!(
        (
            peer.owner.instance.pcm.len(),
            peer.owner.instance.pcm_frames
        ),
        (0, 0)
    );
    peer.retire();
}

/// One spectrum reaches every open view: it goes only while some view is
/// active and no active view refuses the capture.
#[test]
fn spectrum_goes_only_while_every_active_view_takes_it() {
    let mut peer = Peer::scoped();
    let created = peer.owner.create_view(small_viewport()).unwrap();
    peer.owner
        .set_spectrum_state(crate::AudioState::Running, 1)
        .unwrap();
    let levels = [0.5; 128];
    let captured = Instant::now();
    // Pausing and resuming the created view sets its floor past the capture.
    for (serial, paused) in [(1, true), (2, false)] {
        let activity = if paused {
            crate::CefBrowserActivity::Paused
        } else {
            crate::CefBrowserActivity::Active
        };
        peer.owner
            .view_mut(created)
            .unwrap()
            .request_browser_activity(activity)
            .unwrap();
        peer.send(activity_reply(created, serial, paused, 0));
        peer.health(0).unwrap();
    }
    assert_eq!(
        peer.owner
            .view(created)
            .unwrap()
            .browser_activity()
            .unwrap(),
        crate::CefBrowserActivityStatus::Active
    );
    peer.written();
    assert!(!peer.owner.submit_spectrum(&levels, 1, captured).unwrap());
    assert!(
        peer.written().is_empty(),
        "a refused spectrum writes nothing"
    );
    peer.owner
        .view_mut(created)
        .unwrap()
        .request_browser_activity(crate::CefBrowserActivity::Paused)
        .unwrap();
    peer.send(activity_reply(created, 3, true, 0));
    peer.health(0).unwrap();
    peer.written();
    assert!(peer.owner.submit_spectrum(&levels, 1, captured).unwrap());
    let written = peer.written();
    assert!(written.windows(4).any(|magic| magic == b"WLAS"));
    peer.owner
        .view_mut(crate::CefViewId::FIRST)
        .unwrap()
        .request_browser_activity(crate::CefBrowserActivity::Paused)
        .unwrap();
    peer.send(activity_reply(crate::CefViewId::FIRST, 1, true, 0));
    peer.health(0).unwrap();
    peer.written();
    assert!(
        !peer
            .owner
            .submit_spectrum(&levels, 1, Instant::now())
            .unwrap(),
        "no active view takes a spectrum"
    );
    assert!(peer.written().is_empty());
    peer.retire();
}

/// A created view starts from the instance's current properties and media
/// snapshot, delivered to it only after its `WLVC`.
#[test]
fn created_view_receives_properties_and_media_after_its_creation() {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let project = std::env::temp_dir().join(format!(
        "wlr-view-properties-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(
        project.join("project.json"),
        br#"{"type":"web","file":"index.html","general":{"properties":{"a":{"type":"bool","value":true}}}}"#,
    )
    .unwrap();
    let snapshot = wlr_content::load_project(&project)
        .unwrap()
        .property_snapshot()
        .unwrap();
    std::fs::remove_dir_all(&project).unwrap();
    let mut peer = Peer::scoped();
    peer.owner.instance.properties = Some(RetainedProperties {
        revision: 1,
        snapshot: Arc::new(
            crate::cef_properties::UserProperties::from_snapshot(&snapshot).unwrap(),
        ),
    });
    let filled = peer.fill_control();
    peer.owner
        .update_media_snapshot(crate::CefMediaSnapshot::default())
        .unwrap();
    let created = peer.owner.create_view(small_viewport()).unwrap();
    let mut written = peer.written();
    for _ in 0..8 {
        peer.health(0).unwrap();
        written.extend(peer.written());
    }
    let create = message_at(&written, filled, b"WLVC", created).expect("WLVC sent");
    let properties = message_at(&written, 0, b"WLPR", created).expect("properties sent");
    let media = message_at(&written, 0, b"WLMD", created).expect("media sent");
    assert!(
        create < properties && create < media,
        "{create} {properties} {media}"
    );
    assert_eq!(
        cef_ipc::CreateView::decode(&written[create..])
            .unwrap()
            .unwrap()
            .properties,
        1,
        "the page starts from the current revision"
    );
    peer.retire();
}

/// A renderer that ended, of an open view, of one the host is closing or of one
/// already closed, turns the helper's clean exit into recovery for that reason; any other exit
/// keeps its own classification.
#[test]
fn renderer_terminated_status_recovers_with_its_reason() {
    let terminated =
        |view| cef_ipc::renderer_terminated_status(view, cef_ipc::RendererTermination::Killed);
    for state in [
        cef_ipc::ViewState::Open,
        cef_ipc::ViewState::Closing,
        cef_ipc::ViewState::Closed,
    ] {
        let mut peer = Peer::scoped();
        let view = if state == cef_ipc::ViewState::Open {
            crate::CefViewId::FIRST
        } else {
            let created = peer.owner.create_view(small_viewport()).unwrap();
            peer.owner.close_view(created).unwrap();
            if state == cef_ipc::ViewState::Closed {
                peer.send(cef_ipc::view_closed_status(created));
                peer.health(0).unwrap();
            }
            created
        };
        assert_eq!(peer.owner.views.ids.state(view), state);
        peer.send(terminated(view));
        peer.health(0).unwrap();
        assert_eq!(peer.owner.recovery_reason(), None, "the helper still stops");
        peer.send(peer.final_record(0, 7, false, 0, [1; 3]));
        let health = peer.health(0);
        assert!(
            matches!(&health, Err(WebError::Browser(message))
                if message.contains(&format!("renderer of view {} was killed", view.get()))),
            "{health:?}"
        );
        assert_eq!(
            peer.owner.recovery_reason(),
            Some(CefRecoveryReason::RendererTerminated),
            "{state:?} view"
        );
        peer.retire();
    }

    let mut peer = Peer::scoped();
    peer.send(terminated(crate::CefViewId::FIRST));
    peer.health(0).unwrap();
    peer.send(peer.final_record(0, 7, false, 139, [1; 3]));
    assert!(peer.health(0).is_err());
    assert_eq!(
        peer.owner.recovery_reason(),
        Some(CefRecoveryReason::ProcessExited),
        "a crashed helper stays a crashed helper"
    );
    peer.retire();

    let mut peer = Peer::scoped();
    peer.send(terminated(crate::CefViewId::FIRST));
    peer.send(terminated(crate::CefViewId::FIRST));
    assert!(matches!(
        peer.health(0),
        Err(WebError::Limit("unexpected CEF renderer termination"))
    ));
    assert_eq!(
        peer.owner.recovery_reason(),
        None,
        "the helper reports once"
    );
    peer.retire();
    let mut peer = Peer::scoped();
    peer.send(peer.final_record(0, 7, false, 0, [1; 3]));
    peer.send(terminated(crate::CefViewId::FIRST));
    assert!(matches!(
        peer.health(0),
        Err(WebError::Limit("unexpected CEF renderer termination"))
    ));
    assert_eq!(peer.owner.recovery_reason(), None, "nothing follows Final");
    peer.retire();
}

/// A page that drops its own WebGL context reports it too: only one lost around the
/// end of the GPU process broke the wallpaper.
#[test]
fn graphics_lost_with_the_gpu_process_breaks_the_page_and_alone_does_not() {
    let mut peer = Peer::new();
    peer.send(cef_ipc::graphics_lost_status(crate::CefViewId::FIRST));
    peer.health(0).unwrap();
    assert!(!peer.owner.page_graphics_lost());
    let lost = peer.time;
    peer.owner.instance.gpu_replaced_at = lost.checked_sub(Duration::from_secs(31));
    assert!(
        !peer.owner.page_graphics_lost(),
        "an old end is another matter"
    );
    peer.owner.instance.gpu_replaced_at = Some(lost + Duration::from_secs(1));
    assert!(peer.owner.page_graphics_lost(), "the pipes keep no order");
    assert_eq!(
        peer.owner.recovery_reason(),
        None,
        "the browser itself lives"
    );
    peer.retire();
}

/// The number of a GPU process tells the end of the one before it; a restart the host
/// asked for is the same event.
#[test]
fn another_gpu_process_means_the_end_of_the_last_one() {
    let mut peer = Peer::new();
    peer.send(cef_ipc::gpu_launched_status(1));
    peer.health(0).unwrap();
    assert_eq!(peer.owner.instance.gpu_replaced_at, None, "the first one");
    peer.send(cef_ipc::graphics_lost_status(crate::CefViewId::FIRST));
    peer.owner.instance.gpu_restart_asked = true;
    // Two launches between two turns of the helper are told as the later one.
    peer.send(cef_ipc::gpu_launched_status(3));
    peer.health(0).unwrap();
    assert!(!peer.owner.instance.gpu_restart_asked, "it was this one");
    assert_eq!(peer.owner.instance.gpu_launches, 3);
    assert!(peer.owner.page_graphics_lost());
    peer.send(cef_ipc::gpu_launched_status(3));
    assert!(peer.health(0).is_err(), "a number never comes twice");
    peer.retire();
}

/// A renderer termination for a number never issued, or from an instance whose
/// scope is not verified, is a protocol violation, never recovery.
#[test]
fn renderer_terminated_status_of_an_unissued_view_is_rejected() {
    let mut peer = Peer::scoped();
    peer.send(cef_ipc::renderer_terminated_status(
        second_view(),
        cef_ipc::RendererTermination::Crashed,
    ));
    let health = peer.health(0);
    assert!(
        matches!(
            health,
            Err(WebError::Limit("CEF status for an unknown view"))
        ),
        "{health:?}"
    );
    assert_eq!(peer.owner.recovery_reason(), None);
    peer.retire();

    let mut peer = Peer::scoped();
    peer.owner.instance.caps_verified = false;
    peer.send(cef_ipc::renderer_terminated_status(
        crate::CefViewId::FIRST,
        cef_ipc::RendererTermination::Crashed,
    ));
    let health = peer.health(0);
    assert!(
        matches!(health, Err(WebError::Limit("invalid CEF status channel"))),
        "{health:?}"
    );
    assert_eq!(peer.owner.recovery_reason(), None);
    peer.retire();
}

/// One stereo PCM frame of epoch `generation`, numbered `sequence` within it.
fn pcm_frame(writer: &mut UnixStream, generation: u64, sequence: u64, sample: f32) {
    let header = Header {
        generation,
        sequence,
        nanos: crate::audio::pcm_nanos(sequence).unwrap(),
        ..pcm_header()
    };
    writer.write_all(&header.encode()).unwrap();
    for _ in 0..2 {
        writer.write_all(&sample.to_le_bytes()).unwrap();
    }
}

/// Closing the heard view first hands the sound to the open view numbered
/// lowest, then closes; the next close of the view just selected moves it on
/// before its own confirmation arrives. A view that is not heard, or an instance
/// without local audio, closes without `WLSV`.
#[test]
fn close_of_the_sounding_view_moves_sound_before_closing() {
    let mut peer = Peer::scoped();
    let _pcm = peer.pcm_pipe();
    let first = crate::CefViewId::FIRST;
    let second = peer.owner.create_view(small_viewport()).unwrap();
    let third = peer.owner.create_view(small_viewport()).unwrap();
    let fourth = peer.owner.create_view(small_viewport()).unwrap();
    peer.written();
    peer.owner.close_view(third).unwrap();
    let written = peer.written();
    assert!(message_at(&written, 0, b"WLVX", third).is_some());
    assert!(
        !written.windows(4).any(|magic| magic == b"WLSV"),
        "a view that is not heard closes without moving the sound"
    );
    peer.owner.close_view(first).unwrap();
    let written = peer.written();
    let sound = message_at(&written, 0, b"WLSV", second).expect("WLSV 2 sent");
    let close = message_at(&written, 0, b"WLVX", first).expect("WLVX 1 sent");
    assert_eq!(
        sound + cef_ipc::SOUND_VIEW_BYTES,
        close,
        "WLSV 2 before WLVX 1"
    );
    assert_eq!(
        cef_ipc::sounding_view(&written[sound..]).unwrap(),
        Some(second)
    );
    peer.owner.close_view(second).unwrap();
    let written = peer.written();
    let sound = message_at(&written, 0, b"WLSV", fourth).expect("WLSV 4 sent");
    let close = message_at(&written, 0, b"WLVX", second).expect("WLVX 2 sent");
    assert_eq!(sound + cef_ipc::SOUND_VIEW_BYTES, close);
    assert_eq!(peer.owner.views.sound.selected(), fourth);
    assert_eq!(
        peer.owner.views.sound.confirmed, first,
        "only the helper's status moves what is heard"
    );
    peer.retire();

    let mut silent = Peer::scoped();
    let second = silent.owner.create_view(small_viewport()).unwrap();
    silent.written();
    silent.owner.close_view(first).unwrap();
    let written = silent.written();
    assert!(message_at(&written, 0, b"WLVX", first).is_some());
    assert!(
        !written.windows(4).any(|magic| magic == b"WLSV"),
        "no sound to move without local audio"
    );
    assert_eq!(silent.owner.views.sound.selected(), first);
    assert!(silent.owner.view(second).is_some());
    silent.retire();
}

/// The status that the selected view sounds starts its epoch: its PCM passes the
/// gate while it is active, whatever the formerly heard view does, and the former
/// view's activity reply may no longer carry an epoch.
#[test]
fn sound_moved_status_switches_the_pcm_gate_and_epoch() {
    let mut peer = Peer::scoped();
    let mut writer = peer.pcm_pipe();
    let first = crate::CefViewId::FIRST;
    let second = peer.owner.create_view(small_viewport()).unwrap();
    // A selection without a close, as a later consumer of `WLSV` sends it.
    peer.owner.views.sound.select(second);
    // The pipes are independent: the new epoch's PCM may be read before the
    // status that names its view, and waits for it.
    pcm_frame(&mut writer, 2, 0, 0.5);
    assert!(peer.owner.poll_audio().unwrap().is_none());
    peer.send(cef_ipc::sound_moved_status(second, 2));
    peer.health(0).unwrap();
    assert_eq!(peer.owner.views.sound.confirmed, second);
    assert_eq!(peer.owner.instance.pcm_generation, 2);
    peer.owner
        .view_mut(first)
        .unwrap()
        .request_browser_activity(crate::CefBrowserActivity::Paused)
        .unwrap();
    let pcm = peer
        .owner
        .poll_audio()
        .unwrap()
        .expect("the heard view's PCM");
    assert_eq!(
        (pcm.generation, pcm.timestamp, pcm.samples.as_slice()),
        (2, Duration::ZERO, &[0.5, 0.5][..]),
        "the epoch starts whole"
    );
    pcm_frame(&mut writer, 2, 1, 0.25);
    peer.owner
        .view_mut(second)
        .unwrap()
        .request_browser_activity(crate::CefBrowserActivity::Paused)
        .unwrap();
    assert!(
        peer.owner.poll_audio().unwrap().is_none(),
        "the heard view's pause closes the gate"
    );
    peer.send(activity_reply(first, 1, true, 3));
    assert!(matches!(
        peer.health(0),
        Err(WebError::Limit(
            "CEF view that does not sound answered activity with a PCM epoch"
        ))
    ));
    peer.retire();
}

/// The helper confirms `WLSV`s in the order they were sent, a closing view's
/// included; a status for a view the host did not select, or without local
/// audio, fails the instance.
#[test]
fn sound_moved_status_for_an_unselected_view_is_rejected() {
    let mut silent = Peer::scoped();
    let second = silent.owner.create_view(small_viewport()).unwrap();
    silent.send(cef_ipc::sound_moved_status(second, 2));
    assert!(matches!(
        silent.health(0),
        Err(WebError::Limit("CEF sound moved without local audio"))
    ));
    silent.retire();

    let mut peer = Peer::scoped();
    let _pcm = peer.pcm_pipe();
    let second = peer.owner.create_view(small_viewport()).unwrap();
    let third = peer.owner.create_view(small_viewport()).unwrap();
    peer.owner.close_view(crate::CefViewId::FIRST).unwrap();
    peer.owner.close_view(second).unwrap();
    peer.send(cef_ipc::sound_moved_status(second, 2));
    peer.send(cef_ipc::sound_moved_status(third, 3));
    peer.health(0).unwrap();
    assert_eq!(peer.owner.views.sound.confirmed, third);
    assert_eq!(peer.owner.instance.pcm_generation, 3);
    peer.send(cef_ipc::sound_moved_status(third, 4));
    assert!(matches!(
        peer.health(0),
        Err(WebError::Limit(
            "CEF sound moved to a view the host did not select"
        ))
    ));
    peer.retire();

    let mut peer = Peer::scoped();
    let _pcm = peer.pcm_pipe();
    let second = peer.owner.create_view(small_viewport()).unwrap();
    peer.send(cef_ipc::sound_moved_status(second, 2));
    assert!(matches!(
        peer.health(0),
        Err(WebError::Limit(
            "CEF sound moved to a view the host did not select"
        ))
    ));
    peer.retire();
}

/// The selected view is the one of the last `WLSV` sent, else the confirmed one.
#[test]
fn selected_sound_view_is_the_last_sent_else_the_confirmed() {
    let first = crate::CefViewId::FIRST;
    let second = second_view();
    let third = second.next().unwrap();
    let mut sound = Sound::launched();
    assert_eq!(sound.selected(), first);
    sound.select(second);
    sound.select(third);
    assert_eq!((sound.selected(), sound.confirmed), (third, first));
    sound.confirm(second).unwrap();
    assert_eq!((sound.selected(), sound.confirmed), (third, second));
    sound.confirm(third).unwrap();
    assert_eq!((sound.selected(), sound.confirmed), (third, third));
}

/// A new epoch's PCM waits for its sound move only while statuses can still
/// come: after the helper's Final it drains, and a recoverable end stays one.
#[test]
fn unconfirmed_sound_move_releases_pcm_once_final_is_observed() {
    let mut peer = Peer::scoped();
    let mut writer = peer.pcm_pipe();
    let second = peer.owner.create_view(small_viewport()).unwrap();
    peer.owner.close_view(crate::CefViewId::FIRST).unwrap();
    assert_eq!(peer.owner.views.sound.moving.len(), 1);
    pcm_frame(&mut writer, 2, 0, 0.5);
    assert!(peer.owner.poll_audio().unwrap().is_none());
    assert!(
        peer.owner.instance.pcm_header.is_some(),
        "held for the status"
    );
    peer.send(cef_ipc::renderer_terminated_status(
        second,
        cef_ipc::RendererTermination::Killed,
    ));
    peer.send(peer.final_record(0, 7, false, 0, [1; 3]));
    assert!(peer.health(0).is_err());
    assert_eq!(
        peer.owner.recovery_reason(),
        Some(CefRecoveryReason::RendererTerminated)
    );
    peer.retire();
}
