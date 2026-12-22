//! The thread of an idle source that a desktop offers outside Wayland
//! (`ext-idle-notify` has its own monitor, [`crate::IdleMonitor`]): it runs one
//! session of the source and publishes the same snapshot.
use std::{
    os::unix::net::UnixStream,
    sync::{Arc, Mutex},
    task::Waker,
    thread::JoinHandle,
    time::Duration,
};

use super::{DesktopError, IdleSource};
use crate::IdleSnapshot;

/// Why a session ended before stop: the status state.
pub(crate) type Ended = &'static str;

/// Owns the idle thread; dropping it stops the thread.
pub struct IdleWatch {
    stop: UnixStream,
    join: Option<JoinHandle<()>>,
    latest: Arc<Mutex<IdleSnapshot>>,
}

impl IdleWatch {
    /// Watches `source` with `timeout`; `wake` is woken after every change of
    /// the snapshot. A source that cannot be reached is `unavailable`, a lost
    /// connection `disconnected`. Neither is retried (like the Wayland
    /// monitor): the idle reason stays unknown.
    ///
    /// # Errors
    /// Returns an error if the stop socket or reader thread could not be created.
    pub fn start(
        source: IdleSource,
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
        let join = std::thread::Builder::new()
            .name(source.thread_name().into())
            .spawn(move || {
                let publish = |idle: Option<bool>, state: &'static str| {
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
                let state = source
                    .session(timeout, &read_stop, &publish)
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
        *self.latest.lock().expect("idle snapshot poisoned")
    }
}

impl Drop for IdleWatch {
    fn drop(&mut self) {
        let _ = self.stop.shutdown(std::net::Shutdown::Both);
        if let Some(join) = self.join.take() {
            // A panicked thread has already lost its state; nothing to recover.
            let _ = join.join();
        }
    }
}

impl IdleSource {
    fn thread_name(&self) -> &'static str {
        match self {
            Self::X11(_) => "x11-idle",
            Self::Mutter(_) => "mutter-idle",
        }
    }

    /// One connection lifetime; `Ok(())` on stop.
    fn session(
        &self,
        timeout: Duration,
        stop: &UnixStream,
        publish: &dyn Fn(Option<bool>, &'static str),
    ) -> Result<(), Ended> {
        match self {
            Self::X11(display) => super::x11_idle::session(display, timeout, stop, publish),
            Self::Mutter(bus) => super::mutter_idle::session(bus, timeout, stop, publish),
        }
    }
}
