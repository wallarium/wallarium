//! The connection loop every layout adapter runs on its reader thread: one
//! connection lifetime after another until the monitor is dropped, with a
//! bounded backoff between them (decision `platform/layout-source-reconnect-backoff`).
//!
//! A lost compositor connection never ends the source: while the manager
//! wants the layout (the monitor exists) the thread keeps trying, waiting
//! `first`, then twice as long after every further failure up to `ceiling`.
//! A connection that held for `stable` starts the series over, so a
//! compositor restart after a long session reconnects within `first`, while
//! a compositor that accepts and drops at once (snapshot-then-EOF flapping)
//! is retried at most once per `ceiling`. Each wait blocks on the monitor's
//! stop pair, never on a timer loop.
use std::{
    os::unix::net::UnixStream,
    time::{Duration, Instant},
};

use super::DesktopError;

/// Waits between connection attempts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Backoff {
    /// Wait after the first failure of a series.
    pub(crate) first: Duration,
    /// Longest wait; reached after a handful of failures and kept.
    pub(crate) ceiling: Duration,
    /// A connection that lasted this long ends the series of failures.
    pub(crate) stable: Duration,
}

impl Backoff {
    /// The product schedule: 1, 2, 4, 8, 16, then every 30 s.
    pub(crate) const DEFAULT: Self = Self {
        first: Duration::from_secs(1),
        ceiling: Duration::from_secs(30),
        stable: Duration::from_secs(60),
    };

    /// The wait after `failures` (at least 1) failures in a row.
    pub(crate) fn delay(&self, failures: u32) -> Duration {
        let doublings = failures.saturating_sub(1).min(31);
        self.first
            .checked_mul(1u32 << doublings)
            .map_or(self.ceiling, |delay| delay.min(self.ceiling))
    }
}

/// Runs `session` (one connection lifetime: `Ok(false)` once stopped,
/// anything else is a lost connection) again and again until it reports a
/// stop or `stop` is shut down while waiting. `publish(state, epoch)` sees
/// `connecting` before every attempt and `disconnected` after every loss;
/// the epoch grows per attempt (`exhausted` ends the loop if it ever
/// overflows).
pub(crate) fn run(
    stop: &UnixStream,
    backoff: Backoff,
    mut publish: impl FnMut(&'static str, u64),
    mut session: impl FnMut(u64) -> Result<bool, DesktopError>,
) {
    let mut epoch = 0u64;
    let mut failures = 0u32;
    loop {
        epoch = match epoch.checked_add(1) {
            Some(epoch) => epoch,
            None => {
                publish("exhausted", epoch);
                return;
            }
        };
        publish("connecting", epoch);
        let began = Instant::now();
        if matches!(session(epoch), Ok(false)) {
            return;
        }
        if began.elapsed() >= backoff.stable {
            failures = 0;
        }
        failures = failures.saturating_add(1);
        publish("disconnected", epoch);
        if !super::ipc::wait(stop, None, Some(backoff.delay(failures))).unwrap_or(false) {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{net::Shutdown, sync::mpsc, thread};

    const FAST: Backoff = Backoff {
        first: Duration::from_millis(5),
        ceiling: Duration::from_millis(20),
        stable: Duration::from_secs(60),
    };

    #[test]
    fn desktop_reconnect_backoff_grows_to_the_ceiling_and_stays() {
        let delays: Vec<_> = (1..=8)
            .map(|n| Backoff::DEFAULT.delay(n).as_secs())
            .collect();
        assert_eq!(delays, [1, 2, 4, 8, 16, 30, 30, 30]);
        assert_eq!(Backoff::DEFAULT.delay(u32::MAX), Backoff::DEFAULT.ceiling);
        assert_eq!(Backoff::DEFAULT.delay(0), Backoff::DEFAULT.first);
    }

    #[test]
    fn desktop_reconnect_keeps_trying_after_many_losses_until_stopped() {
        let (stop, read_stop) = UnixStream::pair().unwrap();
        let (sent, attempts) = mpsc::channel();
        let reader = thread::spawn(move || {
            let mut states = Vec::new();
            run(
                &read_stop,
                FAST,
                |state, epoch| states.push((state, epoch)),
                |epoch| {
                    sent.send(epoch).unwrap();
                    // Ten lost connections, then one that holds until stopped.
                    if epoch <= 10 {
                        return Err(DesktopError::Message("lost".into()));
                    }
                    let _ = super::super::ipc::wait(&read_stop, None, None);
                    Ok(false)
                },
            );
            states
        });
        for expected in 1..=11 {
            assert_eq!(
                attempts.recv_timeout(Duration::from_secs(10)).unwrap(),
                expected
            );
        }
        stop.shutdown(Shutdown::Both).unwrap();
        let states = reader.join().unwrap();
        assert_eq!(states.len(), 21, "{states:?}");
        assert_eq!(states.last(), Some(&("connecting", 11)));
        assert!(states.iter().all(|(state, _)| *state != "exhausted"));
    }
}
