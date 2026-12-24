//! Process termination requests routed through ordinary presenter retirement.

use anyhow::{Context, Result};
use signal_hook::{
    SigId,
    consts::signal::{SIGINT, SIGTERM},
};
use std::{
    io::{ErrorKind, Read},
    net::Shutdown,
    os::unix::net::UnixStream,
    sync::{Arc, Condvar, MutexGuard, atomic::AtomicBool},
    thread::JoinHandle,
    time::{Duration, Instant},
};
use wlr_platform::StopToken;

/// Keeps both actions installed until the live command has finished cleanup.
pub(crate) struct Registration {
    actions: Vec<SigId>,
    /// Only [`install`]'s registration relays its flag to `StopToken::stop`.
    relay: Option<Relay>,
}

impl Drop for Registration {
    fn drop(&mut self) {
        for action in self.actions.drain(..) {
            signal_hook::low_level::unregister(action);
        }
        // After the actions: no signal can write once the relay retires.
        drop(self.relay.take());
    }
}

/// The thread that turns each signal byte into `StopToken::stop`, which a
/// signal action may not call (it locks): the stop then wakes the registered
/// owner and the sleeping platform loop instead of waiting for a poll.
struct Relay {
    /// Kept to end the relay: shutting its writing down ends the reads.
    wake: UnixStream,
    thread: Option<JoinHandle<()>>,
}

impl Relay {
    /// Starts the relay for `stop`; returns it with the endpoint the signal
    /// actions write to.
    fn start(stop: StopToken) -> Result<(Self, UnixStream)> {
        let (wake, mut read) = UnixStream::pair().context("creating termination relay")?;
        let signal = wake.try_clone().context("cloning termination relay")?;
        let thread = std::thread::Builder::new()
            .name("termination-relay".into())
            .spawn(move || {
                let mut bytes = [0; 16];
                loop {
                    // Blocks without a timeout: a signal byte or the retirement wakes it.
                    match read.read(&mut bytes) {
                        Ok(0) => return,
                        Ok(_) => stop.stop(),
                        Err(error) if error.kind() == ErrorKind::Interrupted => {}
                        Err(error) => {
                            eprintln!("termination relay stopped: {error}");
                            return;
                        }
                    }
                }
            })
            .context("starting termination relay")?;
        Ok((
            Self {
                wake,
                thread: Some(thread),
            },
            signal,
        ))
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        // Ends the relay's read once it has drained the bytes already sent.
        if let Err(error) = self.wake.shutdown(Shutdown::Write) {
            // The relay would never see the end: leave it blocked (it holds
            // only its socket and a token) rather than hang cleanup on a join.
            eprintln!("termination relay not retired: {error}");
            return;
        }
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            eprintln!("termination relay panicked");
        }
    }
}

/// Installs before native resources are created; partial installation rolls back.
/// Each signal sets the flag, then the relay thread calls `StopToken::stop`,
/// which wakes the registered owner and the sleeping platform loop.
///
/// Call before cloning or sharing the token: installation replaces its flag.
/// The live entry points pass fresh RunOptions before handing them to the loop.
pub(crate) fn install(stop: &mut StopToken) -> Result<Registration> {
    let flag = Arc::new(AtomicBool::new(stop.is_stopped()));
    let token = StopToken::from_shared_flag(Arc::clone(&flag));
    let (relay, signal_wake) = Relay::start(token.clone())?;
    let mut registration = Registration {
        actions: Vec::with_capacity(4),
        relay: Some(relay),
    };
    for signal in [SIGINT, SIGTERM] {
        // Registration allocates here, not in the signal action. The library's
        // action only stores true; repeated signals never bypass normal cleanup.
        registration.actions.push(
            signal_hook::flag::register(signal, Arc::clone(&flag))
                .with_context(|| format!("installing termination signal {signal}"))?,
        );
        // Registered after the flag: actions run in order, so the relay sees it set.
        registration.actions.push(
            signal_hook::low_level::pipe::register(
                signal,
                signal_wake
                    .try_clone()
                    .context("cloning termination relay endpoint")?,
            )
            .with_context(|| format!("installing termination relay for {signal}"))?,
        );
    }
    *stop = token;
    Ok(registration)
}

/// Records SIGINT/SIGTERM received from now on. Installed by the manager once
/// its stop has been observed, so every signal it records is a repeated
/// request: the owner shortens its graceful wait and escalates. The first
/// registration stays installed; this one only adds a second flag.
pub(crate) fn install_urgent() -> Result<(Registration, StopToken)> {
    let flag = Arc::new(AtomicBool::new(false));
    let mut registration = Registration {
        actions: Vec::with_capacity(2),
        relay: None,
    };
    for signal in [SIGINT, SIGTERM] {
        registration.actions.push(
            signal_hook::flag::register(signal, Arc::clone(&flag))
                .with_context(|| format!("installing repeated termination signal {signal}"))?,
        );
    }
    Ok((registration, StopToken::from_shared_flag(flag)))
}

/// How often [`wait_until_urgent`] looks at the urgent flag: the signal
/// handler only stores it, so there is no event that would wake the wait.
const URGENT_CHECK: Duration = Duration::from_millis(25);

/// Waits on `changed` until `done` holds for the guarded state, `deadline`
/// passes or `urgent` (from [`install_urgent`]) is set. Returns the guard
/// and whether `done` holds.
pub(crate) fn wait_until_urgent<'a, T>(
    changed: &Condvar,
    mut guard: MutexGuard<'a, T>,
    deadline: Instant,
    urgent: &StopToken,
    mut done: impl FnMut(&T) -> bool,
) -> (MutexGuard<'a, T>, bool) {
    while !done(&guard) && !urgent.is_stopped() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        (guard, _) = changed
            .wait_timeout(guard, remaining.min(URGENT_CHECK))
            .expect("a waited-on state is poisoned only by a holder that panicked under its lock");
    }
    let finished = done(&guard);
    (guard, finished)
}

/// Wakes a poll(2) loop on SIGINT/SIGTERM: each signal writes one byte into
/// `wake` (a nonblocking socket; a full buffer drops the byte, never blocks).
///
/// Install after [`install`]: actions run in registration order, so the stop
/// flag is already set when the woken loop looks at it.
pub(crate) fn wake_on_termination(wake: &std::os::unix::net::UnixStream) -> Result<Registration> {
    let mut registration = Registration {
        actions: Vec::with_capacity(2),
        relay: None,
    };
    for signal in [SIGINT, SIGTERM] {
        registration.actions.push(
            signal_hook::low_level::pipe::register(
                signal,
                wake.try_clone()
                    .context("cloning termination wake endpoint")?,
            )
            .with_context(|| format!("installing termination wakeup for {signal}"))?,
        );
    }
    Ok(registration)
}

/// An independent wake-only Stop endpoint, serviced by the script owner even if
/// the presentation thread is blocked. The signal action never locks or runs JS.
pub(crate) fn wake_scripts_on_stop(
    scripts: &crate::scene_script::SceneScripts,
) -> Result<Registration> {
    let mut registration = Registration {
        actions: Vec::with_capacity(2),
        relay: None,
    };
    for signal in [SIGINT, SIGTERM] {
        registration.actions.push(
            signal_hook::low_level::pipe::register(signal, scripts.signal_stop_fd()?)
                .with_context(|| format!("installing script Stop wakeup for {signal}"))?,
        );
    }
    Ok(registration)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader, Write},
        process::{Child, Command, Stdio},
        sync::{atomic::Ordering, mpsc},
        thread,
        time::{Duration, Instant},
    };

    const CHILD_MODE: &str = "WLR_TERMINATION_TEST_CHILD";
    /// Only ends a test that hangs; no test expects a speed.
    const LIMIT: Duration = Duration::from_secs(60);
    /// Within the parent's `LIMIT`, so what never comes fails in the child, which names it.
    const CHILD_LIMIT: Duration = Duration::from_secs(30);

    /// Unparks the waiting child thread and records that a stop woke it.
    struct Unpark {
        thread: thread::Thread,
        woken: AtomicBool,
    }

    impl std::task::Wake for Unpark {
        fn wake(self: Arc<Self>) {
            self.wake_by_ref();
        }

        fn wake_by_ref(self: &Arc<Self>) {
            self.woken.store(true, Ordering::SeqCst);
            self.thread.unpark();
        }
    }

    struct OwnedChild(Child);

    impl Drop for OwnedChild {
        fn drop(&mut self) {
            // Reap even on a failed assertion; this child owns no native resources.
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn line(value: &str) {
        println!("{value}");
        std::io::stdout().flush().expect("flush child protocol");
    }

    // Invoked only by the parent tests, with all signal state isolated in a process.
    #[test]
    #[ignore = "owned subprocess helper"]
    fn signal_child() -> Result<()> {
        let mode = std::env::var(CHILD_MODE).context("child mode required")?;
        let mut stop = StopToken::default();
        if mode == "prestopped" {
            stop.stop();
        }
        let _registration = (mode != "baseline")
            .then(|| install(&mut stop))
            .transpose()?;
        let woken = (mode == "wakes").then(|| {
            let woken = Arc::new(Unpark {
                thread: thread::current(),
                woken: AtomicBool::new(false),
            });
            let registration = stop.register_waker(std::task::Waker::from(Arc::clone(&woken)));
            // Registration wakes once by itself; only the signal counts.
            woken.woken.store(false, Ordering::SeqCst);
            (woken, registration)
        });
        line("READY");
        if let Some((woken, _registration)) = &woken {
            let deadline = Instant::now() + CHILD_LIMIT;
            while !woken.woken.load(Ordering::SeqCst) {
                let remaining = deadline.saturating_duration_since(Instant::now());
                anyhow::ensure!(!remaining.is_zero(), "signal did not wake the stop waker");
                thread::park_timeout(remaining);
            }
            anyhow::ensure!(stop.is_stopped(), "woken before the stop request");
        }
        let deadline = Instant::now() + CHILD_LIMIT;
        while !stop.is_stopped() {
            anyhow::ensure!(Instant::now() < deadline, "child stop deadline exceeded");
            thread::sleep(Duration::from_millis(5));
        }
        line("CLEANUP");
        if mode == "urgent" {
            // Armed after the first stop: that signal must not count again.
            let (_urgent_registration, urgent) = install_urgent()?;
            anyhow::ensure!(!urgent.is_stopped(), "first signal counted as repeated");
            line("ARMED");
            while !urgent.is_stopped() {
                anyhow::ensure!(Instant::now() < deadline, "repeated signal not recorded");
                thread::sleep(Duration::from_millis(5));
            }
            line("URGENT");
        }
        if mode == "repeated" {
            // Parent acknowledgement ensures the repeated signals arrive while
            // registration is still alive and before explicit cleanup completes.
            let mut input = String::new();
            std::io::stdin().read_line(&mut input)?;
            anyhow::ensure!(input.trim() == "finish", "cleanup acknowledgement missing");
        }
        line("RETIRED");
        anyhow::ensure!(mode != "cleanup-error", "fake cleanup failed");
        Ok(())
    }

    /// The child starts with no signal blocked. It would inherit the mask of whoever runs
    /// the tests, and a shell may block SIGINT for its background jobs, as fish does.
    #[allow(unsafe_code, reason = "std gives a child no signal mask of its own")]
    fn unblock_signals(command: &mut Command) -> &mut Command {
        use std::os::unix::process::CommandExt;
        // SAFETY: between fork and exec it calls only `sigemptyset` and `pthread_sigmask`,
        // both async-signal-safe, on a set of its own.
        unsafe {
            command.pre_exec(|| {
                let mut none = std::mem::MaybeUninit::uninit();
                libc::sigemptyset(none.as_mut_ptr());
                match libc::pthread_sigmask(libc::SIG_SETMASK, none.as_ptr(), std::ptr::null_mut())
                {
                    0 => Ok(()),
                    error => Err(std::io::Error::from_raw_os_error(error)),
                }
            })
        }
    }

    fn exercise(mode: &str, signal: Option<rustix::process::Signal>) {
        let executable = std::env::current_exe().expect("test executable");
        let mut child = OwnedChild(
            unblock_signals(&mut Command::new(executable))
                .args([
                    "--exact",
                    "termination::tests::signal_child",
                    "--ignored",
                    "--nocapture",
                ])
                .env(CHILD_MODE, mode)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn isolated signal child"),
        );
        let mut exited =
            wlr_process::exit_watch::ExitWatch::new(&child.0).expect("watch the child");
        let output = child.0.stdout.take().expect("child stdout");
        let words = std::cell::RefCell::new(child.0.stderr.take().expect("child stderr"));
        let said =
            || std::io::read_to_string(&mut *words.borrow_mut()).expect("read child diagnostic");
        let (sender, receiver) = mpsc::channel();
        let reader = thread::spawn(move || {
            for text in BufReader::new(output).lines() {
                if sender.send(text.expect("read child protocol")).is_err() {
                    break;
                }
            }
        });
        let await_line = |expected: &str| {
            let deadline = Instant::now() + LIMIT;
            loop {
                let remaining = deadline.saturating_duration_since(Instant::now());
                let text = match receiver.recv_timeout(remaining) {
                    Ok(text) => text,
                    Err(mpsc::RecvTimeoutError::Timeout) => panic!("no {expected} in {LIMIT:?}"),
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        panic!("the child ended before {expected}: {}", said())
                    }
                };
                if text == expected {
                    break;
                }
            }
        };
        await_line("READY");
        let pid = rustix::process::Pid::from_child(&child.0);
        if let Some(signal) = signal {
            rustix::process::kill_process(pid, signal).expect("signal owned ready child");
        }
        if mode != "baseline" {
            await_line("CLEANUP");
        }
        if mode == "urgent" {
            await_line("ARMED");
            rustix::process::kill_process(pid, rustix::process::Signal::INT)
                .expect("repeat signal after stop");
            await_line("URGENT");
        }
        if mode == "repeated" {
            for signal in [rustix::process::Signal::TERM, rustix::process::Signal::INT] {
                rustix::process::kill_process(pid, signal).expect("repeat signal during cleanup");
            }
            writeln!(child.0.stdin.as_mut().expect("child stdin"), "finish")
                .expect("acknowledge cleanup");
        }
        if mode != "baseline" {
            await_line("RETIRED");
        }
        let deadline = Instant::now() + LIMIT;
        while !exited
            .wait(deadline.saturating_duration_since(Instant::now()))
            .expect("watch child exit")
        {
            // `wait` may return early (`EINTR`).
            assert!(Instant::now() < deadline, "child did not finish cleanup");
        }
        let status = child.0.wait().expect("reap ended child");
        reader.join().expect("join child protocol reader");
        let stderr = said();
        let trailing_output = receiver.try_iter().collect::<Vec<_>>().join("\n");
        let diagnostic = format!("{stderr}\n{trailing_output}");
        if mode == "baseline" {
            use std::os::unix::process::ExitStatusExt;
            assert_eq!(status.signal(), Some(SIGTERM), "baseline: {diagnostic}");
            assert!(!trailing_output.contains("RETIRED"), "baseline ran cleanup");
        } else if mode == "cleanup-error" {
            assert_eq!(
                status.code(),
                Some(101),
                "test child must report failure: {stderr}"
            );
            assert!(
                diagnostic.contains("fake cleanup failed"),
                "cleanup diagnostic: {stderr}"
            );
        } else {
            assert!(status.success(), "mode {mode}: {status}; {stderr}");
        }
    }

    #[test]
    fn baseline_sigterm_bypasses_cleanup() {
        exercise("baseline", Some(rustix::process::Signal::TERM));
    }

    #[test]
    fn sigterm_retires_before_exit() {
        exercise("normal", Some(rustix::process::Signal::TERM));
    }

    #[test]
    fn sigint_retires_before_exit() {
        exercise("normal", Some(rustix::process::Signal::INT));
    }

    #[test]
    fn sigterm_wakes_the_registered_stop_waker() {
        exercise("wakes", Some(rustix::process::Signal::TERM));
    }

    #[test]
    fn repeated_signals_do_not_interrupt_cleanup() {
        exercise("repeated", Some(rustix::process::Signal::TERM));
    }

    #[test]
    fn signal_after_stop_is_recorded_as_urgent() {
        exercise("urgent", Some(rustix::process::Signal::TERM));
    }

    #[test]
    fn installation_preserves_prestopped_state() {
        exercise("prestopped", None);
    }

    #[test]
    fn cleanup_error_survives_signal_stop() {
        exercise("cleanup-error", Some(rustix::process::Signal::TERM));
    }
}
