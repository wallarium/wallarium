use super::*;
use std::{
    fs,
    io::Read,
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    fs::{OFlags, fcntl_getfl, fcntl_setfl},
    process::{Pid, Resource, Rlimit, WaitOptions, getrlimit, setrlimit, waitpid},
    thread::gettid,
};

const TEST_TIMEOUT: Duration = Duration::from_secs(5);
const FIXTURE_TIMEOUT: Duration = Duration::from_secs(20);

fn enqueue_exited(reaper: &Reaper, callback: OnReaped) -> Pid {
    let child = Command::new("/bin/true")
        .spawn()
        .expect("spawn exit fixture");
    let pid = Pid::from_child(&child);
    let mut watch = ExitWatch::new(&child).expect("open fixture pidfd");
    let deadline = Instant::now() + TEST_TIMEOUT;
    while !watch
        .wait(deadline.saturating_duration_since(Instant::now()))
        .expect("watch fixture exit without reaping it")
    {
        assert!(Instant::now() < deadline, "fixture child did not exit");
    }
    reaper.enqueue(child, Some(&mut watch), Some(callback));
    pid
}

fn assert_reaped(pid: Pid) {
    assert_eq!(
        waitpid(Some(pid), WaitOptions::NOHANG).expect_err("fixture is no longer waitable"),
        Errno::CHILD,
    );
}

#[test]
fn echild_completes_the_callback_without_an_exit_status() {
    let reaper = Reaper::start().expect("start child reaper");
    let child = Command::new("/bin/true")
        .spawn()
        .expect("spawn exit fixture");
    let pid = Pid::from_child(&child);
    let mut watch = ExitWatch::new(&child).expect("open pidfd before waiting");
    waitpid(Some(pid), WaitOptions::empty())
        .expect("wait directly before enqueue")
        .expect("direct wait returned an exit status");
    let (send, receive) = mpsc::channel();
    reaper.enqueue(
        child,
        Some(&mut watch),
        Some(Box::new(move |status| {
            send.send(status).expect("test is waiting for the callback");
        })),
    );
    assert_eq!(
        receive.recv_timeout(TEST_TIMEOUT).expect("ECHILD callback"),
        None
    );
}

fn reap_backlog(child_count: usize, before_resume: impl FnOnce()) {
    let reaper = Reaper::start().expect("start child reaper");
    let (paused, wait_until_paused) = mpsc::channel();
    let (release, wait_until_released) = mpsc::channel::<()>();
    let barrier = enqueue_exited(
        &reaper,
        Box::new(move |_| {
            paused.send(()).expect("tell test the reaper is paused");
            let _ = wait_until_released.recv();
        }),
    );
    wait_until_paused
        .recv_timeout(TEST_TIMEOUT)
        .expect("pause reaper before filling the queue");
    let (send, receive) = mpsc::channel();
    let mut children = Vec::with_capacity(child_count);
    for index in 0..child_count {
        let send = send.clone();
        children.push(enqueue_exited(
            &reaper,
            Box::new(move |status| {
                let _ = send.send((index, status));
            }),
        ));
    }
    drop(send);
    before_resume();
    drop(release);

    let mut seen = vec![false; child_count];
    for _ in 0..child_count {
        let (index, status) = receive
            .recv_timeout(TEST_TIMEOUT)
            .expect("reap each queued child");
        assert!(status.expect("reaper performed the wait").success());
        assert!(!seen[index], "callback ran twice for child {index}");
        seen[index] = true;
        assert_reaped(children[index]);
    }
    assert_eq!(
        receive.recv_timeout(TEST_TIMEOUT),
        Err(mpsc::RecvTimeoutError::Disconnected),
        "expected exactly one callback per child"
    );
    assert_reaped(barrier);
    assert_eq!(reaper.shared.pending.load(Ordering::Relaxed), 0);
}

fn fixture_command(name: &str) -> Command {
    let mut command = Command::new(std::env::current_exe().expect("test executable path"));
    command
        .arg("--exact")
        .arg(format!("supervisor::reaper::tests::{name}"))
        .args(["--ignored", "--nocapture"])
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    command
}

fn wait_for_fixture(child: &mut Child) -> ExitStatus {
    let deadline = Instant::now() + FIXTURE_TIMEOUT;
    loop {
        if let Some(status) = child.try_wait().expect("check reaper fixture status") {
            return status;
        }
        if Instant::now() >= deadline {
            child.kill().expect("kill timed-out reaper fixture by PID");
            child.wait().expect("reap timed-out reaper fixture");
            panic!("reaper fixture timed out after {FIXTURE_TIMEOUT:?}");
        }
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
#[ignore = "subprocess helper of queue_overflow_logs_and_keeps_every_child; its parent runs it"]
fn overflow_fixture() {
    reap_backlog(PENDING_LIMIT + 2, || {});
    // Keep the process alive until the parent sees the asynchronous diagnostic.
    assert_eq!(
        io::stdin()
            .read(&mut [0])
            .expect("wait for parent to close stdin"),
        0
    );
}

#[test]
fn queue_overflow_logs_and_keeps_every_child() {
    let mut child = fixture_command("overflow_fixture")
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run overflow fixture with captured stderr");
    let mut fds = [PollFd::new(
        child.stderr.as_ref().expect("capture stderr"),
        PollFlags::IN,
    )];
    let deadline = Instant::now() + FIXTURE_TIMEOUT;
    let readiness = loop {
        let timeout = Timespec::try_from(deadline.saturating_duration_since(Instant::now()))
            .expect("fixture timeout fits a timespec");
        match poll(&mut fds, Some(&timeout)) {
            Err(Errno::INTR) if Instant::now() < deadline => continue,
            result => break result,
        }
    };
    drop(child.stdin.take());
    wait_for_fixture(&mut child);
    let output = child
        .wait_with_output()
        .expect("collect overflow fixture stderr");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{}\n{stderr}", output.status);
    assert!(
        readiness.expect("poll overflow fixture stderr") > 0,
        "no overflow diagnostic arrived"
    );
    let lines: Vec<_> = stderr
        .lines()
        .filter_map(|line| line.strip_prefix("child reaper: "))
        .collect();
    assert!(
        !lines.is_empty(),
        "expected an overflow diagnostic: {stderr}"
    );
    for line in lines {
        let pending: usize = line
            .strip_suffix(" pending children")
            .expect("overflow diagnostic suffix")
            .parse()
            .expect("overflow diagnostic child count");
        assert!(pending > PENDING_LIMIT, "diagnostic count is {pending}");
    }
}

#[test]
#[ignore = "subprocess helper of queue_overflow_reaps_with_full_stderr; its parent runs it"]
fn full_stderr_fixture() {
    reap_backlog(PENDING_LIMIT + 2, || {});
}

#[test]
fn queue_overflow_reaps_with_full_stderr() {
    let (reader, writer) = io::pipe().expect("create stderr pipe");
    let flags = fcntl_getfl(&writer).expect("get stderr pipe flags");
    fcntl_setfl(&writer, flags | OFlags::NONBLOCK).expect("fill stderr without blocking");
    // Fill in chunks, then consume any space left for a short write.
    for bytes in [&[0u8; 4096][..], &[0u8][..]] {
        loop {
            match rustix::io::write(&writer, bytes) {
                Ok(_) | Err(Errno::INTR) => (),
                Err(Errno::AGAIN) => break,
                Err(error) => panic!("fill stderr pipe: {error}"),
            }
        }
    }
    fcntl_setfl(&writer, flags & !OFlags::NONBLOCK).expect("restore blocking stderr");
    let mut child = fixture_command("full_stderr_fixture")
        .stderr(Stdio::from(writer))
        .spawn()
        .expect("run fixture with a full stderr pipe");
    // Keep a read end open without draining the pipe until the fixture exits.
    let status = wait_for_fixture(&mut child);
    drop(reader);
    assert!(status.success(), "full stderr fixture exited with {status}");
}

#[test]
#[ignore = "subprocess helper of linux_reaper_reaps_when_poll_exceeds_nofile_limit; its parent runs it"]
fn poll_error_fixture() {
    reap_backlog(64, || {
        let limit = getrlimit(Resource::Nofile);
        setrlimit(
            Resource::Nofile,
            Rlimit {
                current: Some(32),
                maximum: limit.maximum,
            },
        )
        .expect("lower the fixture soft file limit below its poll descriptor count");
    });
}

#[test]
fn linux_reaper_reaps_when_poll_exceeds_nofile_limit() {
    let mut child = fixture_command("poll_error_fixture")
        .spawn()
        .expect("run poll error fixture");
    let status = wait_for_fixture(&mut child);
    assert!(status.success(), "poll error fixture exited with {status}");
}

fn cpu_ticks(task: &Path) -> u64 {
    let stat = fs::read_to_string(task.join("stat")).expect("read reaper thread CPU time");
    let (_, fields) = stat
        .rsplit_once(')')
        .expect("stat contains the thread name");
    // After the thread name, the remaining fields begin at field 3 (state).
    let mut times = fields.split_whitespace().skip(11).take(2);
    let user: u64 = times
        .next()
        .expect("utime field")
        .parse()
        .expect("parse utime");
    let system: u64 = times
        .next()
        .expect("stime field")
        .parse()
        .expect("parse stime");
    user + system
}

#[test]
fn linux_reaper_sleeps_in_poll_until_a_pending_child_exits() {
    let reaper = Reaper::start().expect("start child reaper");
    let mut child = Command::new("/bin/sh")
        .args(["-c", "read -r line || exit 0"])
        .stdin(Stdio::piped())
        .spawn()
        .expect("spawn child that waits for stdin EOF");
    let stdin = child.stdin.take().expect("test controls EOF");
    let pid = Pid::from_child(&child);
    let mut watch = ExitWatch::new(&child).expect("open pidfd for the waiting child");
    let (reaped, wait_for_reap) = mpsc::channel();
    reaper.enqueue(
        child,
        Some(&mut watch),
        Some(Box::new(move |status| {
            let _ = reaped.send(status);
        })),
    );

    let (thread_id, wait_for_thread_id) = mpsc::channel();
    enqueue_exited(
        &reaper,
        Box::new(move |_| {
            thread_id
                .send(gettid())
                .expect("report the reaper thread ID");
        }),
    );
    let tid = wait_for_thread_id
        .recv_timeout(TEST_TIMEOUT)
        .expect("identify the reaper thread");
    let task = format!("/proc/self/task/{}", tid.as_raw_pid());
    let task = Path::new(&task);
    let deadline = Instant::now() + TEST_TIMEOUT;
    loop {
        let wchan = fs::read_to_string(task.join("wchan")).expect("read reaper wait channel");
        if wchan.contains("poll") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "reaper never slept in poll: {wchan:?}"
        );
        thread::sleep(Duration::from_millis(10));
    }
    let before = cpu_ticks(task);
    thread::sleep(Duration::from_millis(200));
    let after = cpu_ticks(task);
    assert!(
        after - before <= 1,
        "idle reaper consumed {} CPU ticks",
        after - before
    );
    assert!(matches!(
        wait_for_reap.try_recv(),
        Err(mpsc::TryRecvError::Empty)
    ));

    drop(stdin);
    assert!(
        wait_for_reap
            .recv_timeout(Duration::from_secs(1))
            .expect("reaper woke promptly on pidfd readiness")
            .expect("reaper has an exit status")
            .success()
    );
    assert_reaped(pid);
}
