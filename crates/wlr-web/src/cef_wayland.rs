//! Private Wayland display for CEF's Linux offscreen GPU path.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::{self, DirBuilder};
use std::io::{self, Write};
use std::net::Shutdown;
use std::os::fd::OwnedFd;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use rustix::event::{self, EventfdFlags, PollFd, PollFlags, Timespec};
use rustix::io::Errno;
use wayland_server::backend::protocol::ProtocolError;
use wayland_server::backend::{ClientData, ClientId, DisconnectReason, ObjectId};
use wayland_server::protocol::wl_output::WlOutput;
use wayland_server::{BindError, Client, Display, DisplayHandle, ListeningSocket, Resource};

use crate::{CefViewId, WebError};

macro_rules! dispatch {
    (
        $module:ident::$interface:ident, $data:ty,
        |$state:ident, $client:ident, $resource:ident, $request:ident, $udata:ident, $handle:ident, $init:ident|
        $body:block
        $(, destroyed |$cleanup:ident, $destroyed:ident, $destroyed_data:ident| $on_destroy:block)?
        $(,)?
    ) => {
        impl wayland_server::Dispatch<$module::$interface, $data> for super::State {
            fn request(
                $state: &mut Self,
                $client: &wayland_server::Client,
                $resource: &$module::$interface,
                $request: $module::Request,
                $udata: &$data,
                $handle: &wayland_server::DisplayHandle,
                $init: &mut wayland_server::DataInit<'_, Self>,
            ) {
                if super::allow_request::<$module::$interface>($client, $handle, $request.opcode()) {
                    $body
                }
            }

            $(
                fn destroyed(
                    $cleanup: &mut Self,
                    _client: wayland_server::backend::ClientId,
                    $destroyed: &$module::$interface,
                    $destroyed_data: &$data,
                ) $on_destroy
            )?
        }
    };
}

macro_rules! ignore_requests {
    ($($module:ident::$interface:ident),+ $(,)?) => {
        $(
            dispatch!($module::$interface, (),
                |_state, _client, _resource, _request, _data, _handle, _init| {});
        )+
    };
}

macro_rules! global {
    ($module:ident::$interface:ident, |$state:ident, $resource:ident| $body:block) => {
        impl wayland_server::GlobalDispatch<$module::$interface, ()> for super::State {
            fn can_view(client: wayland_server::Client, _: &()) -> bool {
                super::StubClient::within_limit(&client)
            }

            fn bind(
                $state: &mut Self,
                handle: &wayland_server::DisplayHandle,
                client: &wayland_server::Client,
                resource: wayland_server::New<$module::$interface>,
                _: &(),
                init: &mut wayland_server::DataInit<'_, Self>,
            ) {
                // GlobalDispatch requires object data even if we disconnect during bind.
                let $resource = init.init(resource, ());
                if super::reserve_object(client, handle) {
                    $body
                }
            }
        }
    };
}

mod core;
mod dmabuf;
mod shell;

#[cfg(test)]
#[path = "cef_wayland_tests.rs"]
mod tests;

const MAX_CLIENTS: usize = 64;
const MAX_OBJECTS: usize = 4096;
const FLUSH_RETRY: Timespec = Timespec {
    tv_sec: 0,
    tv_nsec: 10_000_000,
};

struct State {
    output: [i32; 2],
    requested_output: Arc<Mutex<OutputViews>>,
    outputs: HashMap<ObjectId, WlOutput>,
    feedback: dmabuf::Feedback,
    surfaces: HashMap<ObjectId, core::Surface>,
    positioners: HashMap<ObjectId, shell::Positioner>,
    params: HashMap<ObjectId, dmabuf::Params>,
    started: Instant,
    serial: u32,
}

fn next_serial(serial: &mut u32) -> u32 {
    *serial = serial.wrapping_add(1);
    *serial
}

struct StubClient {
    stream: UnixStream,
    objects: AtomicUsize,
}

impl StubClient {
    fn within_limit(client: &Client) -> bool {
        client
            .get_data::<Self>()
            .is_some_and(|data| !data.over_limit())
    }

    fn reserve_object(&self) -> bool {
        // Only the Wayland thread modifies the count. ClientData must be Sync.
        let count = self.objects.load(Ordering::Relaxed);
        if count >= MAX_OBJECTS {
            self.objects.store(MAX_OBJECTS + 1, Ordering::Relaxed);
            return false;
        }
        self.objects.store(count + 1, Ordering::Relaxed);
        true
    }

    fn over_limit(&self) -> bool {
        self.objects.load(Ordering::Relaxed) > MAX_OBJECTS
    }

    fn release_objects(&self, count: usize) {
        self.objects.fetch_sub(count, Ordering::Relaxed);
    }

    fn shutdown(&self) {
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}

impl ClientData for StubClient {
    fn disconnected(&self, _: ClientId, _: DisconnectReason) {
        self.shutdown();
    }
}

fn disconnect_for_object_limit(client: &Client, handle: &DisplayHandle) {
    client.kill(
        handle,
        ProtocolError {
            // wl_display.error code `no_memory` (the backend owns wl_display).
            code: 2,
            object_id: 1,
            object_interface: "wl_display".into(),
            message: "Wayland object limit exceeded".into(),
        },
    );
}

fn reserve_object(client: &Client, handle: &DisplayHandle) -> bool {
    if client
        .get_data::<StubClient>()
        .is_some_and(StubClient::reserve_object)
    {
        return true;
    }
    disconnect_for_object_limit(client, handle);
    false
}

fn allow_request<I: Resource>(client: &Client, handle: &DisplayHandle, opcode: u16) -> bool {
    let Some(data) = client.get_data::<StubClient>() else {
        disconnect_for_object_limit(client, handle);
        return false;
    };
    if data.over_limit() {
        disconnect_for_object_limit(client, handle);
        return false;
    }
    let Some(request) = I::interface().requests.get(usize::from(opcode)) else {
        return false;
    };
    if request.is_destructor {
        data.release_objects(1);
    }
    if request.child_interface.is_none() || data.reserve_object() {
        return true;
    }
    // A failed constructor may leave the new object uninitialized only if
    // the backend already considers the client disconnected.
    disconnect_for_object_limit(client, handle);
    false
}

#[derive(Debug, Default)]
struct Connections {
    stopping: bool,
    // Keep one entry per accepted client over the lifetime of the stub.
    clients: Vec<Weak<StubClient>>,
}

impl Connections {
    fn track(&mut self, stream: &UnixStream) -> io::Result<Option<Arc<StubClient>>> {
        if self.stopping || self.clients.len() == MAX_CLIENTS {
            return Ok(None);
        }
        let client = Arc::new(StubClient {
            stream: stream.try_clone()?,
            // wl_display is always live. Its sync callback completes inline in the backend.
            objects: AtomicUsize::new(1),
        });
        self.clients.push(Arc::downgrade(&client));
        Ok(Some(client))
    }
}

/// The physical sizes of the views not closed yet and the output mode that covers
/// them all: the component-wise maximum (decision `web/dmabuf-path-per-view`).
#[derive(Debug)]
struct OutputViews {
    views: Vec<(CefViewId, [i32; 2])>,
    /// The requested mode; it stays when no view is left.
    output: [i32; 2],
}

impl OutputViews {
    fn new(view: CefViewId, output: [i32; 2]) -> Self {
        Self {
            views: vec![(view, output)],
            output,
        }
    }

    /// Recomputes the mode and reports whether it changed.
    fn cover(&mut self) -> bool {
        let Some(output) = self
            .views
            .iter()
            .map(|(_, size)| *size)
            .reduce(|[width, height], [w, h]| [width.max(w), height.max(h)])
        else {
            return false;
        };
        let changed = self.output != output;
        self.output = output;
        changed
    }
}

/// Owns the private display and its worker thread.
#[derive(Debug)]
pub(crate) struct WaylandStub {
    wake: OwnedFd,
    requested_output: Arc<Mutex<OutputViews>>,
    connections: Arc<Mutex<Connections>>,
    worker: Option<JoinHandle<io::Result<()>>>,
}

impl WaylandStub {
    /// Binds an absolute socket path in a private directory before starting the display,
    /// whose output covers the first `view` of `physical` size and whose DMA-BUF
    /// formats carry `modifiers`.
    ///
    /// # Errors
    /// Returns an error for an invalid output size, render node or socket path, or
    /// if preparing the display or starting its worker fails.
    pub(crate) fn start(
        socket: &Path,
        render_node: &Path,
        view: CefViewId,
        physical: [u32; 2],
        modifiers: crate::cef_gpu_frames::FrameModifiers,
    ) -> Result<Self, WebError> {
        let output = output_size(physical)?;

        let device = rustix::fs::stat(render_node).map_err(|error| {
            io::Error::other(format!(
                "stat render node {}: {error}",
                render_node.display()
            ))
        })?;
        if rustix::fs::FileType::from_raw_mode(device.st_mode)
            != rustix::fs::FileType::CharacterDevice
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "render node {} is not a character device",
                    render_node.display()
                ),
            )
            .into());
        }

        let feedback = dmabuf::Feedback::new(device.st_rdev.to_ne_bytes().to_vec(), modifiers)?;
        let display = Display::new().map_err(io::Error::other)?;
        let handle = display.handle();
        core::register(&handle);
        shell::register(&handle);
        dmabuf::register(&handle);

        prepare_socket_directory(socket)?;
        let listener = ListeningSocket::bind_absolute(socket.to_owned()).map_err(|source| {
            io::Error::other(SocketError {
                path: socket.to_owned(),
                source,
            })
        })?;
        let wake = event::eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK)
            .map_err(io::Error::from)?;
        let poll_wake = wake.try_clone()?;
        let connections = Arc::new(Mutex::new(Connections::default()));
        let worker_connections = Arc::clone(&connections);
        let requested_output = Arc::new(Mutex::new(OutputViews::new(view, output)));
        let state = State {
            output,
            requested_output: Arc::clone(&requested_output),
            outputs: HashMap::new(),
            feedback,
            surfaces: HashMap::new(),
            positioners: HashMap::new(),
            params: HashMap::new(),
            started: Instant::now(),
            serial: 0,
        };
        let worker = thread::Builder::new()
            .name("wlr-wayland".into())
            .spawn(move || serve(listener, display, state, poll_wake, &worker_connections))?;
        Ok(Self {
            wake,
            requested_output,
            connections,
            worker: Some(worker),
        })
    }

    /// Records the physical size of `view` and reports whether the requested output
    /// mode, which covers every view not closed yet, changed; the worker then sends
    /// the new mode to every bound output.
    pub(crate) fn set_view(&self, view: CefViewId, physical: [u32; 2]) -> bool {
        let Ok(size) = output_size(physical) else {
            return false;
        };
        self.update(
            |views| match views.views.iter_mut().find(|(id, _)| *id == view) {
                Some((_, known)) => *known = size,
                None => views.views.push((view, size)),
            },
        )
    }

    /// The browser of `view` is gone: the output mode covers the remaining views.
    pub(crate) fn remove_view(&self, view: CefViewId) {
        self.update(|views| views.views.retain(|(id, _)| *id != view));
    }

    fn update(&self, change: impl FnOnce(&mut OutputViews)) -> bool {
        let mut requested = self
            .requested_output
            .lock()
            .expect("Wayland requested_output mutex poisoned");
        change(&mut requested);
        let changed = requested.cover();
        drop(requested);
        if changed {
            self.wake_worker();
        }
        changed
    }

    fn wake_worker(&self) {
        // EAGAIN means the eventfd is already readable.
        while rustix::io::write(&self.wake, &1_u64.to_ne_bytes()) == Err(Errno::INTR) {}
    }
}

fn output_size(physical: [u32; 2]) -> Result<[i32; 2], WebError> {
    let [Ok(width), Ok(height)] = physical.map(i32::try_from) else {
        return Err(WebError::Limit("Wayland output dimensions must fit in i32"));
    };
    if width == 0 || height == 0 {
        return Err(WebError::Limit(
            "Wayland output dimensions must be positive",
        ));
    }
    Ok([width, height])
}

#[derive(Debug, thiserror::Error)]
#[error("bind Wayland socket {path}: {source}")]
struct SocketError {
    path: PathBuf,
    source: BindError,
}

fn prepare_socket_directory(socket: &Path) -> io::Result<()> {
    let Some(directory) = socket
        .parent()
        .filter(|_| socket.is_absolute() && socket.extension() != Some(OsStr::new("lock")))
    else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Wayland socket needs an absolute path with a distinct lock file",
        ));
    };
    DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(directory)?;
    let metadata = fs::symlink_metadata(directory)?;
    if !metadata.is_dir() || metadata.permissions().mode() & 0o7777 != 0o700 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "Wayland socket directory {} must have mode 0700",
                directory.display()
            ),
        ));
    }
    Ok(())
}

impl Drop for WaylandStub {
    fn drop(&mut self) {
        if let Ok(mut connections) = self.connections.lock() {
            connections.stopping = true;
            // The backend drains readable clients in one dispatch. Closing their
            // streams also wakes shutdown when a client keeps sending requests.
            for client in connections.clients.iter().filter_map(Weak::upgrade) {
                client.shutdown();
            }
        }
        self.wake_worker();
        if let Some(worker) = self.worker.take()
            && let Ok(Err(error)) = worker.join()
        {
            let _ = writeln!(io::stderr().lock(), "CEF Wayland stub: {error}");
        }
    }
}

fn serve(
    listener: ListeningSocket,
    mut display: Display<State>,
    mut state: State,
    wake: OwnedFd,
    connections: &Mutex<Connections>,
) -> io::Result<()> {
    let mut handle = display.handle();
    let mut retry_flush = false;
    loop {
        let (wake_events, socket_events, display_events) = {
            let mut fds = [
                PollFd::new(&wake, PollFlags::IN),
                PollFd::new(&listener, PollFlags::IN),
                PollFd::new(&display, PollFlags::IN),
            ];
            match event::poll(&mut fds, retry_flush.then_some(&FLUSH_RETRY)) {
                Ok(_) => (fds[0].revents(), fds[1].revents(), fds[2].revents()),
                Err(Errno::INTR) => continue,
                Err(error) => return Err(error.into()),
            }
        };
        if (wake_events | socket_events | display_events)
            .intersects(PollFlags::ERR | PollFlags::HUP | PollFlags::NVAL)
        {
            return Err(io::Error::other(format!(
                "Wayland poll failed: wake={wake_events:?}, socket={socket_events:?}, display={display_events:?}"
            )));
        }
        if wake_events.contains(PollFlags::IN) {
            // Drain the wake before sampling state so a concurrent update can wake us again.
            let mut counter = [0; 8];
            loop {
                match rustix::io::read(&wake, &mut counter[..]) {
                    Ok(_) | Err(Errno::AGAIN) => break,
                    Err(Errno::INTR) => continue,
                    Err(error) => return Err(error.into()),
                }
            }
            if connections
                .lock()
                .map_err(|_| io::Error::other("Wayland connection tracking lock poisoned"))?
                .stopping
            {
                return Ok(());
            }
            core::update_output(&mut state);
        }
        if socket_events.contains(PollFlags::IN) {
            match listener.accept() {
                Ok(Some(stream)) => {
                    let client = connections
                        .lock()
                        .map_err(|_| io::Error::other("Wayland connection tracking lock poisoned"))?
                        .track(&stream);
                    if let Ok(Some(client)) = client {
                        let _ = handle.insert_client(stream, client);
                    }
                }
                Ok(None) => {}
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::ConnectionAborted | io::ErrorKind::Interrupted
                    ) => {}
                Err(error) => return Err(error),
            }
        }
        if display_events.contains(PollFlags::IN) {
            display.dispatch_clients(&mut state).or_else(|error| {
                if error.kind() == io::ErrorKind::Interrupted {
                    Ok(0)
                } else {
                    Err(error)
                }
            })?;
        }
        retry_flush = flush_clients(&handle);
    }
}

fn flush_clients(handle: &DisplayHandle) -> bool {
    let mut backend = handle.backend_handle();
    // flush(None) ignores per-client write errors, including backpressure.
    let mut clients = Vec::new();
    backend.with_all_clients(|id| clients.push(id));
    let mut retry = false;
    for id in clients {
        if let Err(error) = backend.flush(Some(id.clone())) {
            match error.kind() {
                io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock => retry = true,
                _ => backend.kill_client(id, DisconnectReason::ConnectionClosed),
            }
        }
    }
    retry
}
