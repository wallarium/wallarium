//! User idle state from the compositor through `ext-idle-notify-v1`.
//!
//! A dedicated thread owns its own Wayland connection, binds `wl_seat` and
//! `ext_idle_notifier_v1` and asks for one notification with the configured
//! timeout. The version-1 request respects idle inhibitors, so a video player
//! that inhibits idle keeps the session active. The latest state is a bounded
//! snapshot; dropping the monitor stops and joins the thread.

use std::time::Duration;
#[cfg(target_os = "linux")]
use std::{
    sync::{Arc, Mutex},
    thread::JoinHandle,
};

#[cfg(target_os = "linux")]
use smithay_client_toolkit::reexports::{
    calloop::{
        EventLoop,
        ping::{Ping, make_ping},
    },
    calloop_wayland_source::WaylandSource,
    protocols::ext::idle_notify::v1::client::{
        ext_idle_notification_v1::{self, ExtIdleNotificationV1},
        ext_idle_notifier_v1::ExtIdleNotifierV1,
    },
};
#[cfg(target_os = "linux")]
use wayland_client::{
    Connection, Dispatch, QueueHandle,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{wl_registry::WlRegistry, wl_seat::WlSeat},
};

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
    stop: Ping,
    join: Option<JoinHandle<()>>,
    latest: Arc<Mutex<IdleSnapshot>>,
    timeout: Duration,
}

#[cfg(target_os = "linux")]
struct State {
    idle: Option<bool>,
    stopped: bool,
}

#[cfg(target_os = "linux")]
impl IdleMonitor {
    /// Starts watching with `timeout` (whole milliseconds, at most `u32::MAX`).
    /// `wake`, if any, is woken after every change of the snapshot.
    ///
    /// # Errors
    /// Only thread or wake-up creation; Wayland failures are reported in the snapshot.
    pub fn start(timeout: Duration, wake: Option<std::task::Waker>) -> std::io::Result<Self> {
        let (stop, stop_source) = make_ping()?;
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
                let result = (|| -> Result<(), &'static str> {
                    let connection = Connection::connect_to_env().map_err(|_| "unavailable")?;
                    let (globals, queue) =
                        registry_queue_init::<State>(&connection).map_err(|_| "unavailable")?;
                    let qh = queue.handle();
                    let seat: WlSeat = globals.bind(&qh, 1..=1, ()).map_err(|_| "unavailable")?;
                    let notifier: ExtIdleNotifierV1 =
                        globals.bind(&qh, 1..=1, ()).map_err(|_| "unavailable")?;
                    let notification = notifier.get_idle_notification(millis, &seat, &qh, ());
                    let mut events = EventLoop::<State>::try_new().map_err(|_| "disconnected")?;
                    WaylandSource::new(connection.clone(), queue)
                        .insert(events.handle())
                        .map_err(|_| "disconnected")?;
                    events
                        .handle()
                        .insert_source(stop_source, |(), (), state: &mut State| {
                            state.stopped = true;
                        })
                        .map_err(|_| "disconnected")?;
                    let mut state = State {
                        idle: Some(false),
                        stopped: false,
                    };
                    publish(state.idle, "connected");
                    while !state.stopped {
                        events
                            .dispatch(None, &mut state)
                            .map_err(|_| "disconnected")?;
                        publish(state.idle, "connected");
                    }
                    notification.destroy();
                    notifier.destroy();
                    Ok(())
                })();
                publish(None, result.err().unwrap_or("stopped"));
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
        self.stop.ping();
        if let Some(join) = self.join.take() {
            // A panicked monitor thread has already lost its state; nothing to recover.
            let _ = join.join();
        }
    }
}

#[cfg(target_os = "linux")]
impl Dispatch<WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: <WlRegistry as wayland_client::Proxy>::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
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
            ext_idle_notification_v1::Event::Idled => Some(true),
            ext_idle_notification_v1::Event::Resumed => Some(false),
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
