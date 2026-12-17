//! Behaviour of the shared worker-child supervisor against real processes.
use super::*;
use std::{
    io::{BufRead, BufReader},
    os::unix::process::ExitStatusExt,
    process::Stdio,
};

use rustix::process::{WaitId, WaitIdOptions};

use crate::exit_watch::poll_readable;

static UNCONFINED: Profile = Profile {
    limits: &[],
    #[cfg(target_os = "linux")]
    no_new_privs: false,
};

fn sleeper() -> Supervised {
    Supervised::spawn(
        Command::new("/bin/sleep")
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null()),
        &UNCONFINED,
    )
    .expect("spawn sleep fixture")
}

/// Reaps a fixture that exits by itself. Killing it instead would race its own
/// exit and report the signal; the bound only stops a hung test.
fn reap_own_exit(process: &mut Supervised) -> ExitStatus {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !process
        .wait_exit(deadline.saturating_duration_since(Instant::now()))
        .expect("exit watch")
    {
        assert!(Instant::now() < deadline, "fixture did not exit");
    }
    process
        .try_reap()
        .expect("reap")
        .expect("exited child is reapable")
}

/// The PID is no longer our child: no zombie is left behind.
fn assert_no_zombie(pid: Pid) {
    let result = rustix::process::waitid(
        WaitId::Pid(pid),
        WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT,
    );
    assert_eq!(
        result.err(),
        Some(rustix::io::Errno::CHILD),
        "reaped child must not be waitable again"
    );
}

/// Polls until `pid` is gone (killed and reaped by whoever inherited it).
fn assert_gone_soon(pid: Pid) {
    let end = Instant::now() + Duration::from_secs(5);
    loop {
        match rustix::process::test_kill_process(pid) {
            Err(rustix::io::Errno::SRCH) => return,
            _ if Instant::now() >= end => panic!("process {pid:?} survived its group kill"),
            _ => std::thread::sleep(Duration::from_millis(5)),
        }
    }
}

fn shell_with_grandchild() -> (Supervised, Pid) {
    let mut process = Supervised::spawn(
        Command::new("/bin/sh")
            .args(["-c", "sleep 30 & echo $!; wait"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null()),
        &UNCONFINED,
    )
    .expect("spawn shell fixture");
    let mut line = String::new();
    BufReader::new(process.take_stdout().expect("piped stdout"))
        .read_line(&mut line)
        .expect("grandchild pid");
    let grandchild = Pid::from_raw(line.trim().parse().expect("numeric pid")).expect("nonzero");
    (process, grandchild)
}

#[test]
fn retirement_kills_and_reaps_the_child_and_its_whole_group() {
    let (mut process, grandchild) = shell_with_grandchild();
    let leader = process.pid;
    assert!(!process.wait_exit(Duration::ZERO).expect("watch"));

    let status = process
        .retire_until(Instant::now() + Duration::from_secs(2))
        .expect("leader reaped within the bound");
    assert!(!status.success(), "retirement must stop the leader");
    assert!(
        process.group_signal_sent(),
        "the group, not only the leader"
    );
    assert_eq!(process.reaped(), Some(status));
    assert_no_zombie(leader);
    assert_gone_soon(grandchild);
}

#[test]
fn request_stop_terminates_only_the_leader() {
    let (mut process, grandchild) = shell_with_grandchild();
    let leader = process.pid;

    process.request_stop().expect("send SIGTERM to leader");
    assert!(process.wait_exit(Duration::from_secs(5)).expect("watch"));
    assert!(!process.group_signal_sent(), "group kill is still pending");
    rustix::process::test_kill_process(grandchild).expect("grandchild survives SIGTERM");

    let status = process
        .retire_until(Instant::now() + Duration::from_secs(5))
        .expect("retirement kills the group and reaps the leader");
    assert_eq!(status.signal(), Some(Signal::TERM.as_raw()));
    assert_gone_soon(grandchild);
    assert_no_zombie(leader);
}

#[test]
fn request_stop_after_reap_is_a_no_op() {
    let mut process = sleeper();
    let status = process
        .retire_until(Instant::now() + Duration::from_secs(5))
        .expect("reap");
    let group_signal_sent = process.group_signal_sent();
    assert_eq!(process.terminal_uncertainty(), None);

    process.request_stop().expect("stop after reap is a no-op");
    assert_eq!(process.group_signal_sent(), group_signal_sent);
    assert_eq!(process.terminal_uncertainty(), None);
    assert_eq!(process.reaped(), Some(status));
}

#[test]
fn exit_fd_becomes_readable_when_the_child_exits() {
    let mut process = sleeper();
    let fd = process
        .exit_fd()
        .expect("own unreaped child has a descriptor");
    assert!(!poll_readable(fd, Duration::from_millis(50)).expect("poll exit fd"));

    process.kill();
    let fd = process.exit_fd().expect("kill retains the descriptor");
    assert!(poll_readable(fd, Duration::from_secs(5)).expect("poll exit fd"));
    assert!(process.wait_exit(Duration::ZERO).expect("wait"));
    let fd = process.exit_fd().expect("wait retains the descriptor");
    assert!(
        poll_readable(fd, Duration::ZERO).expect("poll exit fd"),
        "wait does not drain readiness"
    );

    process
        .retire_until(Instant::now() + Duration::from_secs(5))
        .expect("reap");
    let fd = process.exit_fd().expect("reap retains the descriptor");
    assert!(
        poll_readable(fd, Duration::ZERO).expect("poll exit fd"),
        "still readable after reap"
    );
}

#[test]
fn natural_exit_is_observed_without_waiting_for_the_timeout_and_reaped_once() {
    let mut process = Supervised::spawn(
        Command::new("/bin/sh")
            .args(["-c", "exit 3"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null()),
        &UNCONFINED,
    )
    .expect("spawn exiting fixture");
    let started = Instant::now();
    let mut exited = false;
    while !exited && started.elapsed() < Duration::from_secs(10) {
        exited = process.wait_exit(Duration::from_secs(10)).expect("watch");
    }
    assert!(exited);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "exit must wake the watch, not the timeout"
    );
    let leader = process.pid;
    // Observed but not reaped: the PID still pins the group.
    assert!(
        rustix::process::waitid(
            WaitId::Pid(leader),
            WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT,
        )
        .expect("still our child")
        .is_some()
    );
    let status = process.try_reap().expect("reap").expect("exited");
    assert_eq!(status.code(), Some(3));
    assert_eq!(process.try_reap().expect("sticky"), Some(status));
    assert!(process.wait_exit(Duration::ZERO).expect("sticky"));
    assert_no_zombie(leader);
}

#[test]
fn wait_exit_times_out_on_a_running_child_and_drop_still_reaps_it() {
    let mut process = sleeper();
    let started = Instant::now();
    let mut exited = false;
    while !exited && started.elapsed() < Duration::from_millis(150) {
        exited = process
            .wait_exit(Duration::from_millis(150).saturating_sub(started.elapsed()))
            .expect("watch");
    }
    assert!(!exited, "a sleeping child has not exited");
    assert!(started.elapsed() >= Duration::from_millis(150));
    let leader = process.pid;
    process.kill_and_reap().expect("blocking reap");
    assert_no_zombie(leader);
    drop(process);
}

#[test]
fn drop_kills_the_group_without_waiting() {
    let process = sleeper();
    let leader = process.pid;
    let started = Instant::now();
    drop(process);
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "drop never waits"
    );
    assert_background_reap(leader);
}

fn assert_background_reap(pid: Pid) {
    let end = Instant::now() + Duration::from_secs(5);
    loop {
        match rustix::process::waitid(
            WaitId::Pid(pid),
            WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT,
        ) {
            Err(rustix::io::Errno::CHILD) => return,
            Ok(_) | Err(rustix::io::Errno::INTR) if Instant::now() < end => {
                std::thread::sleep(Duration::from_millis(5));
            }
            result => panic!("dropped child {pid:?} was not reaped: {result:?}"),
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn drop_hands_off_live_children_without_delaying_their_peers() {
    fn gated_child() -> (Supervised, ChildStdin) {
        let mut child = Supervised::spawn_piped(
            Command::new("/bin/sh").args(["-c", "read -r line || exit 0"]),
            &UNCONFINED,
        )
        .expect("spawn child that waits for stdin EOF");
        child.skip_group_kill_for_test();
        let stdin = child.take_stdin().expect("test controls EOF");
        (child, stdin)
    }

    let (first, first_stdin) = gated_child();
    let (second, second_stdin) = gated_child();
    let (first_pid, second_pid) = (first.pid, second.pid);
    drop(first);
    drop(second);

    drop(second_stdin);
    assert_background_reap(second_pid);
    assert!(
        rustix::process::waitid(
            WaitId::Pid(first_pid),
            WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT,
        )
        .expect("first child is still owned and waiting for EOF")
        .is_none()
    );
    drop(first_stdin);
    assert_background_reap(first_pid);
}

#[test]
fn terminal_uncertainty_is_sticky_and_never_resignals_a_reaped_group() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Supervised>();
    assert_send_sync::<Unconfirmed>();
    let mut process = sleeper();
    let status = process
        .retire_until(Instant::now() + Duration::from_secs(2))
        .expect("reaped");
    process.simulate_terminal_uncertainty("simulated group signal failure");
    for _ in 0..2 {
        let error = process
            .retire_until(Instant::now() + Duration::from_millis(10))
            .expect_err("uncertainty is terminal");
        assert_eq!(error.reason(), "simulated group signal failure");
        process.kill();
        assert!(!process.group_signal_sent(), "reaped group never signalled");
        assert_eq!(process.reaped(), Some(status));
    }
}

#[cfg(target_os = "linux")]
#[test]
fn background_reap_reports_group_signal_failure_with_or_without_an_exit_status() {
    use rustix::process::{WaitOptions, waitpid};
    use std::sync::mpsc;

    let reason = "simulated group signal failure";
    for wait_externally in [false, true] {
        let mut process =
            Supervised::spawn(&mut Command::new("/bin/true"), &UNCONFINED).expect("spawn fixture");
        process.simulate_group_signal_failure(reason);
        if wait_externally {
            waitpid(Some(process.pid), WaitOptions::empty())
                .expect("wait directly before handoff")
                .expect("direct wait returned an exit status");
        }

        let (send, receive) = mpsc::channel();
        process.reap_in_background(move |result| {
            send.send(result).expect("test is waiting for the callback");
        });
        let result = receive
            .recv_timeout(Duration::from_secs(5))
            .expect("background reap callback");
        assert_eq!(
            result,
            Err(Unconfirmed {
                reason: reason.into(),
            }),
            "external wait: {wait_externally}"
        );
    }
}

/// The worker kind's profile reaches the child before exec: a stand-in that
/// limits nothing itself runs under it.
#[cfg(target_os = "linux")]
#[test]
fn spawn_confines_the_child_with_its_profile_before_exec() {
    use crate::limits::Resource;
    static PROFILE: Profile = Profile {
        limits: &[
            (Resource::AddressSpace, 1 << 30),
            (Resource::FileSize, 1 << 20),
            (Resource::CoreSize, 0),
        ],
        no_new_privs: true,
    };
    let mut process = Supervised::spawn(
        Command::new("/bin/sh")
            .args(["-c", "cat /proc/self/limits /proc/self/status"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null()),
        &PROFILE,
    )
    .expect("spawn confined fixture");
    let mut text = String::new();
    std::io::Read::read_to_string(&mut process.take_stdout().expect("piped"), &mut text)
        .expect("read child report");
    assert!(reap_own_exit(&mut process).success());
    let row = |name: &str| {
        text.lines()
            .find(|line| line.starts_with(name))
            .unwrap_or_else(|| panic!("{name} in {text}"))
            .split_whitespace()
            .rev()
            .skip(1)
            .take(2)
            .collect::<Vec<_>>()
    };
    assert_eq!(row("Max address space"), ["1073741824", "1073741824"]);
    assert_eq!(row("Max file size"), ["1048576", "1048576"]);
    assert_eq!(row("Max core file size"), ["0", "0"]);
    assert!(text.lines().any(|line| line == "NoNewPrivs:\t1"), "{text}");
}

/// Workers inherit nothing from the host (its `PATH`, `HOME`, tokens...):
/// the child sees exactly the variables its launcher set explicitly.
#[test]
fn child_sees_only_the_variables_its_launcher_set() {
    assert!(
        std::env::var_os("PATH").is_some(),
        "the host must have an environment for the check to mean anything"
    );
    let mut process = Supervised::spawn(
        Command::new("/usr/bin/env")
            .env("TZ", "UTC")
            .env_remove("HOME")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null()),
        &UNCONFINED,
    )
    .expect("spawn env fixture");
    let mut text = String::new();
    std::io::Read::read_to_string(&mut process.take_stdout().expect("piped"), &mut text)
        .expect("read child environment");
    assert!(reap_own_exit(&mut process).success());
    // Names only on failure: the host environment may hold secrets.
    let names: Vec<_> = text
        .lines()
        .map(|line| line.split('=').next().unwrap_or(line))
        .collect();
    assert_eq!(names, ["TZ"], "worker inherited {names:?}");
    assert_eq!(text, "TZ=UTC\n");
}

/// `spawn_piped` gives stdin and stdout pipes; `set_pipes_nonblocking`
/// switches both, so a read with nothing written yet returns `WouldBlock`
/// instead of stalling the launcher's loop.
#[test]
fn piped_worker_pipes_switch_to_nonblocking() {
    let mut process =
        Supervised::spawn_piped(Command::new("/bin/sleep").arg("30"), &UNCONFINED).expect("spawn");
    assert!(
        process.stderr_mut().is_none(),
        "stderr is closed, not piped"
    );
    for flags in [
        fcntl_getfl(process.stdin_mut().expect("stdin piped")).expect("flags"),
        fcntl_getfl(process.stdout_mut().expect("stdout piped")).expect("flags"),
    ] {
        assert!(!flags.contains(OFlags::NONBLOCK), "blocking until asked");
    }
    process.set_pipes_nonblocking().expect("nonblocking");
    for flags in [
        fcntl_getfl(process.stdin_mut().expect("stdin piped")).expect("flags"),
        fcntl_getfl(process.stdout_mut().expect("stdout piped")).expect("flags"),
    ] {
        assert!(flags.contains(OFlags::NONBLOCK));
    }
    let mut byte = [0u8; 1];
    let read = std::io::Read::read(process.stdout_mut().expect("stdout"), &mut byte);
    assert_eq!(
        read.expect_err("nothing written").kind(),
        io::ErrorKind::WouldBlock
    );
    process.kill_and_reap().expect("reap");
}

/// Without both pipes there is nothing to switch: the launcher gets an
/// error and still owns the child.
#[test]
fn nonblocking_pipes_need_both_pipes() {
    let mut process = sleeper();
    assert_eq!(
        process
            .set_pipes_nonblocking()
            .expect_err("not piped")
            .kind(),
        io::ErrorKind::NotConnected
    );
    let mut process =
        Supervised::spawn_piped(Command::new("/bin/sleep").arg("30"), &UNCONFINED).expect("spawn");
    drop(process.take_stdout());
    assert_eq!(
        process
            .set_pipes_nonblocking()
            .expect_err("stdout taken")
            .kind(),
        io::ErrorKind::NotConnected
    );
    assert!(process.reaped().is_none(), "still owned and unreaped");
    process.kill_and_reap().expect("reap");
}
