use std::fs::{self, DirBuilder, File};
use std::io::Read;
use std::os::unix::net::UnixStream;
use std::os::{
    fd::AsFd,
    unix::fs::{DirBuilderExt, PermissionsExt},
};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use rustix::fs::SealFlags;
use wayland_client::backend::WaylandError;
use wayland_client::globals::{GlobalList, GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_buffer, wl_callback, wl_compositor, wl_output, wl_region, wl_registry, wl_shm, wl_shm_pool,
    wl_surface,
};
use wayland_client::{Connection, Dispatch, DispatchError, EventQueue, QueueHandle, WEnum};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_buffer_params_v1 as buffer_params, zwp_linux_dmabuf_feedback_v1 as feedback,
    zwp_linux_dmabuf_v1 as dmabuf,
};

use super::WaylandStub;
use crate::cef_gpu_frames::FrameModifiers;

const RENDER_NODE: &str = "/dev/zero";
/// A block-linear NVIDIA layout; both halves of the modifier are nonzero.
const TILED: u64 = 0x0300_0000_0060_6010;
const ARGB8888: u32 = u32::from_le_bytes(*b"AR24");
const XRGB8888: u32 = u32::from_le_bytes(*b"XR24");

struct Fixture {
    root: PathBuf,
    socket: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "wlr-wl-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        DirBuilder::new().mode(0o700).create(&root).unwrap();
        let socket = root.join("runtime/wayland-0");
        Self { root, socket }
    }

    fn start(&self, physical: [u32; 2]) -> WaylandStub {
        WaylandStub::start(
            &self.socket,
            Path::new(RENDER_NODE),
            crate::CefViewId::FIRST,
            physical,
            FrameModifiers::new(vec![0, TILED]).unwrap(),
        )
        .unwrap()
    }

    fn connect(&self) -> (Connection, GlobalList, EventQueue<Events>) {
        let stream = UnixStream::connect(&self.socket).unwrap();
        let connection = Connection::from_socket(stream).unwrap();
        let (globals, queue) = registry_queue_init(&connection).unwrap();
        (connection, globals, queue)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[derive(Default)]
struct Events {
    formats: Vec<u32>,
    modifiers: Vec<(u32, u32, u32)>,
    output: Vec<wl_output::Event>,
    frame_done: usize,
    feedback: Vec<feedback::Event>,
    dmabuf_create_failures: usize,
    dmabuf_created: usize,
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Events {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

wayland_client::delegate_noop!(Events: ignore wl_registry::WlRegistry);
wayland_client::delegate_noop!(Events: wl_compositor::WlCompositor);
wayland_client::delegate_noop!(Events: wl_region::WlRegion);
wayland_client::delegate_noop!(Events: ignore wl_surface::WlSurface);
wayland_client::delegate_noop!(Events: ignore wl_shm::WlShm);
wayland_client::delegate_noop!(Events: wl_shm_pool::WlShmPool);
wayland_client::delegate_noop!(Events: ignore wl_buffer::WlBuffer);

impl Dispatch<buffer_params::ZwpLinuxBufferParamsV1, ()> for Events {
    wayland_client::event_created_child!(Events, buffer_params::ZwpLinuxBufferParamsV1, [
        0 => (wl_buffer::WlBuffer, ())
    ]);

    fn event(
        state: &mut Self,
        _: &buffer_params::ZwpLinuxBufferParamsV1,
        event: buffer_params::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            buffer_params::Event::Failed => state.dmabuf_create_failures += 1,
            buffer_params::Event::Created { .. } => state.dmabuf_created += 1,
            _ => {}
        }
    }
}

impl Dispatch<dmabuf::ZwpLinuxDmabufV1, ()> for Events {
    fn event(
        state: &mut Self,
        _: &dmabuf::ZwpLinuxDmabufV1,
        event: dmabuf::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            dmabuf::Event::Format { format } => state.formats.push(format),
            dmabuf::Event::Modifier {
                format,
                modifier_hi,
                modifier_lo,
            } => {
                state.modifiers.push((format, modifier_hi, modifier_lo));
            }
            _ => {}
        }
    }
}

impl Dispatch<feedback::ZwpLinuxDmabufFeedbackV1, ()> for Events {
    fn event(
        state: &mut Self,
        _: &feedback::ZwpLinuxDmabufFeedbackV1,
        event: feedback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        state.feedback.push(event);
    }
}

impl Dispatch<wl_output::WlOutput, ()> for Events {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        state.output.push(event);
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for Events {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, wl_callback::Event::Done { .. }) {
            state.frame_done += 1;
        }
    }
}

#[test]
fn advertises_exactly_five_globals() {
    let fixture = Fixture::new();
    let _stub = fixture.start([1280, 720]);
    let (_connection, globals, _queue) = fixture.connect();
    let mut actual: Vec<_> = globals
        .contents()
        .clone_list()
        .into_iter()
        .map(|global| (global.interface, global.version))
        .collect();
    actual.sort_unstable();
    let expected = [
        ("wl_compositor", 4),
        ("wl_output", 4),
        ("wl_shm", 1),
        ("xdg_wm_base", 5),
        ("zwp_linux_dmabuf_v1", 4),
    ]
    .map(|(interface, version)| (interface.to_owned(), version));
    assert_eq!(actual, expected);
}

#[test]
fn dmabuf_v3_advertises_two_formats_with_each_offered_modifier() {
    let fixture = Fixture::new();
    let _stub = fixture.start([1280, 720]);
    let (_connection, globals, mut queue) = fixture.connect();
    let _dmabuf: dmabuf::ZwpLinuxDmabufV1 = globals.bind(&queue.handle(), 3..=3, ()).unwrap();
    let mut events = Events::default();
    queue.roundtrip(&mut events).unwrap();

    events.formats.sort_unstable();
    events.modifiers.sort_unstable();
    assert_eq!(events.formats, [ARGB8888, XRGB8888]);
    let tiled = |format| (format, (TILED >> 32) as u32, TILED as u32);
    assert_eq!(
        events.modifiers,
        [
            (ARGB8888, 0, 0),
            tiled(ARGB8888),
            (XRGB8888, 0, 0),
            tiled(XRGB8888)
        ]
    );
}

#[test]
fn dmabuf_v4_sends_one_tranche_with_a_sealed_table_of_the_offered_modifiers() {
    let fixture = Fixture::new();
    let _stub = fixture.start([1280, 720]);
    let (_connection, globals, mut queue) = fixture.connect();
    let handle = queue.handle();
    let dmabuf: dmabuf::ZwpLinuxDmabufV1 = globals.bind(&handle, 4..=4, ()).unwrap();
    let _feedback = dmabuf.get_default_feedback(&handle, ());
    let mut events = Events::default();
    queue.roundtrip(&mut events).unwrap();

    assert!(events.formats.is_empty());
    assert!(events.modifiers.is_empty());
    let [
        feedback::Event::FormatTable { fd, size },
        feedback::Event::MainDevice { device: main },
        feedback::Event::TrancheTargetDevice { device: target },
        feedback::Event::TrancheFormats { indices },
        feedback::Event::TrancheFlags { flags },
        feedback::Event::TrancheDone,
        feedback::Event::Done,
    ] = events.feedback.as_slice()
    else {
        panic!("unexpected DMA-BUF feedback: {:?}", events.feedback);
    };
    let device = rustix::fs::stat(RENDER_NODE).unwrap();
    assert_eq!(main.as_slice(), device.st_rdev.to_ne_bytes());
    assert_eq!(target, main);
    assert_eq!(
        indices.as_slice(),
        (0_u16..4).flat_map(u16::to_ne_bytes).collect::<Vec<_>>()
    );
    assert_eq!(*flags, WEnum::Value(feedback::TrancheFlags::empty()));
    assert_eq!(*size, 64);
    assert_eq!(
        rustix::fs::fcntl_get_seals(fd).unwrap(),
        SealFlags::WRITE | SealFlags::GROW | SealFlags::SHRINK | SealFlags::SEAL,
    );
    let mut table = [0_u8; 64];
    let read = rustix::io::pread(fd, &mut table[..], 0).unwrap();
    assert_eq!(read, table.len());
    let expected = [
        (ARGB8888, 0),
        (ARGB8888, TILED),
        (XRGB8888, 0),
        (XRGB8888, TILED),
    ];
    for (entry, (format, modifier)) in table.as_chunks::<16>().0.iter().zip(expected) {
        assert_eq!(entry[..4], format.to_ne_bytes());
        assert_eq!(entry[4..8], [0; 4]);
        assert_eq!(entry[8..], modifier.to_ne_bytes());
    }
}

fn assert_protocol_error(queue: &mut EventQueue<Events>, interface: &str, code: u32) {
    let error = queue.roundtrip(&mut Events::default()).unwrap_err();
    let DispatchError::Backend(WaylandError::Protocol(error)) = error else {
        panic!("expected Wayland protocol error, got {error:?}");
    };
    assert_eq!(error.object_interface, interface);
    assert_eq!(error.code, code);
}

#[test]
fn dmabuf_add_rejects_modifiers_it_did_not_offer() {
    let fixture = Fixture::new();
    let _stub = fixture.start([1280, 720]);
    let fd = File::open(RENDER_NODE).unwrap();
    for (hi, lo) in [(1, 0), (0, 1)] {
        let (_connection, globals, mut queue) = fixture.connect();
        let handle = queue.handle();
        let dmabuf: dmabuf::ZwpLinuxDmabufV1 = globals.bind(&handle, 4..=4, ()).unwrap();
        let params = dmabuf.create_params(&handle, ());
        params.add(fd.as_fd(), 0, 0, 4, hi, lo);
        assert_protocol_error(
            &mut queue,
            "zwp_linux_buffer_params_v1",
            buffer_params::Error::InvalidFormat as u32,
        );
    }
}

#[test]
fn dmabuf_create_reports_failure_for_an_unadvertised_format() {
    let fixture = Fixture::new();
    let _stub = fixture.start([1280, 720]);
    let (_connection, globals, mut queue) = fixture.connect();
    let handle = queue.handle();
    let dmabuf: dmabuf::ZwpLinuxDmabufV1 = globals.bind(&handle, 4..=4, ()).unwrap();
    let params = dmabuf.create_params(&handle, ());
    let fd = File::open(RENDER_NODE).unwrap();
    params.add(fd.as_fd(), 0, 0, 4, 0, 0);
    params.create(1, 1, 0, buffer_params::Flags::empty());
    let mut events = Events::default();
    queue.roundtrip(&mut events).unwrap();
    assert_eq!(events.dmabuf_create_failures, 1);
    assert_eq!(events.dmabuf_created, 0);
}

#[test]
fn dmabuf_create_immed_rejects_an_unadvertised_format() {
    let fixture = Fixture::new();
    let _stub = fixture.start([1280, 720]);
    let (_connection, globals, mut queue) = fixture.connect();
    let handle = queue.handle();
    let dmabuf: dmabuf::ZwpLinuxDmabufV1 = globals.bind(&handle, 4..=4, ()).unwrap();
    let params = dmabuf.create_params(&handle, ());
    let fd = File::open(RENDER_NODE).unwrap();
    params.add(fd.as_fd(), 0, 0, 4, 0, 0);
    let _buffer = params.create_immed(1, 1, 0, buffer_params::Flags::empty(), &handle, ());
    assert_protocol_error(
        &mut queue,
        "zwp_linux_buffer_params_v1",
        buffer_params::Error::InvalidFormat as u32,
    );
    let _healthy_client = fixture.connect();
}

#[test]
fn shm_create_buffer_rejects_an_unadvertised_format() {
    let fixture = Fixture::new();
    let _stub = fixture.start([1280, 720]);
    let (_connection, globals, mut queue) = fixture.connect();
    let handle = queue.handle();
    let shm: wl_shm::WlShm = globals.bind(&handle, 1..=1, ()).unwrap();
    let fd = File::open(RENDER_NODE).unwrap();
    let pool = shm.create_pool(fd.as_fd(), 4, &handle, ());
    let _buffer = pool.create_buffer(0, 1, 1, 4, wl_shm::Format::Rgb565, &handle, ());
    assert_protocol_error(
        &mut queue,
        "wl_shm_pool",
        wl_shm::Error::InvalidFormat as u32,
    );
    let _healthy_client = fixture.connect();
}

#[test]
fn output_advertises_physical_mode_and_scale_one() {
    let fixture = Fixture::new();
    let _stub = fixture.start([1397, 843]);
    let (_connection, globals, mut queue) = fixture.connect();
    let _output: wl_output::WlOutput = globals.bind(&queue.handle(), 4..=4, ()).unwrap();
    let mut events = Events::default();
    queue.roundtrip(&mut events).unwrap();

    let [
        wl_output::Event::Geometry { .. },
        wl_output::Event::Mode {
            flags,
            width,
            height,
            refresh,
        },
        wl_output::Event::Scale { factor },
        wl_output::Event::Name { name },
        wl_output::Event::Description { description },
        wl_output::Event::Done,
    ] = events.output.as_slice()
    else {
        panic!("unexpected output events: {:?}", events.output);
    };
    assert_eq!((*width, *height, *refresh), (1397, 843, 60_000));
    assert_eq!(
        *flags,
        WEnum::Value(wl_output::Mode::Current | wl_output::Mode::Preferred)
    );
    assert_eq!(*factor, 1);
    assert!(!name.is_empty());
    assert!(!description.is_empty());
}

#[test]
#[should_panic(expected = "Wayland requested_output mutex poisoned")]
fn set_view_panics_when_requested_output_is_poisoned() {
    let fixture = Fixture::new();
    let stub = fixture.start([1397, 843]);
    let requested_output = Arc::clone(&stub.requested_output);
    let poison = std::thread::spawn(move || {
        let _guard = requested_output.lock().unwrap();
        panic!("poison requested_output while holding its lock");
    });
    assert!(poison.join().is_err());

    stub.set_view(crate::CefViewId::FIRST, [3000, 2000]);
}

#[test]
fn output_resize_updates_bound_and_new_clients_once() {
    let fixture = Fixture::new();
    let stub = fixture.start([1397, 843]);
    let (_connection, globals, mut queue) = fixture.connect();
    let _output: wl_output::WlOutput = globals.bind(&queue.handle(), 4..=4, ()).unwrap();
    let (_v1_connection, v1_globals, mut v1_queue) = fixture.connect();
    let _v1_output: wl_output::WlOutput = v1_globals.bind(&v1_queue.handle(), 1..=1, ()).unwrap();
    let mut events = Events::default();
    let mut v1_events = Events::default();
    queue.roundtrip(&mut events).unwrap();
    v1_queue.roundtrip(&mut v1_events).unwrap();
    events.output.clear();
    v1_events.output.clear();

    stub.set_view(crate::CefViewId::FIRST, [3000, 2000]);
    queue.roundtrip(&mut events).unwrap();
    v1_queue.roundtrip(&mut v1_events).unwrap();
    let (_new_connection, new_globals, mut new_queue) = fixture.connect();
    let _new_output: wl_output::WlOutput =
        new_globals.bind(&new_queue.handle(), 4..=4, ()).unwrap();
    let mut new_events = Events::default();
    new_queue.roundtrip(&mut new_events).unwrap();

    let assert_mode = |event: &wl_output::Event| {
        let wl_output::Event::Mode {
            flags,
            width,
            height,
            refresh,
        } = event
        else {
            panic!("expected resized mode, got {event:?}");
        };
        assert_eq!((*width, *height, *refresh), (3000, 2000, 60_000));
        assert_eq!(
            *flags,
            WEnum::Value(wl_output::Mode::Current | wl_output::Mode::Preferred)
        );
    };
    let [mode, wl_output::Event::Done] = events.output.as_slice() else {
        panic!("expected mode and done, got {:?}", events.output);
    };
    assert_mode(mode);
    let [mode] = v1_events.output.as_slice() else {
        panic!("expected only mode for v1, got {:?}", v1_events.output);
    };
    assert_mode(mode);
    let [
        wl_output::Event::Geometry { .. },
        mode,
        wl_output::Event::Scale { .. },
        wl_output::Event::Name { .. },
        wl_output::Event::Description { .. },
        wl_output::Event::Done,
    ] = new_events.output.as_slice()
    else {
        panic!("expected one initial mode, got {:?}", new_events.output);
    };
    assert_mode(mode);

    events.output.clear();
    stub.set_view(crate::CefViewId::FIRST, [3000, 2000]);
    queue.roundtrip(&mut events).unwrap();
    assert!(
        events.output.is_empty(),
        "duplicate resize emitted an event"
    );
}

#[test]
fn output_covers_every_unclosed_view() {
    let fixture = Fixture::new();
    let first = crate::CefViewId::FIRST;
    let second = first.next().unwrap();
    let third = second.next().unwrap();
    let stub = fixture.start([1200, 800]);
    assert!(stub.set_view(second, [600, 1000]));
    let (_connection, globals, mut queue) = fixture.connect();
    let _output: wl_output::WlOutput = globals.bind(&queue.handle(), 4..=4, ()).unwrap();
    let mut events = Events::default();
    queue.roundtrip(&mut events).unwrap();
    let mut modes = |events: &mut Events| -> Vec<(i32, i32)> {
        queue.roundtrip(events).unwrap();
        let modes = events
            .output
            .iter()
            .filter_map(|event| match event {
                wl_output::Event::Mode { width, height, .. } => Some((*width, *height)),
                _ => None,
            })
            .collect();
        events.output.clear();
        modes
    };
    assert_eq!(modes(&mut events), [(1200, 1000)]);

    // A view growing past the output raises it.
    assert!(stub.set_view(third, [1600, 700]));
    assert_eq!(modes(&mut events), [(1600, 1000)]);
    // Views within the output leave it as it is.
    assert!(!stub.set_view(first, [1000, 900]));
    assert!(!stub.set_view(third, [1600, 700]));
    assert_eq!(modes(&mut events), []);
    // The largest view leaves: the output falls to the next maximum.
    stub.remove_view(third);
    assert_eq!(modes(&mut events), [(1000, 1000)]);
    stub.remove_view(second);
    assert_eq!(modes(&mut events), [(1000, 900)]);
}

#[test]
fn commit_completes_a_surface_frame_callback() {
    let fixture = Fixture::new();
    let _stub = fixture.start([1280, 720]);
    let (_connection, globals, mut queue) = fixture.connect();
    let handle = queue.handle();
    let compositor: wl_compositor::WlCompositor = globals.bind(&handle, 4..=4, ()).unwrap();
    let surface = compositor.create_surface(&handle, ());
    let _callback = surface.frame(&handle, ());
    let mut events = Events::default();
    queue.roundtrip(&mut events).unwrap();
    assert_eq!(events.frame_done, 0);

    surface.commit();
    queue.roundtrip(&mut events).unwrap();
    assert_eq!(events.frame_done, 1);

    surface.commit();
    queue.roundtrip(&mut events).unwrap();
    assert_eq!(events.frame_done, 1);
}

#[test]
fn regular_file_is_rejected_as_a_render_node() {
    let fixture = Fixture::new();
    let node = fixture.root.join("regular");
    File::create(&node).unwrap();
    let error = WaylandStub::start(
        &fixture.socket,
        &node,
        crate::CefViewId::FIRST,
        [1280, 720],
        FrameModifiers::new(vec![0]).unwrap(),
    )
    .unwrap_err();
    assert!(
        error.to_string().contains("is not a character device"),
        "{error}"
    );
    assert!(!fixture.socket.exists());
}

#[test]
fn drop_joins_worker_closes_clients_and_removes_socket() {
    let fixture = Fixture::new();
    let stub = fixture.start([1280, 720]);
    let mut idle_stream = UnixStream::connect(&fixture.socket).unwrap();
    let client = Connection::from_socket(idle_stream.try_clone().unwrap()).unwrap();
    client.roundtrip().unwrap();
    idle_stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let directory = fixture.socket.parent().unwrap();
    assert_eq!(
        fs::metadata(directory).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert!(fixture.socket.exists());
    let worker_connections = Arc::downgrade(&stub.connections);

    drop(stub);

    assert!(worker_connections.upgrade().is_none());
    assert_eq!(idle_stream.read(&mut [0]).unwrap(), 0);
    assert!(!fixture.socket.exists());
    assert!(!fixture.socket.with_extension("lock").exists());
}

#[test]
fn object_limit_counts_live_objects_and_disconnects_only_that_client() {
    let fixture = Fixture::new();
    let _stub = fixture.start([1280, 720]);
    let (_connection, globals, mut queue) = fixture.connect();
    let handle = queue.handle();
    let compositor: wl_compositor::WlCompositor = globals.bind(&handle, 4..=4, ()).unwrap();
    let mut events = Events::default();
    // Display, registry and compositor take three slots.
    for index in 1..(4096 - 3) {
        compositor.create_region(&handle, ());
        if index % 64 == 0 {
            queue.roundtrip(&mut events).unwrap();
        }
    }
    let region = compositor.create_region(&handle, ());
    queue.roundtrip(&mut events).unwrap();
    region.destroy();
    compositor.create_region(&handle, ());
    queue.roundtrip(&mut events).unwrap();
    compositor.create_region(&handle, ());
    assert!(queue.roundtrip(&mut events).is_err());

    let _healthy_client = fixture.connect();
}

#[test]
fn object_limit_includes_registries_created_by_the_backend() {
    let fixture = Fixture::new();
    let _stub = fixture.start([1280, 720]);
    let (connection, _globals, mut queue) = fixture.connect();
    let handle = queue.handle();
    let display = connection.display();
    let mut events = Events::default();
    // Display and the registry created by fixture.connect() take two slots.
    for index in 1..=(4096 - 2) {
        display.get_registry(&handle, ());
        if index % 8 == 0 {
            queue.roundtrip(&mut events).unwrap();
        }
    }
    queue.roundtrip(&mut events).unwrap();
    display.get_registry(&handle, ());
    assert!(queue.roundtrip(&mut events).is_err());
}

#[test]
fn disconnecting_clients_does_not_reset_the_lifetime_limit() {
    let fixture = Fixture::new();
    let _stub = fixture.start([1280, 720]);
    for _ in 0..64 {
        drop(fixture.connect());
    }
    let mut rejected = UnixStream::connect(&fixture.socket).unwrap();
    rejected
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    assert_eq!(rejected.read(&mut [0]).unwrap(), 0);
}
