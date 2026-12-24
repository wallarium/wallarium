use super::*;
use std::io::{self, Cursor};
use std::os::unix::net::UnixStream;
use std::os::unix::process::ExitStatusExt;

struct SilentClient;
impl Read for SilentClient {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        Err(io::ErrorKind::WouldBlock.into())
    }
}
struct FailingClient;
impl Read for FailingClient {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        Err(io::Error::from_raw_os_error(5))
    }
}
struct OpenClient<'a>(&'a [u8]);
impl Read for OpenClient<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        assert!(!bytes.is_empty(), "forwarding must skip reads at capacity");
        if self.0.is_empty() {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        self.0.read(bytes)
    }
}
struct LimitedSink {
    write_limit: usize,
    output: Vec<u8>,
}
impl Write for LimitedSink {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.write_limit == 0 {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        let count = bytes.len().min(self.write_limit);
        self.output.extend_from_slice(&bytes[..count]);
        Ok(count)
    }
    fn flush(&mut self) -> io::Result<()> {
        panic!("forwarding must not flush")
    }
}
struct ErrorSink(bool);
impl Write for ErrorSink {
    fn write(&mut self, _: &[u8]) -> io::Result<usize> {
        if self.0 {
            Ok(0)
        } else {
            Err(io::Error::from_raw_os_error(32))
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        panic!("forwarding must not flush")
    }
}
#[test]
fn a_host_silent_for_longer_than_its_lease_ends_the_browser_at_once() {
    let began = Instant::now();
    let mut sink = Some(Vec::new());
    let mut forwarding = Forwarding::new(began);
    for millis in [4999, 5000] {
        assert!(!forwarding.step(
            &mut SilentClient,
            &mut sink,
            || began + Duration::from_millis(millis),
            &mut |first| panic!("{first:?} at {millis} ms")
        ));
    }
    let mut reasons = Vec::new();
    assert!(forwarding.step(
        &mut SilentClient,
        &mut sink,
        || began + Duration::from_millis(5001),
        &mut |first| reasons.push(first)
    ));
    assert_eq!(reasons.len(), 1);
    assert_eq!(reasons[0].cause, StopCause::HostLeaseExpired);
    assert_eq!(reasons[0].host_age_ms, 5001);
    let original = reasons[0];
    assert!(forwarding.step(
        &mut Cursor::new([]),
        &mut sink,
        || began + Duration::from_millis(6000),
        &mut |_| panic!("first overwritten")
    ));
    forwarding.child_exit(
        std::process::ExitStatus::from_raw(9),
        began + Duration::from_secs(8),
        &mut |_| panic!("first overwritten"),
    );
    assert_eq!(
        forwarding.first,
        Some(original),
        "later EOF and the exit it caused cannot replace first cause"
    );
}

#[test]
fn every_host_command_renews_lease_and_forwarded_bytes_stay_exact() {
    let began = Instant::now();
    let mut forwarding = Forwarding::new(began);
    let bytes = b"ordinary control bytes, not a heartbeat";
    let mut client = Cursor::new(bytes);
    let mut sink = Some(Vec::new());
    let at = began + Duration::from_millis(4900);
    forwarding.step(&mut client, &mut sink, || at, &mut |_| {
        panic!("healthy control failed")
    });
    assert_eq!(sink.as_ref().unwrap(), bytes);
    forwarding.step(
        &mut SilentClient,
        &mut sink,
        || at + HOST_LEASE,
        &mut |_| panic!("equal lease expired"),
    );
    assert!(forwarding.first.is_none());
    let mut reasons = Vec::new();
    forwarding.step(
        &mut Cursor::new([]),
        &mut sink,
        || at + HOST_LEASE,
        &mut |first| reasons.push(first),
    );
    assert_eq!(reasons[0].cause, StopCause::HostEof);
}

#[test]
fn a_failed_command_channel_ends_the_browser_at_once() {
    let began = Instant::now();
    let mut forwarding = Forwarding::new(began);
    assert!(forwarding.step(
        &mut FailingClient,
        &mut Some(Vec::new()),
        || began,
        &mut |_| {}
    ));
    assert_eq!(forwarding.first.unwrap().cause, StopCause::HostReadError);
    assert_eq!(forwarding.first.unwrap().io_errno, Some(5));
}

/// The helper closes its input by ending. How it ended is its exit status, which comes
/// once all of the sandbox is gone; the closed pipe is no cause of its own.
#[test]
fn a_sandbox_that_takes_no_commands_is_ending_and_killed_only_when_it_hangs() {
    let began = Instant::now();
    for zero in [true, false] {
        for hangs in [false, true] {
            let mut forwarding = Forwarding::new(began);
            let mut sink = Some(ErrorSink(zero));
            let mut client = OpenClient(b"xy");
            for at in [
                Duration::ZERO,
                HOST_LEASE * 3 / 2,
                LEAVING_LIMIT - Duration::from_millis(1),
            ] {
                assert!(
                    !forwarding.step(&mut client, &mut sink, || began + at, &mut |first| {
                        panic!("{first:?} at {at:?}")
                    })
                );
                assert!(sink.is_none(), "nothing more is written to it");
            }
            let end = began + LEAVING_LIMIT;
            if hangs {
                assert!(forwarding.step(&mut client, &mut sink, || end, &mut |_| {}));
                assert_eq!(forwarding.first.unwrap().cause, StopCause::SandboxNotEnding);
            } else {
                forwarding.child_exit(
                    std::process::ExitStatus::from_raw(86 << 8),
                    end,
                    &mut |_| {},
                );
                assert_eq!(forwarding.first.unwrap().cause, StopCause::ChildExit);
            }
        }
    }
}

#[test]
fn full_queue_leaves_excess_bytes_unread_while_sink_blocks() {
    let input = vec![0x7b; 3 * FORWARD_MAX];
    let mut source = OpenClient(&input);
    let mut sink = Some(LimitedSink {
        write_limit: 0,
        output: Vec::new(),
    });
    let began = Instant::now();
    let mut forwarding = Forwarding::new(began);
    for turn in 0..32 {
        let stop = forwarding.step(
            &mut source,
            &mut sink,
            || began + Duration::from_millis(turn),
            &mut |first| panic!("blocked sink triggered {first:?}"),
        );
        assert!(!stop, "forwarding stopped on turn {turn}");
        assert!(forwarding.queued.len() <= FORWARD_MAX);
    }
    assert!(forwarding.first.is_none());
    assert_eq!(forwarding.queued.len(), FORWARD_MAX);
    assert_eq!(source.0.len(), 2 * FORWARD_MAX);
    assert!(sink.unwrap().output.is_empty());
}

#[test]
fn full_queue_survives_lease_and_resumes_in_order_after_partial_write() {
    let input: Vec<u8> = (0..=250).cycle().take(3 * FORWARD_MAX).collect();
    let mut source = OpenClient(&input);
    let mut sink = Some(LimitedSink {
        write_limit: 0,
        output: Vec::new(),
    });
    let began = Instant::now();
    let mut forwarding = Forwarding::new(began);
    let mut observe = |first| panic!("backpressure or resumed forwarding triggered {first:?}");
    for _ in 0..2 {
        forwarding.step(&mut source, &mut sink, || began, &mut observe);
    }
    assert_eq!(forwarding.queued.len(), FORWARD_MAX);

    let resumed = began + HOST_LEASE * 2;
    forwarding.step(&mut source, &mut sink, || resumed, &mut observe);
    assert!(forwarding.first.is_none());
    assert_eq!(source.0.len(), 2 * FORWARD_MAX);

    let partial = 137;
    sink.as_mut().unwrap().write_limit = partial;
    forwarding.step(&mut source, &mut sink, || resumed, &mut observe);
    assert_eq!(source.0.len(), 2 * FORWARD_MAX);
    assert_eq!(forwarding.queued.len(), FORWARD_MAX - partial);
    forwarding.step(&mut source, &mut sink, || resumed, &mut observe);
    assert_eq!(source.0.len(), 2 * FORWARD_MAX - partial);
    assert_eq!(forwarding.queued.len(), FORWARD_MAX - partial);

    sink.as_mut().unwrap().write_limit = usize::MAX;
    for _ in 0..8 {
        forwarding.step(&mut source, &mut sink, || resumed, &mut observe);
    }
    assert!(source.0.is_empty());
    assert!(forwarding.queued.is_empty());
    assert_eq!(sink.as_ref().unwrap().output, input);

    forwarding.step(
        &mut source,
        &mut sink,
        || resumed + HOST_LEASE,
        &mut observe,
    );
    forwarding.step(
        &mut source,
        &mut sink,
        || resumed + HOST_LEASE + Duration::from_millis(1),
        &mut |first| assert_eq!(first.cause, StopCause::HostLeaseExpired),
    );
    assert_eq!(forwarding.first.unwrap().cause, StopCause::HostLeaseExpired);
}

#[test]
fn host_eof_is_observed_after_full_queue_drains() {
    let input = vec![0x7b; FORWARD_MAX];
    let mut source = Cursor::new(input.as_slice());
    let mut sink = Some(LimitedSink {
        write_limit: 0,
        output: Vec::new(),
    });
    let began = Instant::now();
    let mut forwarding = Forwarding::new(began);
    let mut premature_stop = |first| panic!("forwarding stopped before draining: {first:?}");
    for _ in 0..2 {
        forwarding.step(&mut source, &mut sink, || began, &mut premature_stop);
    }
    assert_eq!(forwarding.queued.len(), FORWARD_MAX);

    forwarding.step(&mut source, &mut sink, || began, &mut premature_stop);
    assert_eq!(forwarding.queued.len(), FORWARD_MAX);
    assert!(forwarding.first.is_none());

    sink.as_mut().unwrap().write_limit = usize::MAX;
    forwarding.step(&mut source, &mut sink, || began, &mut premature_stop);
    assert!(forwarding.queued.is_empty());
    assert_eq!(sink.as_ref().unwrap().output, input);

    forwarding.step(&mut source, &mut sink, || began, &mut |first| {
        assert_eq!(first.cause, StopCause::HostEof);
        assert_eq!(first.queued, 0);
    });
    assert_eq!(forwarding.first.unwrap().cause, StopCause::HostEof);
}

#[test]
fn real_held_kernel_sink_preserves_queue_bound_without_becoming_lease() {
    let (mut sink, _held_reader) = UnixStream::pair().unwrap();
    sink.set_nonblocking(true).unwrap();
    let mut filled = 0;
    loop {
        match sink.write(&[0; 4096]) {
            Ok(n) => {
                filled += n;
                assert!(filled <= 1024 * 1024, "bounded fake sink fill");
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
            other => panic!("unexpected fake sink fill: {other:?}"),
        }
    }
    let mut sink = Some(sink);
    let mut client = Cursor::new(vec![0x7b; 3 * FORWARD_MAX]);
    let began = Instant::now();
    let mut forwarding = Forwarding::new(began);
    for turn in 0..3 {
        forwarding.step(
            &mut client,
            &mut sink,
            || began + Duration::from_millis(turn),
            &mut |first| panic!("held kernel sink triggered {first:?}"),
        );
        assert!(forwarding.queued.len() <= FORWARD_MAX);
    }
    assert!(sink.is_some());
    assert!(forwarding.first.is_none());
    assert_eq!(forwarding.queued.len(), FORWARD_MAX);
    assert_eq!(client.position(), FORWARD_MAX as u64);
}

#[test]
fn actual_child_disposition_is_separate_from_first_trigger_and_unknown_resources() {
    let began = Instant::now();
    for (raw, expected, key, number) in [
        (0, StopCause::ChildExit, "child_code", 0),
        (11, StopCause::ChildSignal, "child_signal", 11),
    ] {
        let mut forwarding = Forwarding::new(began);
        let status = std::process::ExitStatus::from_raw(raw);
        forwarding.child_exit(status, began, &mut |_| {});
        assert_eq!(forwarding.first.unwrap().cause, expected);
        let line = stop_line(
            forwarding.first.unwrap(),
            "final",
            Some(status),
            ResourceCounts::default(),
        );
        assert!(line.len() <= STOP_LINE_MAX);
        let json: serde_json::Value =
            serde_json::from_str(line.trim().strip_prefix(STOP_PREFIX).unwrap()).unwrap();
        assert_eq!(json[key], number);
        assert!(json["oom"].is_null() && json["oom_kill"].is_null() && json["pids_max"].is_null());
        assert_eq!(
            report_identity(line.trim().as_bytes()),
            Some((std::process::id(), "final"))
        );
    }
}

#[test]
fn split_report_and_long_noise_remain_bounded_and_sticky() {
    let first = FirstStop {
        cause: StopCause::HostLeaseExpired,
        host_age_ms: 5001,
        queued: 12,
        io_errno: None,
    };
    let one = stop_line(first, "first", None, ResourceCounts::default());
    let final_report = stop_line(
        first,
        "final",
        Some(std::process::ExitStatus::from_raw(0)),
        ResourceCounts::from_text(Some("oom 0\noom_kill 0\n"), Some("max 0\n")),
    );
    let mut parser = StopDiagnostics::default();
    parser.bind_verified_pid(std::process::id());
    for byte in one.as_bytes() {
        parser.feed(&[*byte]);
    }
    parser.feed(&vec![b'x'; 100_000]);
    parser.feed(final_report.as_bytes());
    let mut output = String::new();
    parser.append_unverified(&mut output);
    assert!(output.contains("unverified_caps_stop_first="));
    assert!(output.contains("unverified_caps_stop_final="));
    assert!(output.contains("host_lease_expired"));
    assert!(parser.partial.len() <= STOP_LINE_MAX);
    assert!(output.len() <= 2 * STOP_LINE_MAX + 64);
    let retained = output.clone();
    parser.feed(one.replace("5001", "9999").as_bytes());
    let mut again = String::new();
    parser.append_unverified(&mut again);
    assert_eq!(
        again, retained,
        "later forged diagnostic cannot replace retained first/final"
    );
    parser.feed(b"WLR_CAPS_STOP1 {\"phase\":\"first\"}\n");
    assert_eq!(parser.first.as_deref(), Some(one.trim()));
}

#[test]
fn verified_pid_reconciles_provisional_records_without_mixing_supervisors() {
    let first = FirstStop {
        cause: StopCause::HostEof,
        host_age_ms: 3,
        queued: 0,
        io_errno: None,
    };
    let current = std::process::id();
    let other = current.checked_add(1).unwrap();
    let one = stop_line(first, "first", None, ResourceCounts::default());
    let end = stop_line(first, "final", None, ResourceCounts::default());
    let wrong = |line: &str| {
        let mut value: serde_json::Value =
            serde_json::from_str(line.trim().strip_prefix(STOP_PREFIX).unwrap()).unwrap();
        value["pid"] = other.into();
        format!("{STOP_PREFIX}{value}\n")
    };
    let mut parser = StopDiagnostics::default();
    parser.feed(wrong(&one).as_bytes());
    parser.feed(one.as_bytes());
    parser.feed(wrong(&end).as_bytes());
    assert!(parser.first.is_none() && parser.final_report.is_none());
    parser.bind_verified_pid(current);
    assert_eq!(parser.first.as_deref(), Some(one.trim()));
    assert!(
        parser.final_report.is_none(),
        "other PID final cannot join current first"
    );
    assert!(parser.provisional.is_empty());
    parser.feed(wrong(&end).as_bytes());
    assert!(parser.final_report.is_none());
    parser.feed(end.as_bytes());
    assert_eq!(parser.final_report.as_deref(), Some(end.trim()));
    parser.bind_verified_pid(other);
    assert_eq!(
        parser.expected_pid,
        Some(current),
        "binding is lifetime-stable"
    );

    let mut bounded = StopDiagnostics::default();
    for _ in 0..20 {
        bounded.feed(wrong(&one).as_bytes());
    }
    assert_eq!(bounded.provisional.len(), 4);
    bounded.bind_verified_pid(current);
    bounded.feed(wrong(&one).as_bytes());
    bounded.feed(one.as_bytes());
    assert_eq!(
        bounded.first.as_deref(),
        Some(one.trim()),
        "wrong PID cannot occupy latch"
    );
}

/// Supervises a child that ends at once, up to the wrapper's own exit.
/// Returns the host's command channel, its status pipe and the wrapper.
fn ended_wrapper(
    scope_ends_with_wrapper: bool,
) -> (
    io::PipeWriter,
    io::PipeReader,
    std::thread::JoinHandle<Result<i32, WebError>>,
) {
    let (source, host) = io::pipe().unwrap();
    let (status, reports) = io::pipe().unwrap();
    rustix::io::ioctl_fionbio(&source, true).unwrap();
    let wrapper = std::thread::spawn(move || {
        let mut child = Command::new("/bin/true").spawn().unwrap();
        supervise(
            &mut child,
            &mut File::from(std::os::fd::OwnedFd::from(source)),
            File::options().write(true).open("/dev/null").unwrap(),
            || ResourceCounts::from_text(Some("oom 0\noom_kill 0\n"), Some("max 0\n")),
            supervisor::Reports::over(File::from(std::os::fd::OwnedFd::from(reports))),
            None,
            scope_ends_with_wrapper,
        )
    });
    (host, status, wrapper)
}

/// `supervise` on a thread of its own, with a sandbox that is `command`.
struct Supervised {
    host: io::PipeWriter,
    /// What the sandbox writes.
    passed_on: std::process::ChildStdout,
    sandbox: rustix::process::Pid,
    tid: i32,
    wrapper: std::thread::JoinHandle<Result<i32, WebError>>,
    _status: io::PipeReader,
}
impl Supervised {
    fn new(command: &str, arguments: &[&str]) -> Self {
        let (source, host) = io::pipe().unwrap();
        let (status, reports) = io::pipe().unwrap();
        rustix::io::ioctl_fionbio(&source, true).unwrap();
        let mut child = Command::new(command)
            .args(arguments)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let sandbox = rustix::process::Pid::from_child(&child);
        let sink = child.stdin.take().unwrap();
        rustix::io::ioctl_fionbio(&sink, true).unwrap();
        let passed_on = child.stdout.take().unwrap();
        let (told, tid) = std::sync::mpsc::channel();
        let wrapper = std::thread::spawn(move || {
            told.send(rustix::thread::gettid().as_raw_nonzero().get())
                .unwrap();
            supervise(
                &mut child,
                &mut File::from(std::os::fd::OwnedFd::from(source)),
                sink,
                || ResourceCounts::from_text(Some("oom 0\noom_kill 0\n"), Some("max 0\n")),
                supervisor::Reports::over(File::from(std::os::fd::OwnedFd::from(reports))),
                None,
                false,
            )
        });
        Self {
            host,
            passed_on,
            sandbox,
            tid: tid.recv().unwrap(),
            wrapper,
            _status: status,
        }
    }

    /// It neither wakes nor runs for half a second. A thread that spins in `poll` never
    /// leaves the processor by itself, so its switches alone would not show it.
    fn assert_sleeps(&self) {
        let task = |file| std::fs::read_to_string(format!("/proc/self/task/{}/{file}", self.tid));
        let used = || {
            let switches: u64 = task("status")
                .unwrap()
                .lines()
                .find_map(|line| line.strip_prefix("voluntary_ctxt_switches:"))
                .and_then(|count| count.trim().parse().ok())
                .unwrap();
            let ran: u64 = task("schedstat")
                .unwrap()
                .split_whitespace()
                .next()
                .and_then(|nanos| nanos.parse().ok())
                .unwrap();
            (switches, Duration::from_nanos(ran))
        };
        let before = used();
        std::thread::sleep(Duration::from_millis(500));
        let after = used();
        let (switches, ran) = (after.0 - before.0, after.1 - before.1);
        assert!(
            switches <= 5 && ran < Duration::from_millis(100),
            "{switches} wake-ups and {ran:?} of the processor in half a second without work"
        );
    }
}

/// A supervisor lives as long as the browser. It sleeps until the host writes, the sandbox
/// takes what is queued or ends, and it does each of them at once.
#[test]
fn a_supervisor_sleeps_between_commands_and_passes_each_on() {
    let mut supervised = Supervised::new("/bin/cat", &[]);
    let mut answer = [0; 4];
    supervised.host.write_all(b"warm").unwrap();
    supervised.passed_on.read_exact(&mut answer).unwrap();
    supervised.assert_sleeps();
    supervised.host.write_all(b"next").unwrap();
    supervised.passed_on.read_exact(&mut answer).unwrap();
    assert_eq!(&answer, b"next");
    let gone = Instant::now();
    drop(supervised.host);
    supervised.wrapper.join().unwrap().unwrap();
    assert!(gone.elapsed() < HOST_LEASE / 2, "{:?}", gone.elapsed());
}

/// The sandbox takes nothing, the queue is full, and the host is gone: its hang-up cannot
/// be acted on yet and must not be told over and over.
#[test]
fn a_supervisor_with_a_full_queue_sleeps_through_the_end_of_the_host() {
    let mut supervised = Supervised::new("/bin/sleep", &["300"]);
    // The pipe to the sandbox, the queue and the pipe of the host take what they can.
    rustix::io::ioctl_fionbio(&supervised.host, true).unwrap();
    let mut refused = 0;
    while refused < 10 {
        match supervised.host.write(&[7; 4096]) {
            Ok(_) => refused = 0,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                refused += 1;
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(error) => panic!("{error}"),
        }
    }
    let (_, stand_in) = io::pipe().unwrap();
    drop(std::mem::replace(&mut supervised.host, stand_in));
    supervised.assert_sleeps();
    rustix::process::kill_process(supervised.sandbox, rustix::process::Signal::KILL).unwrap();
    supervised.wrapper.join().unwrap().unwrap();
}

#[test]
fn a_supervisor_awaits_only_what_it_would_act_on() {
    let began = Instant::now();
    let mut forwarding = Forwarding::new(began);
    let lease = Some(began + HOST_LEASE);
    let awaited = |commands, room, deadline| Awaited {
        commands,
        room,
        deadline,
    };
    assert_eq!(forwarding.awaited(), awaited(true, false, lease));
    forwarding.queued.push(1);
    assert_eq!(forwarding.awaited(), awaited(true, true, lease));
    // The host's hang-up cannot be read yet, and a full queue is not the host's silence.
    forwarding.queued.resize(FORWARD_MAX, 1);
    assert_eq!(forwarding.awaited(), awaited(false, true, None));
    forwarding.leaving = Some(began);
    assert_eq!(
        forwarding.awaited(),
        awaited(false, false, Some(began + LEAVING_LIMIT))
    );
}

/// systemd removes a scope with its last process, and its counters with it.
/// The host decides about recovery by reading them after the Final, so the
/// wrapper stays in the scope until the host closes the command channel.
#[test]
fn a_systemd_scope_outlives_the_final_until_the_host_settled_it() {
    let (mut host, mut status, wrapper) = ended_wrapper(true);
    host.write_all(b"unread command").unwrap();
    let mut record = [0; crate::cef_ipc::HEADER_BYTES];
    status.read_exact(&mut record).unwrap();
    std::thread::sleep(Duration::from_millis(100));
    assert!(
        !wrapper.is_finished(),
        "the wrapper left the scope before the host read its counters"
    );
    let closed = Instant::now();
    drop(host);
    assert_eq!(wrapper.join().unwrap().unwrap(), 0);
    assert!(
        closed.elapsed() < LEAVING_LIMIT / 2,
        "{:?}",
        closed.elapsed()
    );
}

/// The host removes a contained group itself, after reading it.
#[test]
fn a_contained_wrapper_ends_with_its_final() {
    let (host, _status, wrapper) = ended_wrapper(false);
    let until = Instant::now() + LEAVING_LIMIT;
    while !wrapper.is_finished() {
        assert!(Instant::now() < until, "nothing to wait for");
        std::thread::sleep(Duration::from_millis(2));
    }
    drop(host);
    assert_eq!(wrapper.join().unwrap().unwrap(), 0);
}

/// A host that never settles the Final delays the wrapper by a fixed budget.
#[test]
fn a_silent_host_holds_the_scope_only_for_the_budget() {
    let (source, _host) = io::pipe().unwrap();
    let source = File::from(std::os::fd::OwnedFd::from(source));
    let budget = Duration::from_millis(50);
    let began = Instant::now();
    await_host_close(&source, budget);
    assert!(began.elapsed() >= budget);
}
