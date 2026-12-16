//! CPU peers use actual health/pipe/frame paths and one owned /usr/bin/cat wrapper.
//! Kernel-counter files and verified-ready binding are controlled fixtures, not a
//! claim of cgroup/native qualification. No CEF/compositor/service is launched.
use super::*;
use std::os::unix::net::UnixStream;

struct Peer {
    owner: CefInstance,
    status: Option<UnixStream>,
    _control: Option<UnixStream>,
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
        owner.view.frames = Some(crate::cef_frames::FrameReceiver::new(0));
        owner.instance.oom_events = Some(counters(b"oom 0\noom_kill 0\n"));
        owner.instance.pids_events = Some(counters(b"max 0\n"));
        owner.instance.supervisor.bind(pid);
        let time = Instant::now();
        owner.instance.heartbeat = Some(time);
        owner.instance.heartbeat_sent = time;
        Self {
            owner,
            status: Some(status),
            _control: Some(sink),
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
            kind: 7,
            generation: u64::from(self.pid),
            sequence: 2 | (1 << 4) | (cause << 6),
            nanos: deadline,
            width: 0,
            height: 0,
            payload: 0,
            view: None,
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
            kind: 7,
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
            view: None,
        }
    }
    fn kill_wrapper(&mut self) {
        let wrapper = self.owner.instance.child.as_mut().unwrap();
        wrapper.kill().unwrap();
        wrapper.wait().unwrap();
    }
    fn former_terminal(code: u64) -> Header {
        Header {
            kind: 5,
            generation: 1,
            sequence: code,
            nanos: 0,
            width: 0,
            height: 0,
            payload: 0,
            view: None,
        }
    }
    fn heartbeat() -> Header {
        Header {
            kind: 3,
            generation: 1,
            sequence: 0,
            nanos: 0,
            width: 0,
            height: 0,
            payload: 0,
            view: None,
        }
    }
    fn health(&mut self, millis: u64) -> Result<(), WebError> {
        let time = self.time + Duration::from_millis(millis);
        let mono = self.mono + millis * 1_000_000;
        self.owner
            .instance
            .health_with_clock(&mut self.owner.view, || (time, mono))
            .map_err(|error| self.owner.instance.classify_terminal_error(error))
    }
    fn close_control(&mut self) {
        close(self._control.take());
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
                .view_mut()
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
                kind: 1,
                generation: 1,
                sequence: 1,
                nanos: 0,
                width: 1,
                height: 1,
                payload: 4,
                view: None,
            },
            crate::cef_frames::Pixels::Cpu(vec![0, 0, 0, 255]),
            crate::cef_damage::Damage::Full,
            1,
            0,
            true,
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

    assert!(peer.owner.view_mut().poll_frame().is_err());
    assert_eq!(peer.owner.instance.supervisor.final_reason(), Some(None));
    assert!(peer.owner.view().paint_update_waiting());
    assert!(matches!(
        peer.owner.view().document_state(),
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
        peer.send(Peer::former_terminal(code));
        let health = peer.health(0);
        assert!(
            matches!(health, Err(WebError::Limit("invalid CEF status channel"))),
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
            kind: 2,
            generation: 1,
            sequence: u64::from(peer.pid),
            nanos: 0,
            width: 0,
            height: 0,
            payload: 0,
            view: None,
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
        .health_with_clock(&mut peer.owner.view, || {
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
        peer.owner.view_mut().poll_frame().unwrap(),
        CefPoll::Pending
    ));
    peer.owner.instance.disconnected_since = Some(Instant::now() - Duration::from_millis(201));
    assert!(peer.owner.view_mut().poll_frame().is_err());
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
        peer.owner.view_mut().poll_frame().unwrap(),
        CefPoll::Pending
    ));
    peer.send(peer.final_record(kernel + 2_000_000_000, 3, true, 9, [1; 3]));
    assert!(peer.owner.view_mut().poll_frame().is_err());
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
        peer.owner.view_mut().poll_frame().unwrap(),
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
        .viewport(cef_ipc::viewport_control(
            peer.owner.view.id,
            peer.owner.view.viewport,
            2,
        ));
    peer.close_control();
    peer.send(peer.final_record(0, 7, false, 0, [1; 3]));
    assert!(peer.owner.view_mut().poll_frame().is_err());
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
            peer.owner.view_mut().resize_viewport(viewport).unwrap();
            assert_eq!(peer.owner.view.viewport, viewport);
            assert_eq!(peer.owner.view.generation, 2);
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
        assert!(peer.owner.view_mut().poll_frame().is_err());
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
    assert!(peer.owner.view_mut().poll_frame().is_err());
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
        .viewport(cef_ipc::viewport_control(
            peer.owner.view.id,
            peer.owner.view.viewport,
            2,
        ));
    peer.close_control();
    peer.send(peer.closing(kernel + 2_000_000_000, 3));
    assert!(peer.poll_pending(false).unwrap());
    assert!(peer.owner.instance.terminal.is_none() && peer.owner.instance.priority.pending());
    peer.send(peer.final_record(kernel + 2_000_000_000, 3, true, 9, [1; 3]));
    assert!(peer.owner.view_mut().poll_frame().is_err());
    assert_eq!(
        peer.owner.recovery_reason(),
        Some(CefRecoveryReason::TransportDisconnected)
    );
    peer.retire();
}
fn pcm_header() -> Header {
    Header {
        kind: 4,
        generation: 1,
        sequence: 0,
        nanos: 0,
        width: 48000,
        height: 1,
        payload: 8,
        view: None,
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
            assert!(peer.owner.instance.drain_pcm(&peer.owner.view).unwrap());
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
fn final_does_not_hide_pcm_sequence_or_fifo_overflow_failure() {
    for audio in [false, true] {
        for overflow in [false, true] {
            let mut peer = Peer::new();
            let mut writer = peer.pcm_pipe();
            writer.set_nonblocking(true).unwrap();
            let mut header = pcm_header();
            let expected = if overflow {
                fill_actual_pcm_fifo(&mut peer, &mut writer);
                // Continue the SAME stream, with correct sequence/timestamp, so
                // its actual full FIFO must reject this one additional frame.
                header.sequence = 3;
                header.nanos = crate::audio::pcm_nanos(9600).unwrap();
                "host PCM200ms FIFO overflow"
            } else {
                header.sequence = 1;
                "CEF PCM packet sequence discontinuity"
            };
            writer.write_all(&header.encode()).unwrap();
            writer.write_all(&[0; 8]).unwrap();
            close(Some(writer));
            peer.send(peer.final_record(0, 7, false, 0, [1; 3]));
            let error = peer.poll_pending(audio).unwrap_err();
            assert!(
                matches!(&error, WebError::Limit(reason) if *reason == expected),
                "first error must be {expected}, got {error:?}"
            );
            assert_eq!(peer.owner.recovery_reason(), None);
            assert!(peer.owner.instance.terminal.is_some());
            if overflow {
                assert_eq!(peer.owner.instance.pcm_generation, 1);
                assert_eq!(peer.owner.instance.pcm_frames, 9600);
                assert_eq!(peer.owner.instance.pcm_received_frames, 9600);
                assert_eq!(peer.owner.instance.pcm_packet_sequence, 3);
                assert_eq!(peer.owner.instance.pcm.len(), 3);
            }
            peer.retire();
        }
    }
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
        assert!(peer.owner.instance.drain_pcm(&peer.owner.view).unwrap());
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
    for kind in [6, 8] {
        let mut peer = Peer::new();
        let foreign = peer.owner.view.id.next().unwrap();
        peer.send(Header {
            kind,
            generation: 1,
            sequence: 1,
            nanos: if kind == 6 { 1 } else { 0 },
            width: 0,
            height: 0,
            payload: 0,
            view: Some(foreign),
        });
        let health = peer.health(0);
        assert!(
            matches!(
                health,
                Err(WebError::Limit("CEF status for an unknown view"))
            ),
            "kind {kind}: {health:?}"
        );
        assert_eq!(peer.owner.recovery_reason(), None);
        peer.retire();
    }
}
