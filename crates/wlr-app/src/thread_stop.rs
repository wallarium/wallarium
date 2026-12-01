use std::{
    io::{self, Write as _},
    mem::ManuallyDrop,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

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
            let _ = writeln!(io::stderr(), "manager {name}: observer thread panicked");
            false
        }
        None => {
            let _ = writeln!(
                io::stderr(),
                "manager {name}: observer detached at shutdown deadline"
            );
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
            let _ = writeln!(io::stderr(), "manager {name}: observer detached: {error}");
            true
        }
    }
}

#[cfg(test)]
#[path = "../tests/manager/thread_stop.rs"]
mod tests;
