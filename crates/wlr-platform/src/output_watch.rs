//! Desktop outputs as they come and go, for the manager's registry of seen
//! monitors (decision `manager/output-registry`).
//!
//! On Linux, a dedicated thread owns its own connection to the display. On
//! Wayland it binds every `wl_output` (and its `xdg_output`) as the compositor
//! announces it; in an X11 session it reads the RandR outputs again after each
//! change. It publishes the described outputs after each batch of events that
//! changed them. It also says what became of the session: when the display
//! server crashed and starts again on the same socket, the watch connects
//! again, and when nobody listens there any more, the session is over
//! (`crate::display_session`). The latest state is a snapshot; dropping the
//! watch stops and joins the thread. On macOS, CoreGraphics notifications
//! trigger an AppKit screen read on the main thread. Every watch is
//! event-driven, so an idle desktop costs no wake. Other window systems have no
//! watch ([`OutputWatch::start`] fails); the manager then learns outputs from
//! one-shot enumerations.

#[cfg(target_os = "linux")]
use std::{
    cell::Cell,
    io,
    net::Shutdown,
    ops::ControlFlow,
    os::unix::net::UnixStream,
    sync::{Arc, Mutex},
    thread::JoinHandle,
};

#[cfg(target_os = "linux")]
use smithay_client_toolkit::reexports::protocols::xdg::xdg_output::zv1::client::{
    zxdg_output_manager_v1::{self, ZxdgOutputManagerV1},
    zxdg_output_v1::{self, ZxdgOutputV1},
};
#[cfg(target_os = "linux")]
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, WEnum,
    protocol::{wl_callback, wl_output, wl_registry},
};

use crate::OutputDescription;
#[cfg(target_os = "linux")]
use crate::outputs::{RawMode, RawOutput, describe, describe_x11, non_empty};
#[cfg(target_os = "linux")]
use crate::{
    OutputTransform, OutputsError,
    display_session::{DisplayError, DisplaySession, Ended, Lost, Protocol},
    output_watch_rules,
};

#[cfg(target_os = "macos")]
pub use crate::appkit_output_watch::OutputWatch;

#[cfg(target_os = "linux")]
/// Highest `wl_output` version this module understands (v4 adds `name`/`description`).
const WL_OUTPUT_MAX_VERSION: u32 = 4;
#[cfg(target_os = "linux")]
/// Highest `zxdg_output_manager_v1` version this module understands.
const XDG_OUTPUT_MANAGER_MAX_VERSION: u32 = 3;

/// Latest observation of the watch.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct OutputsSnapshot {
    /// Grows with every published change.
    pub revision: u64,
    /// What is known about the outputs.
    pub outputs: WatchedOutputs,
}

/// What a watch knows about the outputs.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum WatchedOutputs {
    /// Nothing: before the first complete round, or while the display server
    /// refuses this client.
    #[default]
    Unknown,
    /// The display server closed the connection and starts again on the same
    /// socket, but has not answered yet.
    CompositorLost,
    /// The display server is gone for good, or was already when the watch
    /// started, and the watch ended with the session.
    SessionOver,
    /// The connected outputs.
    Connected(Vec<OutputDescription>),
}

/// Owns the watch thread; dropping it stops the thread.
#[cfg(target_os = "linux")]
pub struct OutputWatch {
    /// None when the session was over before the watch began.
    thread: Option<Thread>,
    latest: Arc<Mutex<Latest>>,
}

#[cfg(target_os = "linux")]
struct Thread {
    stop: UnixStream,
    join: JoinHandle<()>,
}

/// What the thread published last, and the connection it was read from.
#[cfg(target_os = "linux")]
#[derive(Default)]
struct Latest {
    snapshot: OutputsSnapshot,
    connection: Option<UnixStream>,
}

#[cfg(target_os = "linux")]
impl Latest {
    /// The answer at this moment. A display server that has closed the connection
    /// is lost even if the thread has not come to read that yet: whoever asks
    /// because another client of it has just ended gets the answer that the
    /// end already implies. Only the answer says so. The change itself, with
    /// its revision and its wake, stays the thread's to publish.
    fn now(&self) -> OutputsSnapshot {
        let mut snapshot = self.snapshot.clone();
        let closed = || {
            let connection = self.connection.as_ref();
            connection.is_some_and(crate::wayland_watch::hung_up)
        };
        if matches!(snapshot.outputs, WatchedOutputs::Connected(_)) && closed() {
            snapshot.outputs = WatchedOutputs::CompositorLost;
        }
        snapshot
    }
}

/// No output watch on this OS.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub struct OutputWatch {
    _private: (),
}

#[cfg(target_os = "linux")]
impl OutputWatch {
    /// Connects to the display of this session, Wayland or X11, and starts
    /// watching. `wake`, if any, is woken after every change of the snapshot.
    /// When nobody listens on the display the environment names, its session is
    /// over, and that is all the watch says. `over` runs once, as soon as the
    /// end of the session is known, whatever the woken owner is busy with.
    ///
    /// # Errors
    /// [`OutputsError::NoDisplay`] when the environment names no display of
    /// this machine or it cannot be tried, [`OutputsError::Io`] when the thread
    /// cannot be created. What happens to the connection later shows in the
    /// snapshot.
    pub fn start(
        wake: Option<std::task::Waker>,
        over: impl FnOnce() + Send + 'static,
    ) -> Result<Self, OutputsError> {
        match DisplaySession::from_env() {
            Ok(session) => Self::watch(session, wake, over).map_err(OutputsError::Io),
            Err(DisplayError::Gone(_)) => {
                over();
                Ok(Self::over())
            }
            Err(error) => Err(OutputsError::NoDisplay {
                backend: crate::backend::Backend::from_env().name(),
                source: Box::new(error),
            }),
        }
    }

    fn over() -> Self {
        let mut latest = Latest::default();
        output_watch_rules::publish(&mut latest.snapshot, WatchedOutputs::SessionOver);
        Self {
            thread: None,
            latest: Arc::new(Mutex::new(latest)),
        }
    }

    fn watch(
        session: DisplaySession,
        wake: Option<std::task::Waker>,
        over: impl FnOnce() + Send + 'static,
    ) -> io::Result<Self> {
        let (stop, stopped) = UnixStream::pair()?;
        let latest = Arc::new(Mutex::new(Latest::default()));
        let published = Arc::clone(&latest);
        let join = std::thread::Builder::new()
            .name("output-watch".into())
            .spawn(move || {
                let publish = |outputs: WatchedOutputs| {
                    let mut latest = published.lock().expect("output snapshot poisoned");
                    if output_watch_rules::publish(&mut latest.snapshot, outputs) {
                        drop(latest);
                        if let Some(wake) = &wake {
                            wake.wake_by_ref();
                        }
                    }
                };
                let connected = |outputs| publish(WatchedOutputs::Connected(outputs));
                let mut x11 = match session.protocol() {
                    Protocol::Wayland => None,
                    Protocol::X11 { display, screen } => {
                        Some(crate::x11::SessionClient::new(display, screen))
                    }
                };
                let ended = session.follow(&stopped, |stream| {
                    let connection = stream.try_clone().map_err(|_| Lost::Refused)?;
                    published
                        .lock()
                        .expect("output snapshot poisoned")
                        .connection = Some(connection);
                    // A drop before this line did not see the connection.
                    if is_stopped(&stopped) {
                        return Ok(());
                    }
                    let watched = match &mut x11 {
                        None => watch_wayland(stream, &stopped, connected),
                        Some(client) => watch_x11(client, stream, &stopped, connected),
                    };
                    let Err(lost) = watched else {
                        return Ok(());
                    };
                    // The drop shuts the connection down too.
                    if is_stopped(&stopped) {
                        return Ok(());
                    }
                    match lost {
                        Lost::Closed => publish(WatchedOutputs::CompositorLost),
                        Lost::Refused => publish(WatchedOutputs::Unknown),
                        // `follow` ends with it.
                        Lost::Replaced => {}
                    }
                    Err(lost)
                });
                if ended == Ended::SessionOver {
                    over();
                    publish(WatchedOutputs::SessionOver);
                }
            })?;
        Ok(Self {
            thread: Some(Thread { stop, join }),
            latest,
        })
    }

    /// The snapshot as of now: a display server that has closed the connection is
    /// lost even before the change is published.
    pub fn snapshot(&self) -> OutputsSnapshot {
        self.latest.lock().expect("output snapshot poisoned").now()
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
impl OutputWatch {
    /// No output watch on this OS (decision `platform/cfg-module-boundary`).
    ///
    /// # Errors
    /// Always: the caller learns outputs from one-shot enumerations.
    pub fn start(
        _wake: Option<std::task::Waker>,
        _over: impl FnOnce() + Send + 'static,
    ) -> Result<Self, crate::OutputsError> {
        Err(unsupported())
    }

    /// Never reached: [`OutputWatch::start`] always fails.
    pub fn snapshot(&self) -> OutputsSnapshot {
        OutputsSnapshot::default()
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn unsupported() -> crate::OutputsError {
    crate::OutputsError::Unsupported
}

#[cfg(target_os = "linux")]
impl Drop for OutputWatch {
    fn drop(&mut self) {
        let Some(Thread { stop, join }) = self.thread.take() else {
            return;
        };
        let _ = stop.shutdown(Shutdown::Both);
        // An X server can keep a client waiting for an answer, one another
        // client has grabbed say; the thread does not look at `stop` then.
        if let Ok(latest) = self.latest.lock()
            && let Some(connection) = &latest.connection
        {
            let _ = connection.shutdown(Shutdown::Both);
        }
        let _ = join.join();
    }
}

/// Whether the owner has asked the thread to stop.
#[cfg(target_os = "linux")]
fn is_stopped(stop: &UnixStream) -> bool {
    crate::wayland_watch::hung_up(stop)
}

/// Publishes the RandR outputs of one X11 connection until `stop` becomes
/// readable.
#[cfg(target_os = "linux")]
fn watch_x11(
    client: &mut crate::x11::SessionClient,
    stream: UnixStream,
    stop: &UnixStream,
    publish: impl Fn(Vec<OutputDescription>),
) -> Result<(), Lost> {
    use crate::x11;
    use x11rb::protocol::{Event, xproto::AtomEnum};

    let connection = client.connect(stream)?;
    let root = client.root(&connection);
    let changed = Cell::new(false);
    let mut subscribed = false;
    x11::follow_events(
        &connection,
        stop,
        |event| {
            let relevant = match event {
                Event::RandrScreenChangeNotify(_) | Event::RandrNotify(_) => true,
                // The scale. Other properties of the root change with every
                // focused window.
                Event::PropertyNotify(event) => event.atom == u32::from(AtomEnum::RESOURCE_MANAGER),
                _ => false,
            };
            if relevant {
                changed.set(true);
            }
        },
        || {
            if !subscribed {
                x11::require_randr(&connection)?;
                x11::watch_root(&connection, root)?;
                subscribed = true;
            } else if !changed.replace(false) {
                return Ok(false);
            }
            let scale = x11::scale120(&connection, root)?;
            let outputs = x11::outputs(&connection, root)?;
            publish(
                outputs
                    .into_iter()
                    .map(|output| describe_x11(output, scale))
                    .collect(),
            );
            Ok(true)
        },
    )
}

/// Publishes the outputs of one Wayland connection until `stop` becomes
/// readable.
#[cfg(target_os = "linux")]
fn watch_wayland(
    stream: UnixStream,
    stop: &UnixStream,
    mut publish: impl FnMut(Vec<OutputDescription>),
) -> Result<(), Lost> {
    let connection = Connection::from_socket(stream).map_err(|_| Lost::Refused)?;
    let queue = connection.new_event_queue::<Watch>();
    let qh = queue.handle();
    let display = connection.display();
    let mut state = Watch {
        registry: display.get_registry(&qh, ()),
        xdg_manager: None,
        outputs: Vec::new(),
        ready: false,
        dirty: false,
    };
    display.sync(&qh, SyncPhase::Globals);
    crate::wayland_watch::run(&connection, queue, stop, &mut state, |state| {
        if state.ready && std::mem::take(&mut state.dirty) {
            publish(state.describe());
        }
        ControlFlow::Continue(())
    })
    .map_err(|_| crate::wayland_watch::lost(&connection))
}

#[cfg(target_os = "linux")]
/// Which `wl_display.sync` round a callback closes.
#[derive(Clone, Copy, Debug)]
enum SyncPhase {
    /// All initial globals are announced (and bound as they came).
    Globals,
    /// All initial events of the bound outputs have arrived.
    Outputs,
}

#[cfg(target_os = "linux")]
struct Watched {
    global: u32,
    output: wl_output::WlOutput,
    xdg: Option<ZxdgOutputV1>,
    raw: RawOutput,
}

#[cfg(target_os = "linux")]
struct Watch {
    registry: wl_registry::WlRegistry,
    xdg_manager: Option<ZxdgOutputManagerV1>,
    outputs: Vec<Watched>,
    /// The initial round is complete: snapshots are whole.
    ready: bool,
    /// Something changed since the last published snapshot.
    dirty: bool,
}

#[cfg(target_os = "linux")]
impl Watch {
    fn raw(&mut self, global: u32) -> Option<&mut RawOutput> {
        self.dirty = true;
        self.outputs
            .iter_mut()
            .find(|output| output.global == global)
            .map(|output| &mut output.raw)
    }

    fn describe(&self) -> Vec<OutputDescription> {
        self.outputs
            .iter()
            .filter_map(|output| describe(output.raw.clone()))
            .collect()
    }
}

#[cfg(target_os = "linux")]
impl Dispatch<wl_registry::WlRegistry, ()> for Watch {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => {
                if interface == wl_output::WlOutput::interface().name {
                    let output = registry.bind::<wl_output::WlOutput, _, _>(
                        name,
                        version.min(WL_OUTPUT_MAX_VERSION),
                        qh,
                        name,
                    );
                    let xdg = state
                        .xdg_manager
                        .as_ref()
                        .map(|manager| manager.get_xdg_output(&output, qh, name));
                    state.outputs.push(Watched {
                        global: name,
                        output,
                        xdg,
                        raw: RawOutput::default(),
                    });
                    state.dirty = true;
                } else if interface == ZxdgOutputManagerV1::interface().name
                    && state.xdg_manager.is_none()
                {
                    let manager = state.registry.bind::<ZxdgOutputManagerV1, _, _>(
                        name,
                        version.min(XDG_OUTPUT_MANAGER_MAX_VERSION),
                        qh,
                        (),
                    );
                    // Outputs announced before the manager get theirs now.
                    for watched in state.outputs.iter_mut().filter(|o| o.xdg.is_none()) {
                        watched.xdg =
                            Some(manager.get_xdg_output(&watched.output, qh, watched.global));
                    }
                    state.xdg_manager = Some(manager);
                }
            }
            wl_registry::Event::GlobalRemove { name } => {
                if let Some(index) = state.outputs.iter().position(|o| o.global == name) {
                    let watched = state.outputs.remove(index);
                    if let Some(xdg) = watched.xdg {
                        xdg.destroy();
                    }
                    if watched.output.version() >= 3 {
                        watched.output.release();
                    }
                    state.dirty = true;
                }
            }
            _ => {}
        }
    }
}

#[cfg(target_os = "linux")]
impl Dispatch<wl_callback::WlCallback, SyncPhase> for Watch {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        phase: &SyncPhase,
        conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let wl_callback::Event::Done { .. } = event else {
            return;
        };
        match phase {
            SyncPhase::Globals => {
                conn.display().sync(qh, SyncPhase::Outputs);
            }
            SyncPhase::Outputs => {
                state.ready = true;
                state.dirty = true;
            }
        }
    }
}

#[cfg(target_os = "linux")]
impl Dispatch<wl_output::WlOutput, u32> for Watch {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        global: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(raw) = state.raw(*global) else {
            return;
        };
        match event {
            wl_output::Event::Geometry {
                make,
                model,
                transform,
                ..
            } => {
                raw.make = non_empty(make);
                raw.model = non_empty(model);
                raw.transform = OutputTransform::from_protocol(transform);
            }
            wl_output::Event::Mode {
                flags,
                width,
                height,
                refresh,
            } => {
                let current = match flags {
                    WEnum::Value(flags) => flags.contains(wl_output::Mode::Current),
                    WEnum::Unknown(bits) => bits & wl_output::Mode::Current.bits() != 0,
                };
                if current {
                    raw.current_mode = Some(RawMode {
                        width,
                        height,
                        refresh_mhz: refresh,
                    });
                }
            }
            wl_output::Event::Scale { factor } => raw.integer_scale = factor,
            wl_output::Event::Name { name } => raw.name = non_empty(name),
            wl_output::Event::Description { description } => {
                raw.description = non_empty(description);
            }
            _ => {}
        }
    }
}

#[cfg(target_os = "linux")]
impl Dispatch<ZxdgOutputManagerV1, ()> for Watch {
    fn event(
        _: &mut Self,
        _: &ZxdgOutputManagerV1,
        _: zxdg_output_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

#[cfg(target_os = "linux")]
impl Dispatch<ZxdgOutputV1, u32> for Watch {
    fn event(
        state: &mut Self,
        _: &ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        global: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(raw) = state.raw(*global) else {
            return;
        };
        match event {
            zxdg_output_v1::Event::LogicalPosition { x, y } => raw.logical_position = Some((x, y)),
            zxdg_output_v1::Event::LogicalSize { width, height } => {
                raw.logical_size = Some((width, height));
            }
            zxdg_output_v1::Event::Name { name } => raw.xdg_name = non_empty(name),
            zxdg_output_v1::Event::Description { description } => {
                raw.xdg_description = non_empty(description);
            }
            _ => {}
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
#[path = "output_watch_tests.rs"]
mod tests;
