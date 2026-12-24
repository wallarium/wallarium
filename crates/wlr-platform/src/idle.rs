//! User idle state from the compositor through `ext-idle-notify-v1`.
//!
//! A dedicated thread owns its own Wayland connection, binds `wl_seat` and
//! `ext_idle_notifier_v1` and asks for one notification with the configured
//! timeout. The version-1 request respects idle inhibitors, so a video player
//! that inhibits idle keeps the session active. When the compositor crashed and
//! starts again on the same socket, the monitor connects and asks again
//! (`crate::display_session`). The latest state is a bounded snapshot; dropping
//! the monitor stops and joins the thread.

use std::time::Duration;
#[cfg(target_os = "linux")]
use std::{
    io,
    net::Shutdown,
    ops::ControlFlow,
    os::unix::net::UnixStream,
    sync::{Arc, Mutex},
    thread::JoinHandle,
};

#[cfg(target_os = "linux")]
use smithay_client_toolkit::reexports::protocols::ext::idle_notify::v1::client::{
    ext_idle_notification_v1::{self, ExtIdleNotificationV1},
    ext_idle_notifier_v1::ExtIdleNotifierV1,
};
#[cfg(target_os = "linux")]
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle,
    protocol::{
        wl_callback::{self, WlCallback},
        wl_registry::{self, WlRegistry},
        wl_seat::WlSeat,
    },
};

#[cfg(target_os = "linux")]
use crate::display_session::{DisplayError, DisplaySession, Lost};

/// Latest observation. `idle: None` means unknown (not connected, no global,
/// connection lost): such a source sets no reason.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IdleSnapshot {
    /// Grows with every published change.
    pub revision: u64,
    /// `Some(true)` after the timeout without input, `Some(false)` otherwise.
    pub idle: Option<bool>,
    /// `starting`, `connected`, `unavailable`, `disconnected` or `stopped`.
    pub state: &'static str,
}

/// Owns the idle thread; dropping it stops the thread.
#[cfg(target_os = "linux")]
pub struct IdleMonitor {
    stop: UnixStream,
    join: Option<JoinHandle<()>>,
    latest: Arc<Mutex<IdleSnapshot>>,
    timeout: Duration,
}

#[cfg(target_os = "linux")]
struct State {
    seat: Option<WlSeat>,
    notifier: Option<ExtIdleNotifierV1>,
    /// Every global of the start is announced.
    announced: bool,
    idle: bool,
}

#[cfg(target_os = "linux")]
impl IdleMonitor {
    /// Starts watching with `timeout` (whole milliseconds, at most `u32::MAX`).
    /// `wake`, if any, is woken after every change of the snapshot.
    ///
    /// # Errors
    /// Only thread or wake-up creation; Wayland failures are reported in the snapshot.
    pub fn start(timeout: Duration, wake: Option<std::task::Waker>) -> std::io::Result<Self> {
        Self::watch(DisplaySession::wayland_from_env, timeout, wake)
    }

    fn watch(
        session: impl FnOnce() -> Result<DisplaySession, DisplayError> + Send + 'static,
        timeout: Duration,
        wake: Option<std::task::Waker>,
    ) -> io::Result<Self> {
        let (stop, stopped) = UnixStream::pair()?;
        let latest = Arc::new(Mutex::new(IdleSnapshot {
            state: "starting",
            ..IdleSnapshot::default()
        }));
        let published = Arc::clone(&latest);
        let millis = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX);
        let join = std::thread::Builder::new()
            .name("idle-monitor".into())
            .spawn(move || {
                let publish = |idle, state| {
                    let mut latest = published.lock().expect("idle snapshot poisoned");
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
                let Ok(session) = session() else {
                    publish(None, "unavailable");
                    return;
                };
                // The snapshot already tells how the last connection ended.
                session.follow(&stopped, |stream| {
                    let connection = Connection::from_socket(stream).map_err(|_| Lost::Refused)?;
                    let watched = watch_connection(&connection, &stopped, millis, |idle| {
                        publish(Some(idle), "connected");
                    });
                    match watched {
                        Ok(()) => Ok(()),
                        // This compositor has none to offer.
                        Err(error) if error.kind() == io::ErrorKind::Unsupported => {
                            publish(None, "unavailable");
                            Ok(())
                        }
                        Err(_) => {
                            publish(None, "disconnected");
                            Err(crate::wayland_watch::lost(&connection))
                        }
                    }
                });
            })?;
        Ok(Self {
            stop,
            join: Some(join),
            latest,
            timeout,
        })
    }

    /// The timeout this monitor was started with.
    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    /// The latest observation.
    pub fn snapshot(&self) -> IdleSnapshot {
        *self.latest.lock().expect("idle snapshot poisoned")
    }
}

#[cfg(target_os = "linux")]
impl Drop for IdleMonitor {
    fn drop(&mut self) {
        let _ = self.stop.shutdown(Shutdown::Both);
        if let Some(join) = self.join.take() {
            // A panicked monitor thread has already lost its state; nothing to recover.
            let _ = join.join();
        }
    }
}

/// Publishes the idle state of one connection until `stop` becomes readable.
///
/// # Errors
/// `Unsupported` if the compositor offers no idle notification, any other
/// kind if the connection or the local event loop failed.
#[cfg(target_os = "linux")]
fn watch_connection(
    connection: &Connection,
    stop: &UnixStream,
    timeout_ms: u32,
    mut publish: impl FnMut(bool),
) -> io::Result<()> {
    let queue = connection.new_event_queue::<State>();
    let qh = queue.handle();
    let display = connection.display();
    display.get_registry(&qh, ());
    display.sync(&qh, ());
    let mut state = State {
        seat: None,
        notifier: None,
        announced: false,
        idle: false,
    };
    let mut notification = None;
    // Never a blocking roundtrip: a compositor that is starting again answers
    // late, and only the event loop is interrupted by `stop`.
    crate::wayland_watch::run(connection, queue, stop, &mut state, |state| {
        if !state.announced {
            return ControlFlow::Continue(());
        }
        if notification.is_none() {
            let (Some(seat), Some(notifier)) = (&state.seat, &state.notifier) else {
                return ControlFlow::Break(());
            };
            notification = Some(notifier.get_idle_notification(timeout_ms, seat, &qh, ()));
        }
        publish(state.idle);
        ControlFlow::Continue(())
    })?;
    if state.announced && notification.is_none() {
        return Err(io::ErrorKind::Unsupported.into());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
impl Dispatch<WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        registry: &WlRegistry,
        event: wl_registry::Event,
        (): &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let wl_registry::Event::Global {
            name, interface, ..
        } = event
        else {
            return;
        };
        if interface == WlSeat::interface().name && state.seat.is_none() {
            state.seat = Some(registry.bind(name, 1, qh, ()));
        } else if interface == ExtIdleNotifierV1::interface().name && state.notifier.is_none() {
            state.notifier = Some(registry.bind(name, 1, qh, ()));
        }
    }
}

#[cfg(target_os = "linux")]
impl Dispatch<WlCallback, ()> for State {
    fn event(
        state: &mut Self,
        _: &WlCallback,
        event: wl_callback::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            state.announced = true;
        }
    }
}

#[cfg(target_os = "linux")]
impl Dispatch<WlSeat, ()> for State {
    fn event(
        _: &mut Self,
        _: &WlSeat,
        _: <WlSeat as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

#[cfg(target_os = "linux")]
impl Dispatch<ExtIdleNotifierV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &ExtIdleNotifierV1,
        _: <ExtIdleNotifierV1 as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

#[cfg(target_os = "linux")]
impl Dispatch<ExtIdleNotificationV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ExtIdleNotificationV1,
        event: ext_idle_notification_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        state.idle = match event {
            ext_idle_notification_v1::Event::Idled => true,
            ext_idle_notification_v1::Event::Resumed => false,
            _ => state.idle,
        };
    }
}

/// No idle source for this OS (decision `platform/cfg-module-boundary`): uninhabited, `start` refuses.
#[cfg(not(target_os = "linux"))]
pub struct IdleMonitor {
    never: std::convert::Infallible,
}

#[cfg(not(target_os = "linux"))]
impl IdleMonitor {
    /// No idle source for this OS.
    ///
    /// # Errors
    /// Always `ErrorKind::Unsupported`.
    pub fn start(_timeout: Duration, _wake: Option<std::task::Waker>) -> std::io::Result<Self> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "idle monitor: no idle source for this OS",
        ))
    }

    /// The timeout this monitor was started with.
    pub fn timeout(&self) -> Duration {
        match self.never {}
    }

    /// The latest observation.
    pub fn snapshot(&self) -> IdleSnapshot {
        match self.never {}
    }
}

#[cfg(all(test, target_os = "linux"))]
#[path = "idle_tests.rs"]
mod tests;
