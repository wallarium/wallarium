//! Thread-confined PulseAudio context and standard mainloop.

use crate::AudioError;
use libpulse_binding::{
    context::{Context, FlagSet, State},
    mainloop::{
        api::Mainloop as MainloopEvents,
        events::io::{FlagSet as IoFlags, IoEvent},
        standard::Mainloop,
    },
    time::MicroSeconds,
};
use std::{
    os::fd::{AsRawFd, BorrowedFd},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

/// Longest single blocking wait while connecting; bounds cancellation latency.
const CONNECT_POLL: Duration = Duration::from_millis(10);
/// Longest wait for the server to accept the context. A cold server start or a
/// loaded, swapping host can take seconds; cancellation stays bounded by
/// `CONNECT_POLL`, and until a stream plays the renderer's media clock holds at
/// its start instead of counting toward a lost clock.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) struct Pulse {
    // Context must retire while its mainloop is still alive.
    pub(crate) context: Context,
    mainloop: Mainloop,
}
impl Pulse {
    pub(crate) fn connect(cancelled: &AtomicBool) -> Result<Self, AudioError> {
        Self::connect_until(|| cancelled.load(Ordering::Acquire))
    }
    /// Connects, giving up once `halted` reports true (checked at least every 10 ms).
    pub(crate) fn connect_until(halted: impl Fn() -> bool) -> Result<Self, AudioError> {
        let mainloop = Mainloop::new()
            .ok_or_else(|| AudioError::Backend("allocating Pulse mainloop".into()))?;
        let mut context = Context::new(&mainloop, "wallarium")
            .ok_or_else(|| AudioError::Backend("allocating Pulse context".into()))?;
        context
            .connect(None, FlagSet::NOAUTOSPAWN, None)
            .map_err(error)?;
        let mut pulse = Self { context, mainloop };
        let deadline = Instant::now() + CONNECT_TIMEOUT;
        loop {
            pulse.wait(CONNECT_POLL)?;
            match pulse.context.get_state() {
                State::Ready => return Ok(pulse),
                State::Failed | State::Terminated => {
                    return Err(AudioError::Backend("Pulse connection failed".into()));
                }
                _ => {}
            }
            if halted() {
                return Err(AudioError::Backend("audio cancelled".into()));
            }
            if Instant::now() >= deadline {
                return Err(AudioError::Timeout("connecting to Pulse server"));
            }
        }
    }
    /// Sleeps in poll(2) until native events are dispatched or `timeout` passes.
    /// Pending deferred work and native timers shorten the wait, so a caller
    /// wakes once per server message instead of spinning between them.
    pub(crate) fn wait(&mut self, timeout: Duration) -> Result<(), AudioError> {
        self.wait_for_events(Some(timeout))
    }

    /// Wakes an iteration on stop-socket EOF. Keep the descriptor open through
    /// destruction of the returned event.
    pub(crate) fn watch_stop_fd(
        &mut self,
        fd: BorrowedFd<'_>,
    ) -> Result<IoEvent<<Mainloop as MainloopEvents>::MI>, AudioError> {
        self.mainloop
            .new_io_event(
                fd.as_raw_fd(),
                IoFlags::INPUT | IoFlags::HANGUP,
                Box::new(|_, _, _| {}),
            )
            .ok_or_else(|| AudioError::Backend("registering other-audio stop fd".into()))
    }

    /// Dispatches events, blocking until an event when there is no deadline.
    pub(crate) fn wait_for_events(&mut self, timeout: Option<Duration>) -> Result<(), AudioError> {
        let timeout =
            timeout.map(|time| MicroSeconds(u64::try_from(time.as_micros()).unwrap_or(u64::MAX)));
        self.mainloop.prepare(timeout).map_err(error)?;
        self.mainloop.poll().map_err(error)?;
        self.mainloop.dispatch().map_err(error)?;
        Ok(())
    }
}
impl Drop for Pulse {
    fn drop(&mut self) {
        self.context.disconnect();
    }
}

pub(crate) fn error(error: impl std::fmt::Display) -> AudioError {
    AudioError::Backend(error.to_string())
}
