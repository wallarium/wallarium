//! Event-driven exit of an owned, unreaped child: a pidfd on Linux, `kqueue`
//! `EVFILT_PROC`/`NOTE_EXIT` on macOS. Both expose the same [`ExitWatch`]
//! (`new`, `wait`, `fd`); other systems have none.
//!
//! The watch never reaps: the caller keeps the child unreaped while it waits,
//! so the PID cannot be reused, then kills the group and reaps it itself.
//!
//! `ExitWatch::fd` borrows the descriptor used by `wait` for an external
//! poll loop. The standalone `exit_fd` opens an owned descriptor for callers
//! without a watch. On macOS both use the same queue registration. After
//! registration, callers only poll the queue so its exit event stays pending.
//!
//! [`ExitWatch::of_pid`] watches a process that is not the caller's child (the
//! manager at the other end of a control socket). Nothing pins its PID there:
//! the caller must prove the process was alive after the watch was set up (for
//! example, the same connection answered afterwards). A PID reused before that
//! makes the watch follow another process, which can only delay an exit, never
//! report one that did not happen.
//!
//! Registration race (XNU `xnu-12377.121.6`): `filt_procattach`
//! (`bsd/kern/kern_event.c`) looks the PID up with `proc_find`, which fails
//! once exit has started draining references (`proc_refdrain`,
//! `bsd/kern/kern_exit.c:2366`), and `NOTE_EXIT` is posted later in the same
//! exit (`kern_exit.c:2703`). So a registration either attaches before
//! `NOTE_EXIT` and receives it, or fails with `ESRCH`; for our own unreaped
//! child `ESRCH` can only mean it is already exiting. **[not verified on a Mac]**

#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::{
    io,
    os::fd::{AsFd, BorrowedFd},
    time::Duration,
};

use rustix::io::Errno;

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn poll_readable(fd: BorrowedFd<'_>, timeout: Duration) -> io::Result<bool> {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};

    let timeout = Timespec::try_from(timeout).map_err(|_| Errno::INVAL)?;
    let mut fds = [PollFd::from_borrowed_fd(fd, PollFlags::IN)];
    match poll(&mut fds, Some(&timeout)) {
        Ok(_) => Ok(fds[0].revents().contains(PollFlags::IN)),
        Err(Errno::INTR) => Ok(false),
        Err(errno) => Err(errno.into()),
    }
}

/// What registering for a child's exit established.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Registration {
    /// Attached; `NOTE_EXIT` will be delivered.
    Watching,
    /// The child had already begun exiting before the attach.
    AlreadyExited,
}

/// Classifies the result of the `EV_ADD` registration for an owned child.
///
/// # Errors
/// Any error other than `ESRCH` (for example `ENOMEM`): the exit cannot be
/// observed and the caller must treat the child as unsupervised.
pub fn classify_registration(result: Result<(), Errno>) -> Result<Registration, Errno> {
    match result {
        Ok(()) => Ok(Registration::Watching),
        Err(Errno::SRCH) => Ok(Registration::AlreadyExited),
        Err(errno) => Err(errno),
    }
}

/// A one-child exit watch: a pidfd, readable once the process has exited
/// (whether or not it is reaped). `pidfd_open` on our own unreaped child
/// cannot name another process, so there is no registration race.
#[cfg(target_os = "linux")]
#[derive(Debug)]
pub struct ExitWatch {
    /// `None` once `pidfd_open` found no such process (already exited).
    pidfd: Option<std::os::fd::OwnedFd>,
    exited: bool,
}

#[cfg(target_os = "linux")]
impl ExitWatch {
    /// Opens a pidfd for `child`, which must be the caller's own child that
    /// nobody has reaped yet.
    ///
    /// # Errors
    /// `pidfd_open` failed (for example `ENOSYS` before Linux 5.3): the exit
    /// cannot be observed and the caller must not run the child.
    pub fn new(child: &std::process::Child) -> std::io::Result<Self> {
        Self::of_pid(rustix::process::Pid::from_child(child))
    }

    /// Opens a pidfd for `pid`, any process this user may see; `ESRCH` (no
    /// such process now) reads as exited, as on macOS. For a non-child the
    /// caller must prove the process was alive after this call (module
    /// documentation). An unreaped child is never `ESRCH`.
    ///
    /// # Errors
    /// `pidfd_open` failed otherwise (for example `ENOSYS` before Linux 5.3).
    pub fn of_pid(pid: rustix::process::Pid) -> std::io::Result<Self> {
        match rustix::process::pidfd_open(pid, rustix::process::PidfdFlags::empty()) {
            Ok(pidfd) => Ok(Self {
                pidfd: Some(pidfd),
                exited: false,
            }),
            Err(Errno::SRCH) => Ok(Self {
                pidfd: None,
                exited: true,
            }),
            Err(errno) => Err(errno.into()),
        }
    }

    /// Transfers the watch to the reaper with the child it already pins.
    pub(crate) fn take_pidfd(&mut self) -> Option<std::os::fd::OwnedFd> {
        self.pidfd.take()
    }

    /// Borrows the descriptor for polling. It stays readable once the child
    /// exits, including after reap. Only poll the descriptor.
    ///
    /// Returns `None` when the exit is known without a pidfd or the pidfd was
    /// transferred to the reaper.
    #[must_use]
    pub fn fd(&self) -> Option<BorrowedFd<'_>> {
        self.pidfd.as_ref().map(AsFd::as_fd)
    }

    /// Waits up to `timeout`; true once the child has exited (sticky).
    ///
    /// # Errors
    /// `poll` failure other than `EINTR` (which reports "not yet").
    pub fn wait(&mut self, timeout: Duration) -> io::Result<bool> {
        let (false, Some(pidfd)) = (self.exited, &self.pidfd) else {
            return Ok(true);
        };
        self.exited = poll_readable(pidfd.as_fd(), timeout)?;
        Ok(self.exited)
    }
}

/// A one-child exit watch: a `kqueue` whose exit event stays pending even
/// after `wait` or reap. The queue is only polled after registration.
#[cfg(target_os = "macos")]
#[derive(Debug)]
pub struct ExitWatch {
    queue: std::os::fd::OwnedFd,
}

#[cfg(target_os = "macos")]
impl ExitWatch {
    /// Registers for the exit of `child`, which must be the caller's own child
    /// that nobody has reaped yet (so its PID cannot belong to another
    /// process).
    ///
    /// # Errors
    /// `kqueue` creation or a registration error other than `ESRCH`.
    pub fn new(child: &std::process::Child) -> std::io::Result<Self> {
        Self::of_pid(rustix::process::Pid::from_child(child))
    }

    /// Registers for the exit of `pid`, any process this user may see; `ESRCH`
    /// (no such process, or one already exiting) reads as exited. For a
    /// non-child the caller must prove the process was alive after this call
    /// (module documentation). `NOTE_EXIT` alone, without `NOTE_EXITSTATUS`,
    /// does not require being the parent (`filt_procattach`).
    /// **[not verified on a Mac]**
    ///
    /// # Errors
    /// `kqueue` creation or a registration error other than `ESRCH`.
    pub fn of_pid(pid: rustix::process::Pid) -> std::io::Result<Self> {
        Ok(Self {
            queue: exit_queue(pid)?,
        })
    }

    /// Borrows the queue, which stays readable once the child exits, including
    /// after reap. Only poll the descriptor. Calling `kevent` can drain it.
    #[must_use]
    pub fn fd(&self) -> Option<BorrowedFd<'_>> {
        Some(self.queue.as_fd())
    }

    /// Waits up to `timeout`; true once the child has exited (sticky).
    ///
    /// # Errors
    /// `poll` failure other than `EINTR` (which reports "not yet").
    pub fn wait(&mut self, timeout: Duration) -> io::Result<bool> {
        poll_readable(self.queue.as_fd(), timeout)
    }
}

/// A descriptor of an owned, unreaped child that becomes readable once the
/// child exits and **stays** readable (also after the child is reaped): for a
/// poll loop that only polls it and never reads it. Linux: a pidfd. macOS: a
/// `kqueue` with `EVFILT_PROC`/`NOTE_EXIT`; a child that already began exiting
/// (`ESRCH`, see the module documentation) gets a triggered `EVFILT_USER`
/// instead, so the descriptor is readable at once. A pending event stays
/// queued until `kevent` retrieves it, and nobody does.
/// **[not verified on a Mac]**
///
/// # Errors
/// Linux: `pidfd_open` failed (an unreaped child is never `ESRCH`). macOS:
/// `kqueue` creation or a registration error other than `ESRCH`.
#[cfg(target_os = "linux")]
pub fn exit_fd(child: rustix::process::Pid) -> std::io::Result<std::os::fd::OwnedFd> {
    Ok(rustix::process::pidfd_open(
        child,
        rustix::process::PidfdFlags::empty(),
    )?)
}

/// See the Linux variant.
///
/// # Errors
/// `kqueue` creation or a registration error other than `ESRCH`.
#[cfg(target_os = "macos")]
pub fn exit_fd(child: rustix::process::Pid) -> std::io::Result<std::os::fd::OwnedFd> {
    exit_queue(child)
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
fn exit_queue(pid: rustix::process::Pid) -> io::Result<std::os::fd::OwnedFd> {
    use rustix::event::kqueue::{
        Event, EventFilter, EventFlags, ProcessEvents, UserDefinedFlags, UserFlags, kevent, kqueue,
    };

    let queue = kqueue()?;
    let submit = |change: Event| -> Result<(), Errno> {
        let mut none: [Event; 0] = [];
        // SAFETY: the change names a process or user filter, never a file
        // descriptor the kqueue could outlive; the event list is empty, so a
        // registration error is the return value (kevent(2)); the zero
        // timeout keeps the call from blocking.
        unsafe { kevent(&queue, &[change], &mut none[..], Some(Duration::ZERO)) }.map(|_| ())
    };
    let exit = Event::new(
        EventFilter::Proc {
            pid,
            flags: ProcessEvents::EXIT,
        },
        EventFlags::ADD | EventFlags::ONESHOT,
        std::ptr::null_mut(),
    );
    if classify_registration(submit(exit))? == Registration::AlreadyExited {
        // EV_ADD then NOTE_TRIGGER in one change: the queue holds a pending
        // user event and polls readable from now on.
        submit(Event::new(
            EventFilter::User {
                ident: 0,
                flags: UserFlags::TRIGGER,
                user_flags: UserDefinedFlags::new(0),
            },
            EventFlags::ADD,
            std::ptr::null_mut(),
        ))?;
    }
    Ok(queue)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_watch_fd_stays_readable_after_wait() {
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("30")
            .stdin(std::process::Stdio::null())
            .spawn()
            .expect("spawn sleep");
        let mut watch = ExitWatch::new(&child).expect("watch");
        let fd = watch.fd().expect("own unreaped child has a descriptor");
        let ready_before_exit = poll_readable(fd, Duration::from_millis(50)).expect("poll");
        child.kill().expect("kill our own child by its handle");
        let saw_exit = watch.wait(Duration::from_secs(5)).expect("wait");
        let fd = watch.fd().expect("watch retains its descriptor");
        let ready_after_wait = poll_readable(fd, Duration::ZERO).expect("poll after wait");
        let ready_again = poll_readable(fd, Duration::ZERO).expect("poll again");
        child.wait().expect("reap");

        assert!(!ready_before_exit, "a live child is not readable");
        assert!(saw_exit, "wait observes the exit");
        assert!(ready_after_wait, "wait does not drain readiness");
        assert!(ready_again, "polling does not drain readiness");
        assert!(poll_readable(fd, Duration::ZERO).expect("poll after reap"));
    }

    /// A watch by PID (the non-child constructor) sees a live process as alive
    /// and its exit once it happens; run on Linux and macOS.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_watch_by_pid_sees_the_exit() {
        use std::time::Duration;

        let mut child = std::process::Command::new("/bin/sleep")
            .arg("30")
            .stdin(std::process::Stdio::null())
            .spawn()
            .expect("spawn sleep");
        let mut watch = ExitWatch::of_pid(rustix::process::Pid::from_child(&child)).expect("watch");
        assert!(!watch.wait(Duration::from_millis(50)).expect("wait"));
        child.kill().expect("kill our own child by its handle");
        assert!(watch.wait(Duration::from_secs(5)).expect("wait"));
        assert!(watch.wait(Duration::ZERO).expect("sticky"), "stays exited");
        child.wait().expect("reap");
        // Reaped: no process has the PID now (not reused this fast in practice),
        // and a new watch reads that as exited.
        let mut gone = ExitWatch::of_pid(rustix::process::Pid::from_child(&child))
            .expect("no such process is not an error");
        assert!(gone.wait(Duration::ZERO).expect("wait"));
    }

    /// The exit descriptor of an owned child polls readable once the child
    /// exits and stays readable after it is reaped (the manager's poll loop
    /// relies on both).
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn exit_fd_turns_readable_on_exit_and_stays_readable_after_reap() {
        use rustix::event::{PollFd, PollFlags, Timespec, poll};

        let readable = |fd: &std::os::fd::OwnedFd, millis: i64| {
            let mut fds = [PollFd::new(fd, PollFlags::IN)];
            let timeout = Timespec {
                tv_sec: millis / 1000,
                tv_nsec: (millis % 1000) * 1_000_000,
            };
            poll(&mut fds, Some(&timeout)).expect("poll") == 1
                && fds[0].revents().contains(PollFlags::IN)
        };
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("30")
            .stdin(std::process::Stdio::null())
            .spawn()
            .expect("spawn sleep");
        let fd = exit_fd(rustix::process::Pid::from_child(&child)).expect("exit fd");
        assert!(!readable(&fd, 50), "a live child is not readable");
        child.kill().expect("kill our own child by its handle");
        assert!(readable(&fd, 5000), "readable once the child exited");
        child.wait().expect("reap");
        assert!(readable(&fd, 0), "still readable after the reap");
        assert!(readable(&fd, 0), "polling does not drain it");
    }

    /// Kills our own child and waits until a first watch reports its exit,
    /// without reaping it: the child is a zombie afterwards.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn zombie() -> std::process::Child {
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("30")
            .stdin(std::process::Stdio::null())
            .spawn()
            .expect("spawn sleep");
        let mut first = ExitWatch::new(&child).expect("watch");
        child.kill().expect("kill our own child by its handle");
        assert!(
            first.wait(std::time::Duration::from_secs(5)).expect("wait"),
            "the child exited"
        );
        child
    }

    /// The order the manager relies on: register, the child exits, it is
    /// reaped, and only then the watch is asked (the event was never
    /// retrieved before the reap). macOS: the unread `NOTE_EXIT` must survive
    /// the reap (review finding on `proc_knote_drain`).
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn an_unread_exit_survives_the_reap() {
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("30")
            .stdin(std::process::Stdio::null())
            .spawn()
            .expect("spawn sleep");
        let mut watch = ExitWatch::new(&child).expect("watch");
        child.kill().expect("kill our own child by its handle");
        child.wait().expect("reap before the watch is asked");
        assert!(watch.wait(std::time::Duration::from_secs(5)).expect("wait"));
    }

    /// Registering on a child that has exited but is not reaped (a zombie)
    /// reports the exit at once: on macOS that is the `ESRCH` path, on Linux a
    /// pidfd of a zombie is readable. A registration that attached to the
    /// zombie without an event would wait forever.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_watch_registered_on_a_zombie_reports_the_exit() {
        let mut child = zombie();
        let mut watch = ExitWatch::new(&child).expect("watch on a zombie");
        assert!(watch.wait(std::time::Duration::ZERO).expect("wait"));
        child.wait().expect("reap");
    }

    /// The poll-loop handle on a zombie is readable at once (macOS: the
    /// triggered `EVFILT_USER` after `ESRCH`) and stays readable after the reap.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn exit_fd_on_a_zombie_is_readable_at_once() {
        use rustix::event::{PollFd, PollFlags, Timespec, poll};

        let readable = |fd: &std::os::fd::OwnedFd| {
            let mut fds = [PollFd::new(fd, PollFlags::IN)];
            let zero = Timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            poll(&mut fds, Some(&zero)).expect("poll") == 1
                && fds[0].revents().contains(PollFlags::IN)
        };
        let mut child = zombie();
        let fd = exit_fd(rustix::process::Pid::from_child(&child)).expect("exit fd on a zombie");
        assert!(readable(&fd), "readable without waiting");
        child.wait().expect("reap");
        assert!(readable(&fd), "still readable after the reap");
    }

    /// A real non-child: the grandchild a shell starts in the background.
    /// `of_pid` must see its exit without being its parent (macOS: `NOTE_EXIT`
    /// without `NOTE_EXITSTATUS` needs no kinship).
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_watch_by_pid_sees_the_exit_of_a_process_that_is_not_our_child() {
        use std::io::BufRead;

        let mut shell = std::process::Command::new("/bin/sh")
            .args(["-c", "/bin/sleep 30 & echo $!; wait"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("spawn shell");
        let mut line = String::new();
        std::io::BufReader::new(shell.stdout.take().expect("stdout"))
            .read_line(&mut line)
            .expect("grandchild PID");
        let raw: i32 = line.trim().parse().expect("a PID");
        let grandchild = rustix::process::Pid::from_raw(raw).expect("nonzero PID");
        let mut watch = ExitWatch::of_pid(grandchild).expect("watch a non-child");
        assert!(
            !watch
                .wait(std::time::Duration::from_millis(50))
                .expect("wait")
        );
        // The shell waits for it, so the PID is not reaped (or reused) before
        // the kill: it names the grandchild.
        rustix::process::kill_process(grandchild, rustix::process::Signal::KILL)
            .expect("kill the grandchild");
        assert!(watch.wait(std::time::Duration::from_secs(5)).expect("wait"));
        shell.wait().expect("reap the shell");
    }

    #[test]
    fn esrch_means_already_exited_and_other_errors_stay_errors() {
        assert_eq!(classify_registration(Ok(())), Ok(Registration::Watching));
        assert_eq!(
            classify_registration(Err(Errno::SRCH)),
            Ok(Registration::AlreadyExited)
        );
        for errno in [Errno::NOMEM, Errno::ACCESS, Errno::INVAL, Errno::NOTSUP] {
            assert_eq!(classify_registration(Err(errno)), Err(errno));
        }
    }
}
