//! User idle state in an X11 session from the X Synchronization extension
//! (decision `platform/x11-idle-xsync-idletime`), the X11 counterpart of `ext-idle-notify` in
//! [`crate::IdleMonitor`], with the same snapshot.
//!
//! The server keeps the system counter `IDLETIME`: milliseconds since the
//! last input. Two alarms on it, created once, never changed:
//!
//! - `PositiveTransition` at the timeout: the counter rose to the timeout,
//!   the user went idle;
//! - `NegativeTransition` at the timeout minus 1 ms: the counter fell from
//!   at least the timeout below it — input after idle.
//!
//! A transition alarm with delta 0 stays active and fires on every crossing
//! (it never fires on creation), so no request is sent after setup. The
//! current state comes from one `QueryCounter` after the alarms exist;
//! alarm events generated before the server answered it are older than the
//! answer and are dropped by their sequence number ([`Tracker`]). Between
//! crossings the thread sleeps in `poll` on its own `RustConnection` and the
//! monitor's stop pair: no timer, no polling, and the manager is woken only
//! when the published value changes.
//!
//! Unlike `ext-idle-notify` v1, `IDLETIME` does not know idle inhibitors: a
//! video player that inhibits through D-Bus does not hold it back
//! [whether `XResetScreenSaver` resets it is not checked]. The fullscreen
//! policy covers fullscreen video.
use std::{
    os::unix::net::UnixStream,
    sync::{Arc, Mutex},
    task::Waker,
    thread::JoinHandle,
    time::Duration,
};

use x11rb::{
    connection::{Connection as _, RequestConnection as _},
    protocol::{
        Event,
        sync::{self, ConnectionExt as _},
    },
    rust_connection::RustConnection,
};

use super::x11::wait;
use super::{DesktopError, valid_display};
use crate::IdleSnapshot;

/// SYNC 3.1 (the version every X server since X11R7 offers).
const SYNC_VERSION: (u8, u8) = (3, 1);
/// The system counter of milliseconds since the last input.
const IDLETIME: &[u8] = b"IDLETIME";

/// The timeout in milliseconds as the alarms want it; at least 2 so that
/// the active alarm (`timeout - 1`) can be crossed from above.
pub(crate) fn timeout_ms(timeout: Duration) -> i64 {
    i64::try_from(timeout.as_millis())
        .unwrap_or(i64::MAX)
        .max(2)
}

/// A SYNC 64-bit value from an `i64`.
pub(crate) fn int64(value: i64) -> sync::Int64 {
    sync::Int64 {
        hi: i32::try_from(value >> 32).expect("the high half of an i64 fits an i32"),
        lo: u32::try_from(value & 0xFFFF_FFFF).expect("the low half fits a u32"),
    }
}

/// The `i64` of a SYNC 64-bit value.
pub(crate) fn value(value: sync::Int64) -> i64 {
    (i64::from(value.hi) << 32) | i64::from(value.lo)
}

/// The `IDLETIME` counter among the server's system counters.
pub(crate) fn idletime(counters: &[sync::Systemcounter]) -> Option<sync::Counter> {
    counters
        .iter()
        .find(|counter| counter.name == IDLETIME)
        .map(|counter| counter.counter)
}

/// Idle state from the query and the alarm events, ordered by sequence
/// number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Tracker {
    idle_alarm: sync::Alarm,
    active_alarm: sync::Alarm,
    /// Sequence number of the answered `QueryCounter`; events before it
    /// are older than the answer.
    since: u64,
    idle: Option<bool>,
}

impl Tracker {
    pub(crate) fn new(idle_alarm: sync::Alarm, active_alarm: sync::Alarm) -> Self {
        Self {
            idle_alarm,
            active_alarm,
            since: 0,
            idle: None,
        }
    }

    /// The answer to the `QueryCounter` with sequence number `sequence`.
    pub(crate) fn queried(&mut self, sequence: u64, counter: i64, timeout: i64) {
        self.since = sequence;
        self.idle = Some(counter >= timeout);
    }

    /// An `AlarmNotify` for `alarm` with sequence number `sequence`.
    /// Events of other alarms and those older than the query change
    /// nothing.
    pub(crate) fn alarm(&mut self, sequence: u64, alarm: sync::Alarm) {
        if self.idle.is_none() || sequence < self.since {
            return;
        }
        if alarm == self.idle_alarm {
            self.idle = Some(true);
        } else if alarm == self.active_alarm {
            self.idle = Some(false);
        }
    }

    pub(crate) fn idle(&self) -> Option<bool> {
        self.idle
    }
}

/// Why a session ended before stop: the status state.
type Ended = &'static str;

/// One connection lifetime; `Ok(())` on stop.
fn session(
    display: &str,
    timeout: i64,
    stop: &UnixStream,
    publish: &dyn Fn(Option<bool>, &'static str),
) -> Result<(), Ended> {
    if !valid_display(display) {
        return Err("unavailable");
    }
    let (connection, _) = RustConnection::connect(Some(display)).map_err(|_| "unavailable")?;
    let setup = (|| -> Result<Option<_>, DesktopError> {
        if connection
            .extension_information(sync::X11_EXTENSION_NAME)?
            .is_none()
        {
            return Ok(None);
        }
        connection
            .sync_initialize(SYNC_VERSION.0, SYNC_VERSION.1)?
            .reply()?;
        let counters = connection.sync_list_system_counters()?.reply()?;
        let Some(counter) = idletime(&counters.counters) else {
            return Ok(None);
        };
        let alarm = |test: sync::TESTTYPE, at: i64| -> Result<sync::Alarm, DesktopError> {
            let id = connection.generate_id()?;
            connection
                .sync_create_alarm(
                    id,
                    &sync::CreateAlarmAux::new()
                        .counter(counter)
                        .value_type(sync::VALUETYPE::ABSOLUTE)
                        .value(int64(at))
                        .test_type(test)
                        .delta(int64(0))
                        .events(1),
                )?
                .check()?;
            Ok(id)
        };
        let idle = alarm(sync::TESTTYPE::POSITIVE_TRANSITION, timeout)?;
        let active = alarm(sync::TESTTYPE::NEGATIVE_TRANSITION, timeout - 1)?;
        Ok(Some((idle, active, counter)))
    })()
    .map_err(|_| "disconnected")?;
    let Some((idle_alarm, active_alarm, counter)) = setup else {
        return Err("unavailable");
    };
    let mut tracker = Tracker::new(idle_alarm, active_alarm);
    let query = connection
        .sync_query_counter(counter)
        .map_err(|_| "disconnected")?;
    let sequence = query.sequence_number();
    let reply = query.reply().map_err(|_| "disconnected")?;
    tracker.queried(sequence, value(reply.counter_value), timeout);
    loop {
        while let Some((event, sequence)) = connection
            .poll_for_event_with_sequence()
            .map_err(|_| "disconnected")?
        {
            if let Event::SyncAlarmNotify(notify) = event {
                tracker.alarm(sequence, notify.alarm);
            }
        }
        publish(tracker.idle(), "connected");
        connection.flush().map_err(|_| "disconnected")?;
        if !wait(stop, connection.stream()).map_err(|_| "disconnected")? {
            return Ok(());
        }
    }
}

/// Owns the X11 idle thread; dropping it stops the thread.
pub struct Monitor {
    stop: UnixStream,
    join: Option<JoinHandle<()>>,
    latest: Arc<Mutex<IdleSnapshot>>,
}

impl Monitor {
    /// Watches idle on the X display `display` with `timeout`; `wake` is
    /// woken after every change of the snapshot. A display without SYNC or
    /// `IDLETIME`, or one that cannot be reached, is `unavailable`; a lost
    /// connection `disconnected`. Neither is retried (like the Wayland
    /// monitor): the idle reason stays unknown.
    ///
    /// # Errors
    /// Returns an error if the stop socket or reader thread could not be created.
    pub fn start(
        display: String,
        timeout: Duration,
        wake: Option<Waker>,
    ) -> Result<Self, DesktopError> {
        let (stop, read_stop) = UnixStream::pair()?;
        stop.set_nonblocking(true)?;
        let latest = Arc::new(Mutex::new(IdleSnapshot {
            revision: 0,
            idle: None,
            state: "starting",
        }));
        let published = Arc::clone(&latest);
        let timeout = timeout_ms(timeout);
        let join = std::thread::Builder::new()
            .name("x11-idle".into())
            .spawn(move || {
                let publish = |idle: Option<bool>, state: &'static str| {
                    let mut latest = published.lock().expect("x11 idle snapshot poisoned");
                    if latest.idle != idle || latest.state != state {
                        latest.revision = latest.revision.saturating_add(1);
                        latest.idle = idle;
                        latest.state = state;
                        drop(latest);
                        if let Some(wake) = &wake {
                            wake.wake_by_ref();
                        }
                    }
                };
                let state = session(&display, timeout, &read_stop, &publish)
                    .err()
                    .unwrap_or("stopped");
                publish(None, state);
            })?;
        Ok(Self {
            stop,
            join: Some(join),
            latest,
        })
    }

    /// The latest observation.
    pub fn snapshot(&self) -> IdleSnapshot {
        *self.latest.lock().expect("x11 idle snapshot poisoned")
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        let _ = self.stop.shutdown(std::net::Shutdown::Both);
        if let Some(join) = self.join.take() {
            // A panicked thread has already lost its state; nothing to recover.
            let _ = join.join();
        }
    }
}

#[cfg(test)]
#[path = "x11_idle_tests.rs"]
mod tests;
