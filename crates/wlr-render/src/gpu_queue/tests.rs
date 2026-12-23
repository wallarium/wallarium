//! The lock seen through the calls that take it, on wgpu's noop backend: a
//! device and a surface without a GPU or a window.
//!
//! A present is not run: that backend acquires no frame. It cannot skip the
//! lock either, because the queue is reached only through it.
use std::sync::Mutex;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::thread;
use std::time::Duration;

use wgpu::rwh;

use super::*;

/// How long a call that must wait is watched.
const BLOCKED: Duration = Duration::from_millis(200);
/// A bound for calls that must finish.
const FINISHED: Duration = Duration::from_secs(20);

fn gpu() -> Gpu {
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
    descriptor.backends = wgpu::Backends::NOOP;
    descriptor.backend_options.noop.enable = true;
    Gpu::new(GpuInstance::new(descriptor), None).expect("noop device")
}

/// A target whose destruction reports itself and then lasts until released.
struct Window {
    dropping: Sender<()>,
    /// A surface target must be `Sync`.
    release: Mutex<Receiver<()>>,
}

impl Drop for Window {
    fn drop(&mut self) {
        let _ = self.dropping.send(());
        // Fails at once when the test dropped the sender.
        let release = self.release.get_mut().expect("nothing else locks it");
        let _ = release.recv_timeout(FINISHED);
    }
}

impl rwh::HasDisplayHandle for Window {
    fn display_handle(&self) -> Result<rwh::DisplayHandle<'_>, rwh::HandleError> {
        Ok(rwh::DisplayHandle::windows())
    }
}

#[allow(unsafe_code, reason = "names a window for a backend without windows")]
impl rwh::HasWindowHandle for Window {
    fn window_handle(&self) -> Result<rwh::WindowHandle<'_>, rwh::HandleError> {
        let handle = rwh::WebWindowHandle::new(1);
        // SAFETY: The handle is a plain number, and the noop backend ignores it.
        Ok(unsafe { rwh::WindowHandle::borrow_raw(handle.into()) })
    }
}

/// A surface, the report of its target's destruction and what ends it.
fn surface(gpu: &Gpu) -> (GpuSurface, Receiver<()>, Sender<()>) {
    let (dropping, dropped) = channel();
    let (finish, release) = channel();
    let window = Window {
        dropping,
        release: Mutex::new(release),
    };
    let surface = gpu
        .instance
        .create_surface(window)
        .and_then(|surface| gpu.bind_surface(surface))
        .expect("noop surface");
    (surface, dropped, finish)
}

/// Runs `change` while another thread is inside a submission.
fn assert_waits_for_a_submission(gpu: &Gpu, change: impl FnOnce() + Send) {
    let (entered, inside) = channel();
    let (leave, left) = channel::<()>();
    let (done, finished) = channel();
    thread::scope(|scope| {
        scope.spawn(move || {
            // The submission takes its commands under the lock.
            gpu.queue.submit(std::iter::from_fn(|| {
                entered.send(()).expect("the test waits");
                let _ = left.recv_timeout(FINISHED);
                None
            }));
        });
        inside.recv_timeout(FINISHED).expect("the submission began");
        scope.spawn(move || {
            change();
            let _ = done.send(());
        });
        assert_eq!(
            finished.recv_timeout(BLOCKED),
            Err(RecvTimeoutError::Timeout),
            "the surface changed during a submission"
        );
        drop(leave);
        finished
            .recv_timeout(FINISHED)
            .expect("the change continues after the submission");
    });
}

#[test]
fn a_surface_is_configured_after_the_submission_in_progress() {
    let gpu = gpu();
    let (surface, _dropped, finish) = surface(&gpu);
    drop(finish);
    let config = wgpu::SurfaceConfiguration {
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        format: wgpu::TextureFormat::Bgra8Unorm,
        color_space: wgpu::SurfaceColorSpace::Auto,
        width: 1,
        height: 1,
        present_mode: wgpu::PresentMode::Fifo,
        desired_maximum_frame_latency: 2,
        alpha_mode: wgpu::CompositeAlphaMode::Opaque,
        view_formats: Vec::new(),
    };
    assert_waits_for_a_submission(&gpu, || {
        // The noop backend has no surface formats and refuses the configuration.
        let refused = gpu.device.push_error_scope(wgpu::ErrorFilter::Validation);
        surface.configure(&config);
        assert!(pollster::block_on(refused.pop()).is_some());
    });
}

#[test]
fn a_surface_is_destroyed_after_the_submission_in_progress() {
    let gpu = gpu();
    let (surface, _dropped, finish) = surface(&gpu);
    drop(finish);
    assert_waits_for_a_submission(&gpu, || drop(surface));
}

#[test]
fn queue_work_waits_for_the_surface_change_in_progress() {
    let gpu = gpu();
    let readback = gpu.device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: 4,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let work: [(&str, &(dyn Fn() + Sync)); 3] = [
        ("submit", &|| {
            gpu.queue.submit([]);
        }),
        ("on_submitted_work_done", &|| {
            gpu.queue.on_submitted_work_done(|| {});
        }),
        ("map_read", &|| {
            gpu.queue.map_read(readback.slice(..), |_| {})
        }),
    ];
    for (name, work) in work {
        let (surface, dropped, finish) = surface(&gpu);
        let (done, finished) = channel();
        thread::scope(|scope| {
            scope.spawn(move || drop(surface));
            dropped
                .recv_timeout(FINISHED)
                .expect("the surface is being destroyed");
            scope.spawn(move || {
                work();
                let _ = done.send(());
            });
            assert_eq!(
                finished.recv_timeout(BLOCKED),
                Err(RecvTimeoutError::Timeout),
                "{name} reached the queue during a surface change"
            );
            drop(finish);
            finished
                .recv_timeout(FINISHED)
                .unwrap_or_else(|_| panic!("{name} continues after the surface change"));
        });
    }
}

/// The device of another instance cannot present the surface; refusing it leaves the
/// target to its owner.
#[test]
fn a_surface_of_another_instance_is_refused() {
    let (gpu, other) = (self::gpu(), self::gpu());
    let (dropping, dropped) = channel();
    let (finish, release) = channel();
    drop(finish);
    let window = Window {
        dropping,
        release: Mutex::new(release),
    };
    let surface = other.instance.create_surface(window).expect("noop surface");
    assert!(gpu.bind_surface(surface).is_err());
    dropped
        .recv_timeout(FINISHED)
        .expect("the refused surface lets its target go");
}
