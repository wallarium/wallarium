//! One supervised worker child, shared by every trusted worker launcher
//! (shader compiler, SceneScript property/text/snapshot/live workers).
//!
//! - The child is the leader of its own process group, so killing the group
//!   reaches anything it may have started.
//! - Its exit is observed without reaping (pidfd on Linux, `kqueue`
//!   `NOTE_EXIT` on macOS, see [`crate::exit_watch`]): while the leader stays
//!   unreaped its PID, and with it the group ID, cannot be reused, so a group
//!   kill can never hit a stranger.
//! - [`Supervised::request_stop`] sends `SIGTERM` to the leader alone.
//!   [`Supervised::exit_fd`] borrows the exit watch descriptor for a caller's
//!   poll loop.
//! - After the leader is reaped the group is never signalled again. A group
//!   signal that failed before the reap is terminal uncertainty: descendants
//!   may survive and nothing can safely be retried.
//! - Reaping is either bounded ([`Supervised::retire_until`],
//!   [`Supervised::try_reap`]) or explicitly blocking
//!   ([`Supervised::kill_and_reap`]); [`Drop`] kills and hands off any child
//!   still awaiting reap to a shared background reaper.
//!
//! - The child inherits no environment from the host: only the variables its
//!   launcher set explicitly on the command (see [`Supervised::spawn`]).
//! - A worker speaking a framed protocol over stdio is spawned with
//!   [`Supervised::spawn_piped`] (stdin and stdout piped, stderr closed) and,
//!   when its launcher polls instead of blocking, switches both pipes to
//!   non-blocking with [`Supervised::set_pipes_nonblocking`]; launchers do not
//!   configure the pipes themselves.
//!
//! The worker kind's [`limits::Profile`](crate::limits::Profile) is applied
//! between fork and exec ([`crate::limits::apply_before_exec`]); the child
//! applies it again itself. On a Unix other than Linux and macOS there is no exit watch, and
//! [`Supervised::spawn`] refuses with [`io::ErrorKind::Unsupported`] before
//! starting anything.

#[cfg(any(test, feature = "test-support"))]
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::{
    fmt, io,
    os::{
        fd::{AsRawFd, BorrowedFd, OwnedFd, RawFd},
        unix::process::CommandExt,
    },
    process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Stdio},
    time::{Duration, Instant},
};

use rustix::{
    fs::{OFlags, fcntl_getfl, fcntl_setfl},
    io::{FdFlags, fcntl_setfd},
    process::{Pid, Signal},
};

use crate::limits::Profile;

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod reaper;
use reaper::Reaper;
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
use unsupported_reaper as reaper;

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod unsupported_reaper {
    use super::{Child, ExitStatus, ExitWatch};

    pub(super) type OnReaped = Box<dyn FnOnce(Option<ExitStatus>) + Send>;

    // Spawning fails before a supervisor can own a reaper on these targets.
    #[derive(Debug)]
    pub(super) enum Reaper {}

    impl Reaper {
        pub(super) fn enqueue(
            &self,
            _child: Child,
            _watch: Option<&mut ExitWatch>,
            _on_reaped: Option<OnReaped>,
        ) {
            match *self {}
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::exit_watch::ExitWatch;

/// Stand-in where the OS has no exit watch: uninhabited, never constructed,
/// because [`Supervised::spawn`] refuses first.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
#[derive(Debug)]
enum ExitWatch {}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
impl ExitWatch {
    fn wait(&mut self, _timeout: Duration) -> io::Result<bool> {
        match *self {}
    }

    fn fd(&self) -> Option<BorrowedFd<'_>> {
        match *self {}
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn unsupported() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "supervised worker child: no exit watch on this platform",
    )
}

/// Retirement of a supervised child was not confirmed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unconfirmed {
    reason: String,
}

impl Unconfirmed {
    /// Why retirement is unconfirmed (diagnostic text).
    #[must_use]
    pub fn reason(&self) -> &str {
        &self.reason
    }
}

impl fmt::Display for Unconfirmed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.reason)
    }
}

impl std::error::Error for Unconfirmed {}

/// A worker child owned until its reap is confirmed.
#[derive(Debug)]
#[must_use = "dropping kills the child without waiting for its reap"]
pub struct Supervised {
    child: Option<Child>,
    pid: Pid,
    watch: ExitWatch,
    reaper: Reaper,
    reaped: Option<ExitStatus>,
    group_signal_sent: bool,
    group_settled: bool,
    /// A group-signal failure not yet tied to a reap.
    signal_error: Option<String>,
    terminal_uncertainty: Option<String>,
    #[cfg(any(test, feature = "test-support"))]
    reap_hold: Option<Arc<AtomicBool>>,
}

/// Keeps only the variables explicitly set on `command`; drops everything it
/// would otherwise inherit from the host (paths, tokens, sockets).
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn clear_inherited_environment(command: &mut Command) {
    let explicit: Vec<_> = command
        .get_envs()
        .filter_map(|(name, value)| Some((name.to_owned(), value?.to_owned())))
        .collect();
    command.env_clear().envs(explicit);
}

/// Hands `descriptor` to the child of `command` under the number it has here, which the
/// returned value names for the child's arguments. The command owns the descriptor: drop
/// the command after the spawn when the host waits for the end of the stream.
#[allow(
    unsafe_code,
    reason = "a descriptor beyond stdio passes to a child only between fork and exec"
)]
pub fn inherit(command: &mut Command, descriptor: OwnedFd) -> RawFd {
    let number = descriptor.as_raw_fd();
    // SAFETY: std runs the closure in the forked child immediately before exec. It makes
    // one async-signal-safe `fcntl` call on a descriptor the closure owns; the error is a
    // raw errno. Nothing allocates or locks after fork.
    unsafe {
        command.pre_exec(move || Ok(fcntl_setfd(&descriptor, FdFlags::empty())?));
    }
    number
}

impl Supervised {
    /// Spawns `command` as the leader of a new process group, confined by
    /// `profile` before exec, and starts watching its exit. The command's
    /// program, arguments and stdio are the caller's. Nothing of the host's
    /// environment is inherited: the child sees exactly the variables the
    /// caller set on `command` with `env` (its allowlist), and no others.
    ///
    /// # Errors
    /// Spawn failure, including failure to start the reaper or a limit the
    /// kernel refused before exec. Returns [`io::ErrorKind::Unsupported`]
    /// where the OS has no exit watch (nothing is started). If watch setup
    /// fails after spawn, kills the group and tries to reap before returning
    /// the error. Any outstanding reap goes to the background reaper.
    pub fn spawn(command: &mut Command, profile: &'static Profile) -> io::Result<Self> {
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (command, profile);
            Err(unsupported())
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let reaper = Reaper::start()?;
            clear_inherited_environment(command);
            crate::limits::apply_before_exec(command.process_group(0), profile);
            let mut child = command.spawn()?;
            let pid = Pid::from_child(&child);
            match ExitWatch::new(&child) {
                Ok(watch) => Ok(Self {
                    child: Some(child),
                    pid,
                    watch,
                    reaper,
                    reaped: None,
                    group_signal_sent: false,
                    group_settled: false,
                    signal_error: None,
                    terminal_uncertainty: None,
                    #[cfg(any(test, feature = "test-support"))]
                    reap_hold: None,
                }),
                Err(error) => {
                    // Unreaped, so the group ID is still this child's.
                    if rustix::process::kill_process_group(pid, Signal::KILL).is_err() {
                        let _ = child.kill();
                    }
                    if child.wait().is_err() {
                        reaper.enqueue(child, None, None);
                    }
                    Err(error)
                }
            }
        }
    }

    /// [`Supervised::spawn`] for a worker that talks over stdio: stdin and
    /// stdout piped, stderr closed (a worker's diagnostics never reach the
    /// host's terminal or logs unbounded).
    ///
    /// # Errors
    /// As [`Supervised::spawn`].
    pub fn spawn_piped(command: &mut Command, profile: &'static Profile) -> io::Result<Self> {
        Self::spawn(
            command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null()),
            profile,
        )
    }

    /// Switches the piped stdin and stdout to non-blocking, for a launcher
    /// that polls the child from its own loop. Both pipes must be piped and
    /// not taken. On error the child keeps running and stays owned: the
    /// caller retires it as after any other setup failure.
    ///
    /// # Errors
    /// [`io::ErrorKind::NotConnected`] when either pipe is missing (not piped
    /// or taken); the `fcntl` error otherwise.
    pub fn set_pipes_nonblocking(&mut self) -> io::Result<()> {
        let missing = || io::Error::new(io::ErrorKind::NotConnected, "worker pipe is not piped");
        let child = self.child_mut();
        let stdin = child.stdin.as_ref().ok_or_else(missing)?;
        let stdout = child.stdout.as_ref().ok_or_else(missing)?;
        fcntl_setfl(stdin, fcntl_getfl(stdin)? | OFlags::NONBLOCK)?;
        fcntl_setfl(stdout, fcntl_getfl(stdout)? | OFlags::NONBLOCK)?;
        Ok(())
    }

    /// Borrows the descriptor used by [`Self::wait_exit`] for a poll loop.
    /// It becomes readable on exit and stays readable after reap. Only poll
    /// the descriptor, since reading events with `kevent` drains the queue
    /// on macOS.
    ///
    /// `None` means the exit is already known without a descriptor and
    /// [`Self::wait_exit`] returns `true` immediately.
    #[must_use]
    pub fn exit_fd(&self) -> Option<BorrowedFd<'_>> {
        self.watch.fd()
    }

    /// Waits up to `timeout` for the child to exit, without reaping it.
    /// True once it has exited (sticky). May return false early (`EINTR`).
    ///
    /// # Errors
    /// The exit watch failed; the child is then unobservable and the caller
    /// should retire it.
    pub fn wait_exit(&mut self, timeout: Duration) -> io::Result<bool> {
        if self.reaped.is_some() {
            return Ok(true);
        }
        self.watch.wait(timeout)
    }

    /// Requests a graceful stop by sending `SIGTERM` to the leader alone.
    /// Succeeds if the leader was already reaped or its PID is absent.
    ///
    /// # Errors
    /// The signal failed with an error other than `ESRCH`, such as `EPERM`.
    pub fn request_stop(&mut self) -> io::Result<()> {
        if self.reaped.is_some() {
            return Ok(());
        }
        // We still own the unreaped child. Only Drop or the consuming
        // reap_in_background can hand it to the reaper, so its PID stays
        // reserved even if the child has already exited.
        match rustix::process::kill_process(self.pid, Signal::TERM) {
            Ok(()) | Err(rustix::io::Errno::SRCH) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    /// Kills the child's process group, at most once and never after the
    /// leader was reaped. On failure falls back to killing the leader alone
    /// and records the failure: the reap that follows becomes terminal
    /// uncertainty. Never waits.
    pub fn kill(&mut self) {
        if self.reaped.is_some() || self.group_settled || self.signal_error.is_some() {
            return;
        }
        // The leader is unreaped here, so its PID still names our group.
        match rustix::process::kill_process_group(self.pid, Signal::KILL) {
            Ok(()) => {
                self.group_signal_sent = true;
                self.group_settled = true;
            }
            Err(rustix::io::Errno::SRCH) => self.group_settled = true,
            Err(error) => {
                let _ = self.child_mut().kill();
                self.signal_error = Some(format!("group signal: {error}"));
            }
        }
    }

    /// Reaps the child if it has exited, without waiting.
    ///
    /// # Errors
    /// `waitpid` failed.
    pub fn try_reap(&mut self) -> io::Result<Option<ExitStatus>> {
        if let Some(status) = self.reaped {
            return Ok(Some(status));
        }
        if self.reap_held() {
            return Ok(None);
        }
        let status = self.child_mut().try_wait()?;
        if let Some(status) = status {
            self.record_reap(status);
        }
        Ok(status)
    }

    /// Kills the group and polls for the reap until `deadline`.
    ///
    /// # Errors
    /// [`Unconfirmed`] when the child is not reaped by the deadline, `waitpid`
    /// failed, or the group signal failed before the reap (sticky: every later
    /// call reports it again and nothing is signalled).
    pub fn retire_until(&mut self, deadline: Instant) -> Result<ExitStatus, Unconfirmed> {
        if let Some(reason) = &self.terminal_uncertainty {
            return Err(Unconfirmed {
                reason: reason.clone(),
            });
        }
        if let Some(status) = self.reaped {
            return Ok(status);
        }
        self.kill();
        loop {
            match self.try_reap() {
                Ok(Some(status)) => {
                    return match &self.terminal_uncertainty {
                        Some(reason) => Err(Unconfirmed {
                            reason: reason.clone(),
                        }),
                        None => Ok(status),
                    };
                }
                Ok(None) => (),
                Err(error) => {
                    return Err(Unconfirmed {
                        reason: format!("child reap: {error}"),
                    });
                }
            }
            if Instant::now() >= deadline {
                return Err(Unconfirmed {
                    reason: match &self.signal_error {
                        Some(reason) => {
                            format!("{reason}; direct child not reaped before retirement deadline")
                        }
                        None => "direct child not reaped before retirement deadline".into(),
                    },
                });
            }
            std::thread::sleep(
                Duration::from_millis(5).min(deadline.saturating_duration_since(Instant::now())),
            );
        }
    }

    /// Kills the group and blocks until the child is reaped.
    ///
    /// # Errors
    /// `waitpid` failed.
    pub fn kill_and_reap(&mut self) -> io::Result<ExitStatus> {
        if let Some(status) = self.reaped {
            return Ok(status);
        }
        self.kill();
        while self.reap_held() {
            std::thread::sleep(Duration::from_millis(1));
        }
        let status = self.child_mut().wait()?;
        self.record_reap(status);
        Ok(status)
    }

    /// Kills the group and reaps the child if it has already exited.
    pub fn retire_nonblocking(&mut self) {
        if self.reaped.is_some() {
            return;
        }
        self.kill();
        let _ = self.try_reap();
    }

    /// Kills the group and transfers ownership for asynchronous reap.
    /// A group signal failure is reported as [`Unconfirmed`] regardless of
    /// the leader's wait result. Otherwise, `on_reaped` receives the exit
    /// status, or `None` if the OS reports no waitable child. After a
    /// synchronous reap, the callback runs on the calling thread. The
    /// callback must return promptly so other children can be reaped.
    pub fn reap_in_background(
        mut self,
        on_reaped: impl FnOnce(Result<Option<ExitStatus>, Unconfirmed>) + Send + 'static,
    ) {
        if let Some(status) = self.reaped {
            on_reaped(match self.terminal_uncertainty.take() {
                Some(reason) => Err(Unconfirmed { reason }),
                None => Ok(Some(status)),
            });
        } else {
            self.kill();
            let signal_error = self.signal_error.take();
            self.handoff(Some(Box::new(move |status| {
                on_reaped(match signal_error {
                    Some(reason) => Err(Unconfirmed { reason }),
                    None => Ok(status),
                });
            })));
        }
    }

    /// The child's process ID (also its process group ID).
    #[must_use]
    pub fn id(&self) -> u32 {
        self.pid.as_raw_pid() as u32
    }

    /// The exit status once the child is reaped.
    #[must_use]
    pub fn reaped(&self) -> Option<ExitStatus> {
        self.reaped
    }

    /// True once a kill reached the child's group.
    #[must_use]
    pub fn group_signal_sent(&self) -> bool {
        self.group_signal_sent
    }

    /// Why the child was reaped with its group possibly still alive.
    #[must_use]
    pub fn terminal_uncertainty(&self) -> Option<&str> {
        self.terminal_uncertainty.as_deref()
    }

    /// The child's stdin pipe, if piped and not taken.
    pub fn stdin_mut(&mut self) -> Option<&mut ChildStdin> {
        self.child_mut().stdin.as_mut()
    }

    /// The child's stdout pipe, if piped and not taken.
    pub fn stdout_mut(&mut self) -> Option<&mut ChildStdout> {
        self.child_mut().stdout.as_mut()
    }

    /// The child's stderr pipe, if piped and not taken.
    pub fn stderr_mut(&mut self) -> Option<&mut ChildStderr> {
        self.child_mut().stderr.as_mut()
    }

    /// Takes (or, by dropping the result, closes) the stdin pipe.
    pub fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.child_mut().stdin.take()
    }

    /// Takes (or, by dropping the result, closes) the stdout pipe.
    pub fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.child_mut().stdout.take()
    }

    /// Test support: leaves the child alive during retirement so it can exit
    /// under the test's control after the bounded reap attempt.
    #[cfg(all(target_os = "linux", any(test, feature = "test-support")))]
    #[doc(hidden)]
    pub fn skip_group_kill_for_test(&mut self) {
        self.group_settled = true;
    }

    /// Test support: defers reaping by this supervisor until `release` is true.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn hold_reap_for_test(&mut self, release: Arc<AtomicBool>) {
        self.reap_hold = Some(release);
    }

    fn reap_held(&self) -> bool {
        #[cfg(any(test, feature = "test-support"))]
        {
            self.reap_hold
                .as_ref()
                .is_some_and(|release| !release.load(Ordering::Acquire))
        }
        #[cfg(not(any(test, feature = "test-support")))]
        {
            false
        }
    }

    /// Test support: records a failed group signal before the leader's reap.
    #[cfg(all(target_os = "linux", any(test, feature = "test-support")))]
    #[doc(hidden)]
    pub fn simulate_group_signal_failure(&mut self, reason: &str) {
        assert!(self.reaped.is_none(), "simulation needs an unreaped child");
        self.signal_error = Some(reason.into());
    }

    /// Test support: turns an already reaped child into the terminal state a
    /// failed group signal followed by a reap leaves behind.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn simulate_terminal_uncertainty(&mut self, reason: &str) {
        assert!(self.reaped.is_some(), "simulation needs a reaped child");
        self.group_settled = false;
        self.group_signal_sent = false;
        self.terminal_uncertainty = Some(reason.into());
    }

    fn record_reap(&mut self, status: ExitStatus) {
        self.reaped = Some(status);
        if let Some(reason) = self.signal_error.take() {
            self.terminal_uncertainty = Some(reason);
        }
    }

    fn child_mut(&mut self) -> &mut Child {
        self.child
            .as_mut()
            .expect("supervisor still owns its child")
    }

    fn handoff(&mut self, on_reaped: Option<reaper::OnReaped>) {
        let child = self.child.take().expect("supervisor still owns its child");
        self.reaper.enqueue(child, Some(&mut self.watch), on_reaped);
    }
}

impl Drop for Supervised {
    fn drop(&mut self) {
        if self.child.is_some() {
            self.retire_nonblocking();
            if self.reaped.is_none() {
                self.handoff(None);
            }
        }
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
#[path = "supervisor_tests.rs"]
mod tests;

#[cfg(all(test, target_os = "linux"))]
mod reap_hold_tests {
    use super::*;
    use std::{os::unix::process::ExitStatusExt, path::Path};

    #[test]
    fn retire_until_preserves_the_unreaped_child_until_the_gate_opens() {
        static PROFILE: Profile = Profile {
            limits: &[],
            no_new_privs: false,
        };
        let mut child = Supervised::spawn(Command::new("/bin/sleep").arg("30"), &PROFILE).unwrap();
        let release = Arc::new(AtomicBool::new(false));
        child.hold_reap_for_test(Arc::clone(&release));
        let proc_dir = format!("/proc/{}", child.id());

        let deadline = Instant::now() + Duration::from_millis(100);
        let retired = child.retire_until(deadline);
        assert!(retired.is_err());
        assert!(Instant::now() >= deadline);
        assert_eq!(child.reaped(), None);
        assert!(child.wait_exit(Duration::from_secs(2)).unwrap());
        assert!(Path::new(&proc_dir).exists());

        release.store(true, Ordering::Release);
        let status = child.try_reap().unwrap().unwrap();
        assert_eq!(status.signal(), Some(Signal::KILL.as_raw()));
        assert_eq!(child.reaped(), Some(status));
        assert!(!Path::new(&proc_dir).exists());
    }
}
