//! Owned CPU subprocesses only: no CEF, compositor, desktop or external service.
use super::*;
use std::os::unix::net::UnixStream;

const CHILD_FILTER: &str = "cef_session::trace_backpressure_tests::held_stderr_child";
const MODE: &str = "WLR_WEB_TEST_HELD_STDERR";

fn nonblocking(file: &File) {
    let flags = rustix::fs::fcntl_getfl(file).unwrap();
    rustix::fs::fcntl_setfl(file, flags | OFlags::NONBLOCK).unwrap();
}
fn stream_file(stream: UnixStream) -> File {
    File::from(OwnedFd::from(stream))
}
fn progress(text: &str) {
    println!("\nWEB_TRACE_PIPE {text}");
    std::io::stdout().flush().unwrap();
}

#[test]
fn held_stderr_child() {
    let Ok(mode) = std::env::var(MODE) else {
        return;
    };
    assert!(matches!(mode.as_str(), "legacy" | "fixed"));
    let mut owner = super::recovery_tests::inert_owner();
    owner.instance.terminal = None;
    owner.instance.cleanup_failure = None;
    let (mut errors, reader) = UnixStream::pair().unwrap();
    owner.instance.errors = stream_file(reader);
    nonblocking(&owner.instance.errors);
    errors
        .write_all(b"CEF-transfer side=pwrite elapsed_ns=1 bytes=32\n")
        .unwrap();
    let (control, mut heartbeat_reader) = UnixStream::pair().unwrap();
    control.set_nonblocking(true).unwrap();
    heartbeat_reader.set_nonblocking(true).unwrap();
    owner.instance.input = Some(stream_file(control));
    let (output, _live_output_writer) = UnixStream::pair().unwrap();
    output.set_nonblocking(true).unwrap();
    owner.instance.output = stream_file(output);
    let (receiver, _live_frame_writer) = crate::cef_frames::pair().unwrap();
    owner.instance.frames = Some(crate::cef_frames::FrameChannel::new(receiver));
    owner.views.open[0].frames = Some(crate::cef_frames::FrameReceiver::new(0));
    // Force the actual pread reporting branch without a five-second sleep.
    owner.views.open[0]
        .frames
        .as_mut()
        .unwrap()
        .force_host_report();
    owner.instance.heartbeat_sent = Instant::now() - Duration::from_secs(1);
    // libtest runs this function on a worker, not necessarily the process leader.
    let thread = std::fs::read_link("/proc/thread-self").unwrap();
    let tid: u32 = thread
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    progress(&format!("before_drain tid={tid}"));
    if mode == "legacy" {
        // Same production read/rate/tail path, with the removed synchronous write
        // injected at its original position. This is a mechanism baseline, not
        // a measurement of the historical protected Clock process.
        owner
            .instance
            .drain_errors_observing(|bytes| {
                std::io::stderr().lock().write_all(bytes).unwrap();
            })
            .unwrap();
    }
    let began = Instant::now();
    let mut heartbeats = 0;
    let mut heartbeat_bytes = Vec::new();
    while began.elapsed() < Duration::from_millis(650) {
        owner.instance.health(&mut owner.views).unwrap();
        assert!(
            owner.views.open[0]
                .frames
                .as_mut()
                .unwrap()
                .poll(owner.instance.frames.as_ref().unwrap(), 1, [1, 1])
                .unwrap()
                .is_none()
        );
        let mut packet = [0; 256];
        match heartbeat_reader.read(&mut packet) {
            Ok(n) => {
                assert!(heartbeat_bytes.len() + n <= 256);
                heartbeat_bytes.extend_from_slice(&packet[..n]);
                while heartbeat_bytes.len() >= 24 {
                    assert_eq!(&heartbeat_bytes[..4], b"WLHB");
                    heartbeat_bytes.drain(..24);
                    heartbeats += 1;
                    progress("heartbeat");
                }
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock => {}
            other => panic!("unexpected heartbeat read: {other:?}"),
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(heartbeat_bytes.is_empty(), "complete control messages");
    assert!(heartbeats >= 2, "actual health heartbeat writes continued");
    let snapshot = owner.diagnostics();
    assert!(snapshot.contains("CEF-transfer side=pread "));
    if mode == "fixed" {
        assert!(snapshot.contains("CEF-trace-snapshot source=helper side=pwrite received=1"));
    }
    progress(&format!(
        "done heartbeats={heartbeats} elapsed_ms={}",
        began.elapsed().as_millis()
    ));
    owner.stop().unwrap();
    assert!(
        owner.diagnostics().contains("CEF-transfer side=pread "),
        "retirement retains host snapshot"
    );
}

struct OwnedChild(Child);
impl Drop for OwnedChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
fn collect_progress(child: &mut OwnedChild, text: &mut String) {
    let stdout = child.0.stdout.as_mut().unwrap();
    let mut bytes = [0; 2048];
    loop {
        match stdout.read(&mut bytes) {
            Ok(0) => break,
            Ok(n) => {
                assert!(text.len() + n <= 16384, "bounded test child output");
                text.push_str(std::str::from_utf8(&bytes[..n]).unwrap());
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock => break,
            Err(error) => panic!("child stdout: {error}"),
        }
    }
}
fn blocked_fd2(pid: u32, tid: u32) -> (bool, String) {
    let write_numbers: &[&str] = match std::env::consts::ARCH {
        "x86_64" => &["1", "20"], // write, writev
        "aarch64" => &["64", "66"],
        arch => return (false, format!("unsupported syscall architecture: {arch}")),
    };
    let read = |name: &str| -> Result<String, String> {
        // The TGID/task path binds the announced worker to this owned child;
        // an unrelated or stale TID cannot donate an observation.
        let path = format!("/proc/{pid}/task/{tid}/{name}");
        let mut value = String::new();
        File::open(&path)
            .and_then(|file| file.take(1025).read_to_string(&mut value))
            .map_err(|error| format!("{path}: {error}"))?;
        if value.len() > 1024 {
            return Err(format!("{path}: exceeds 1024-byte observation bound"));
        }
        Ok(value)
    };
    // Read both even if one fails: inaccessible observation remains UNKNOWN, with
    // bounded evidence, rather than suppressing the other kernel field.
    let wchan = read("wchan");
    let syscall = read("syscall");
    let blocked = fd2_pipe_write(
        write_numbers,
        wchan.as_deref().map_err(String::as_str),
        syscall.as_deref().map_err(String::as_str),
    );
    (
        blocked,
        format!("tid={tid} wchan={wchan:?} syscall={syscall:?}"),
    )
}
fn fd2_pipe_write(
    write_numbers: &[&str],
    wchan: Result<&str, &str>,
    syscall: Result<&str, &str>,
) -> bool {
    let (Ok(wchan), Ok(syscall)) = (wchan, syscall) else {
        return false;
    };
    let mut words = syscall.split_whitespace();
    matches!(wchan.trim(), "pipe_write" | "anon_pipe_write" | "anon_pipe_write.cold")
        && words.next().is_some_and(|number| write_numbers.contains(&number))
        && words.next() == Some("0x2")
        // /proc syscall contains six arguments, stack pointer and PC after number.
        && words.clone().count() == 7
        && words.all(|word| word.strip_prefix("0x").is_some_and(|hex|
            !hex.is_empty() && u64::from_str_radix(hex, 16).is_ok()))
}

#[test]
fn fd2_pipe_observation_rejects_other_waits_fds_and_unreadable_fields() {
    let syscall = "1 0x2 0x100 0x20 0x0 0x0 0x0 0x200 0x300";
    assert!(fd2_pipe_write(&["1", "20"], Ok("pipe_write"), Ok(syscall)));
    assert!(fd2_pipe_write(
        &["1", "20"],
        Ok("anon_pipe_write"),
        Ok("20 0x2 0x100 0x20 0x0 0x0 0x0 0x200 0x300")
    ));
    // Exact raw kernel fields retained by the owned-worker observation.
    assert!(fd2_pipe_write(
        &["1", "20"],
        Ok("anon_pipe_write.cold"),
        Ok("1 0x2 0x7fd104ffad48 0x2f 0x0 0x0 0x0 0x7fd104ffab08 0x7fd1050b5a22\n")
    ));
    for (wchan, syscall) in [
        (
            "anon_pipe_write.cold",
            "1 0x1 0x100 0x20 0x0 0x0 0x0 0x200 0x300",
        ),
        (
            "anon_pipe_write.cold",
            "0 0x2 0x100 0x20 0x0 0x0 0x0 0x200 0x300",
        ),
        (
            "anon_pipe_write.cold",
            "1 0x2 invalid 0x20 0x0 0x0 0x0 0x200 0x300",
        ),
        ("anon_pipe_write.cold.other", syscall),
        ("futex_wait_queue", syscall),
        ("pipe_write", "1 0x1 0x100 0x20 0x0 0x0 0x0 0x200 0x300"),
        ("pipe_write", "1 0x2"),
        ("pipe_write", "running"),
        ("pipe_write", "1 0x2 invalid 0x20 0x0 0x0 0x0 0x200 0x300"),
    ] {
        assert!(
            !fd2_pipe_write(&["1", "20"], Ok(wchan), Ok(syscall)),
            "must not certify {wchan:?} {syscall:?}"
        );
    }
    let inaccessible = "permission denied".to_owned();
    assert!(!fd2_pipe_write(&["1"], Err(&inaccessible), Ok(syscall)));
    assert!(!fd2_pipe_write(
        &["1"],
        Ok("pipe_write"),
        Err(&inaccessible)
    ));
}

#[test]
fn held_stderr_blocks_legacy_forward_but_not_actual_drain_and_pread_service() {
    for mode in ["legacy", "fixed"] {
        let (reader, writer) = std::io::pipe().unwrap();
        let mut reader = File::from(OwnedFd::from(reader));
        let mut writer = File::from(OwnedFd::from(writer));
        nonblocking(&reader);
        nonblocking(&writer);
        let mut filled = 0;
        loop {
            match writer.write(&[0; 4096]) {
                Ok(n) => {
                    filled += n;
                    assert!(filled <= 1024 * 1024, "bounded owned pipe fill");
                }
                Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                other => panic!("pipe fill: {other:?}"),
            }
        }
        // This OFD is owned only by this test and the child; parent stderr is untouched.
        let flags = rustix::fs::fcntl_getfl(&writer).unwrap();
        rustix::fs::fcntl_setfl(&writer, flags & !OFlags::NONBLOCK).unwrap();
        let mut child = OwnedChild(
            Command::new(std::env::current_exe().unwrap())
                .args(["--exact", CHILD_FILTER, "--nocapture", "--test-threads=1"])
                .env(MODE, mode)
                .env("WLR_WEB_TRACE", "1")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::from(writer))
                .spawn()
                .unwrap(),
        );
        let stdout = child.0.stdout.as_ref().unwrap();
        let flags = rustix::fs::fcntl_getfl(stdout).unwrap();
        rustix::fs::fcntl_setfl(stdout, flags | OFlags::NONBLOCK).unwrap();
        let deadline = Instant::now() + Duration::from_secs(4);
        let mut text = String::new();
        while !text.lines().any(|line| {
            line.strip_prefix("WEB_TRACE_PIPE before_drain tid=")
                .is_some_and(|value| value.parse::<u32>().is_ok())
                && text.ends_with('\n')
        }) {
            collect_progress(&mut child, &mut text);
            assert!(Instant::now() < deadline, "child startup deadline: {text}");
            std::thread::sleep(Duration::from_millis(2));
        }
        let tid: u32 = text
            .lines()
            .find_map(|line| line.strip_prefix("WEB_TRACE_PIPE before_drain tid="))
            .and_then(|value| value.parse().ok())
            .expect("child announced actual test worker TID");
        let held = Instant::now();
        if mode == "legacy" {
            let observed = loop {
                collect_progress(&mut child, &mut text);
                assert!(!text.contains("WEB_TRACE_PIPE heartbeat"));
                let (blocked, observation) = blocked_fd2(child.0.id(), tid);
                if blocked {
                    break observation;
                }
                assert!(child.0.try_wait().unwrap().is_none());
                assert!(
                    Instant::now() < deadline,
                    "UNKNOWN: no actual fd2 pipe-write observation: {observation}; child={text}"
                );
                std::thread::sleep(Duration::from_millis(2));
            };
            let blocked_since = Instant::now();
            while blocked_since.elapsed() < Duration::from_millis(250) {
                collect_progress(&mut child, &mut text);
                assert!(
                    !text.contains("WEB_TRACE_PIPE heartbeat"),
                    "forward unexpectedly passed full pipe"
                );
                assert!(child.0.try_wait().unwrap().is_none());
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(2));
            }
            let (blocked, final_observation) = blocked_fd2(child.0.id(), tid);
            assert!(
                blocked,
                "UNKNOWN: blocked state did not persist: {final_observation}"
            );
            println!(
                "legacy blocked observed_ms={} {observed}",
                blocked_since.elapsed().as_millis()
            );
            let mut bytes = [0; 8192];
            loop {
                match reader.read(&mut bytes) {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                    other => panic!("release owned full pipe: {other:?}"),
                }
            }
        }
        let status = loop {
            collect_progress(&mut child, &mut text);
            if let Some(status) = child.0.try_wait().unwrap() {
                break status;
            }
            assert!(
                Instant::now() < deadline,
                "owned child bounded exit: {mode}: {text}"
            );
            std::thread::sleep(Duration::from_millis(2));
        };
        collect_progress(&mut child, &mut text);
        assert_eq!(status.code(), Some(0), "{mode}: {text}");
        assert!(text.contains("WEB_TRACE_PIPE done heartbeats="), "{text}");
        assert!(text.matches("WEB_TRACE_PIPE heartbeat").count() >= 2);
        println!(
            "held-stderr mechanism mode={mode} filled={filled} observed_ms={} actual_owned_reap=true",
            held.elapsed().as_millis()
        );
        // Fixed never drains this reader: service finished while destination stayed full.
    }
}

#[test]
fn raw_summary_snapshots_preserve_endpoints_and_make_loss_explicit() {
    let mut snapshots = crate::cef_metrics::HelperSnapshots::default();
    let start = "CEF-transfer side=OnPaint elapsed_ns=10 callbacks=1 full_copy_bytes=4";
    for byte in format!("{start}\n").bytes() {
        snapshots.feed(&[byte]);
    }
    snapshots.feed(b"CEF-transfer side=OnPaint elapsed_ns=20 callbacks=2 full_copy_bytes=8\n");
    let end = "CEF-transfer side=OnPaint elapsed_ns=30 callbacks=3 full_copy_bytes=12";
    snapshots.feed(format!("{end}\n").as_bytes());
    snapshots.feed(&vec![b'x'; 2000]);
    snapshots.feed(b"\nCEF-transfer side=pwrite elapsed_ns=33 bytes=12\npartial");
    let mut text = String::new();
    snapshots.append(&mut text);
    assert!(text.contains(start) && text.contains(end));
    assert!(!text.contains("elapsed_ns=20"));
    assert!(text.contains("received=3 overwritten=1 missing=false"));
    assert!(text.contains("partial_bytes=7") && text.contains("overlong_lines=1"));
    let mut empty = String::new();
    crate::cef_metrics::HelperSnapshots::default().append(&mut empty);
    let missing: Vec<_> = empty
        .lines()
        .filter(|line| line.starts_with("CEF-trace-snapshot "))
        .collect();
    assert_eq!(
        missing,
        [
            "CEF-trace-snapshot source=helper side=OnPaint received=0 overwritten=0 missing=true raw_only=true",
            "CEF-trace-snapshot source=helper side=pwrite received=0 overwritten=0 missing=true raw_only=true",
            "CEF-trace-snapshot source=helper side=UI-work received=0 overwritten=0 missing=true raw_only=true",
            "CEF-trace-snapshot source=helper side=UI-sleep received=0 overwritten=0 missing=true raw_only=true",
        ]
    );
}
