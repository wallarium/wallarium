//! The processes a test starts belong to its stand and end with it: when the
//! stand is dropped, when the test panics and when the test process is killed.
//!
//! Every child holds the read end of one pipe, the lifeline, and kills itself
//! once the pipe has no writer. The only writer is the stand, so the kernel
//! closes it however the stand ends, and a child that starts after that still
//! sees it. A death signal (`PR_SET_PDEATHSIG`) would not do: it follows the
//! thread that forked, not the stand, and Linux alone has it.
use std::{
    fs::File,
    io::{PipeReader, PipeWriter, Read},
    os::fd::{AsFd, BorrowedFd, OwnedFd},
    process::{Child, ChildStdout, Command, Stdio},
    thread,
};

/// Number of the lifeline's descriptor in a child.
const LIFELINE: &str = "WLR_MANAGER_TEST_LIFELINE";

pub(in crate::manager_runtime) struct Children {
    /// `None` once the children are told to end.
    lifeline: Option<PipeWriter>,
    watched: PipeReader,
    started: Vec<Started>,
}

struct Started {
    exit: OwnedFd,
    /// Held open: a child may write until it ends.
    stdout: Option<ChildStdout>,
}

impl Children {
    pub(in crate::manager_runtime) fn new() -> Self {
        let (watched, lifeline) = std::io::pipe().unwrap();
        Self {
            lifeline: Some(lifeline),
            watched,
            started: Vec::new(),
        }
    }

    /// A command that runs `test` of this executable as a child of the stand;
    /// the test calls [`end_with_the_stand`] first. Whoever spawns it gives
    /// the child to [`Self::adopt`].
    pub(in crate::manager_runtime) fn command(&self, test: &str) -> Command {
        let mut command = this_executable(test);
        let watched = OwnedFd::from(self.watched.try_clone().unwrap());
        let number = wlr_process::supervisor::inherit(&mut command, watched);
        command.env(LIFELINE, number.to_string());
        command
    }

    /// The lifeline for a process that cannot inherit it: reading this file
    /// to its end returns when the stand ends.
    #[cfg(target_os = "linux")]
    pub(in crate::manager_runtime) fn lifeline_path(&self) -> String {
        let stand = std::process::id();
        format!(
            "/proc/{stand}/fd/{}",
            std::os::fd::AsRawFd::as_raw_fd(&self.watched)
        )
    }

    /// Takes a child of [`Self::command`] to wait for when the stand ends.
    pub(in crate::manager_runtime) fn adopt(&mut self, child: &mut Child) {
        self.started.push(Started {
            exit: crate::process_supervisor::exit_handle(child).unwrap(),
            stdout: child.stdout.take(),
        });
    }

    /// What the child adopted last writes.
    pub(in crate::manager_runtime) fn last_stdout(&mut self) -> &mut ChildStdout {
        let last = self.started.last_mut().expect("an adopted child");
        last.stdout.as_mut().expect("a piped child")
    }

    /// Ends every child and returns when all are gone. No limit of its own:
    /// the test runner ends a test that hangs.
    pub(in crate::manager_runtime) fn end(&mut self) {
        drop(self.lifeline.take());
        for child in self.started.drain(..) {
            wait_end(child.exit.as_fd());
        }
    }
}

fn this_executable(test: &str) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", test, "--nocapture"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    command
}

/// In a child of a stand: a command like [`Children::command`] whose process
/// belongs to the same stand and outlives the caller. It inherits the
/// lifeline with the environment.
#[cfg(target_os = "linux")]
pub(in crate::manager_runtime) fn sibling_command(test: &str) -> Command {
    assert!(std::env::var_os(LIFELINE).is_some(), "a child of a stand");
    this_executable(test)
}

impl Drop for Children {
    fn drop(&mut self) {
        self.end();
    }
}

/// Blocks until the child of this exit handle, told to end, has ended. Where
/// a handle can name the child it is also killed first, as a stopped one
/// (SIGSTOP) hears nothing else, and reaped; elsewhere it stays a zombie of
/// the test process.
pub(in crate::manager_runtime) fn wait_end(exit: BorrowedFd<'_>) {
    #[cfg(target_os = "linux")]
    let _ = rustix::process::pidfd_send_signal(exit, rustix::process::Signal::KILL);
    wait_exit(exit);
    // Refused for a child the manager has reaped.
    #[cfg(target_os = "linux")]
    let _ = rustix::process::waitid(
        rustix::process::WaitId::PidFd(exit),
        rustix::process::WaitIdOptions::EXITED,
    );
}

/// Blocks until the process of this exit handle has ended, without reaping it.
pub(in crate::manager_runtime) fn wait_exit(exit: impl AsFd) {
    let mut events = [rustix::event::PollFd::new(
        &exit,
        rustix::event::PollFlags::IN,
    )];
    while let Err(error) = rustix::event::poll(&mut events, None) {
        assert_eq!(error, rustix::io::Errno::INTR);
    }
}

/// In a child of a stand: from now on this process ends with the stand,
/// whatever it is doing.
pub(in crate::manager_runtime) fn end_with_the_stand() {
    let number = std::env::var(LIFELINE).expect("a child of a stand");
    let mut lifeline = File::open(format!("/dev/fd/{number}")).unwrap();
    thread::Builder::new()
        .name("lifeline".into())
        .spawn(move || {
            // Nobody writes: this returns when the last writer is gone.
            let _ = lifeline.read_exact(&mut [0]);
            let _ = rustix::process::kill_process(
                rustix::process::getpid(),
                rustix::process::Signal::KILL,
            );
        })
        .unwrap();
}

#[cfg(target_os = "linux")]
mod tests {
    use super::*;
    use crate::manager_runtime::{
        group_runtime::transitions::seam,
        tests::{CPU_CHILD, CPU_CHILD_MODE, Fixture, await_ready},
    };
    use rustix::process::{Pid, PidfdFlags, Signal, pidfd_open, pidfd_send_signal};
    use std::{
        io::{BufRead, BufReader},
        time::Duration,
    };

    fn pid(id: u32) -> Pid {
        Pid::from_raw(i32::try_from(id).unwrap()).unwrap()
    }

    fn exists(id: u32) -> bool {
        std::path::Path::new(&format!("/proc/{id}")).exists()
    }

    /// Child half of `a_killed_stand_leaves_no_child`: a stand whose child
    /// ignores SIGTERM.
    #[test]
    fn killed_stand() {
        if std::env::var_os(LIFELINE).is_none() {
            return;
        }
        end_with_the_stand();
        let mut fixture = Fixture::new();
        let (worker, _peer) = fixture.hung_worker("A");
        println!("STAND {} {}", worker.owned.id(), fixture.root.display());
        loop {
            thread::park();
        }
    }

    #[test]
    fn a_killed_stand_leaves_no_child() {
        let mut outer = Children::new();
        let mut stand = outer
            .command("manager_runtime::tests::children::tests::killed_stand")
            .spawn()
            .unwrap();
        outer.adopt(&mut stand);
        let line = BufReader::new(outer.last_stdout())
            .lines()
            .map(Result::unwrap)
            .find_map(|line| Some(line.split_once("STAND ")?.1.to_owned()))
            .expect("the stand started its child");
        let (child, root) = line.split_once(' ').unwrap();
        // Pinned while the stand that owns it still runs.
        let child = pidfd_open(pid(child.parse().unwrap()), PidfdFlags::empty()).unwrap();

        stand.kill().unwrap();
        stand.wait().unwrap();
        let gone =
            crate::manager_runtime::readable([child.as_fd()], Duration::from_secs(20)).unwrap();
        if !gone {
            let _ = pidfd_send_signal(&child, Signal::KILL);
        }
        let _ = std::fs::remove_dir_all(root);
        assert!(gone, "the child outlived its killed stand");
    }

    #[test]
    fn a_panicking_test_leaves_no_child() {
        let mut started = 0;
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut fixture = Fixture::new();
            let (worker, _peer) = fixture.hung_worker("A");
            started = worker.owned.id();
            fixture.server.active.insert("A".into(), worker);
            panic!("the test fails");
        }));
        assert!(panicked.is_err());
        assert!(started != 0 && !exists(started));
    }

    /// A process handed in for a launch that never came, and one the test
    /// let go of, are nowhere in the manager.
    #[test]
    fn a_dropped_stand_ends_children_the_manager_never_had() {
        let mut fixture = Fixture::new();
        let (handed_in, _peer) = fixture.hung_worker("A");
        let (forgotten, _peer) = fixture.hung_worker("B");
        let ids = [handed_in.owned.id(), forgotten.owned.id()];
        seam::hand_in_output_candidate(handed_in);
        drop(forgotten);
        assert!(ids.into_iter().all(exists));
        drop(fixture);
        assert!(!ids.into_iter().any(exists), "ended and reaped");
    }

    #[test]
    fn a_dropped_stand_ends_a_stopped_child() {
        use rustix::process::{WaitId, WaitIdOptions, waitid};
        let mut fixture = Fixture::new();
        let (worker, _peer) = fixture.hung_worker("A");
        let id = worker.owned.id();
        rustix::process::kill_process(pid(id), Signal::STOP).unwrap();
        let stopped = WaitIdOptions::STOPPED | WaitIdOptions::NOWAIT;
        waitid(WaitId::Pid(pid(id)), stopped).unwrap();
        drop(fixture);
        assert!(!exists(id));
    }

    /// A child that starts once its stand is gone ends too.
    #[test]
    fn a_child_started_after_the_end_of_the_stand_ends() {
        let mut children = Children::new();
        let mut command = children.command(CPU_CHILD);
        command.env(CPU_CHILD_MODE, "hung");
        children.end();
        let mut child = command.spawn().unwrap();
        children.adopt(&mut child);
        children.end();
        assert!(!exists(child.id()));
    }

    #[test]
    fn a_ready_child_lives_while_its_stand_does() {
        let mut children = Children::new();
        let mut command = children.command(CPU_CHILD);
        let mut child = command.env(CPU_CHILD_MODE, "hung").spawn().unwrap();
        children.adopt(&mut child);
        await_ready(children.last_stdout());
        assert!(child.try_wait().unwrap().is_none());
    }
}
