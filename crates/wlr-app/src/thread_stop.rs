use std::{
    io::{self, Write as _},
    mem::ManuallyDrop,
    os::fd::AsFd as _,
    sync::atomic::{AtomicU64, Ordering},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// Stop-path lines dropped because the journal stream was full.
static DROPPED_STDERR_LINES: AtomicU64 = AtomicU64::new(0);

/// Writes one line to stderr without waiting for its reader. Under systemd
/// stderr is the journald stream socket; when journald falls behind (the same
/// IO pressure that stalls disk writes) an ordinary write blocks with a full
/// socket buffer, outside every counted stop bound. Here a full buffer drops
/// the line (counted in [`dropped_stderr_lines`]); a partial send is
/// completed only while the socket takes more without waiting. A stderr that
/// is not a socket (terminal, pipe of a test harness) gets an ordinary write.
pub(crate) fn stderr_line_nonblocking(line: &str) {
    let mut bytes = Vec::with_capacity(line.len() + 1);
    bytes.extend_from_slice(line.as_bytes());
    bytes.push(b'\n');
    let stderr = io::stderr();
    match send_line_now(stderr.as_fd(), &bytes) {
        LineSend::Sent => {}
        LineSend::NotSocket => {
            let _ = stderr.lock().write_all(&bytes);
        }
        LineSend::Dropped => {
            DROPPED_STDERR_LINES.fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LineSend {
    Sent,
    /// The socket would block (or failed) before the whole line went out.
    Dropped,
    /// Nothing was sent: the descriptor is not a socket.
    NotSocket,
}

/// One nonblocking attempt to send `bytes` whole on a stream socket.
pub(crate) fn send_line_now(fd: std::os::fd::BorrowedFd<'_>, bytes: &[u8]) -> LineSend {
    let mut rest = bytes;
    loop {
        match rustix::net::send(fd, rest, crate::control_transport::SEND_NOW) {
            Ok(sent) if sent >= rest.len() => return LineSend::Sent,
            Ok(0) => return LineSend::Dropped,
            Ok(sent) => rest = &rest[sent..],
            Err(rustix::io::Errno::INTR) => {}
            Err(rustix::io::Errno::NOTSOCK) if rest.len() == bytes.len() => {
                return LineSend::NotSocket;
            }
            Err(_) => return LineSend::Dropped,
        }
    }
}

/// Lines [`stderr_line_nonblocking`] dropped so far in this process.
pub(crate) fn dropped_stderr_lines() -> u64 {
    DROPPED_STDERR_LINES.load(Ordering::Relaxed)
}

pub(crate) const OBSERVER_CLOSE_BOUND: Duration = Duration::from_millis(500);

pub(crate) type ObserverThread = (&'static str, io::Result<JoinHandle<()>>);

/// Joins a finished thread, or detaches it when the deadline expires.
pub(crate) fn join_until<T>(join: JoinHandle<T>, deadline: Instant) -> Option<thread::Result<T>> {
    while !join.is_finished() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return None;
        }
        thread::sleep(remaining.min(Duration::from_millis(5)));
    }
    Some(join.join())
}

/// Runs a dependency's potentially blocking observer destructor off the manager thread.
pub(crate) fn drop_observer<T: Send + 'static>(observer: T) -> io::Result<JoinHandle<()>> {
    // On spawn failure the OS will reclaim the observer at process exit.
    // Dropping the failed spawn's closure must never run its destructor here.
    let observer = ManuallyDrop::new(observer);
    thread::Builder::new()
        .name("observer-close".into())
        .spawn(move || drop(ManuallyDrop::into_inner(observer)))
}

/// Returns whether an observer was detached. A panicked observer has ended.
pub(crate) fn observer_detached(name: &str, join: JoinHandle<()>, deadline: Instant) -> bool {
    match join_until(join, deadline) {
        Some(Ok(())) => false,
        Some(Err(_)) => {
            stderr_line_nonblocking(&format!("manager {name}: observer thread panicked"));
            false
        }
        None => {
            stderr_line_nonblocking(&format!(
                "manager {name}: observer detached at shutdown deadline"
            ));
            true
        }
    }
}

pub(crate) fn deferred_observer_detached(
    (name, closing): ObserverThread,
    deadline: Instant,
) -> bool {
    match closing {
        Ok(join) => observer_detached(name, join, deadline),
        Err(error) => {
            stderr_line_nonblocking(&format!("manager {name}: observer detached: {error}"));
            true
        }
    }
}

#[cfg(test)]
#[path = "../tests/manager/thread_stop.rs"]
mod tests;
