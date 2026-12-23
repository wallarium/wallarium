//! Session-local destination slots shared by the CEF copy worker and presenter.

use std::sync::{Arc, Mutex, OnceLock};
use wlr_render::{CopyOutcome, DmabufBgra, DmabufPlane, Gpu, WEB_GPU_SLOTS, WebGpuSlots};
use wlr_web::{
    CEF_GPU_SLOTS, CEF_MAX_VIEWS, CefViewId, GpuFrame, GpuFrameError, GpuFrameSink, GpuSlot,
};

const _: () = assert!(
    CEF_GPU_SLOTS as usize == WEB_GPU_SLOTS,
    "CEF GPU slot count must match the renderer"
);

type SlotTexture = (wgpu::Texture, [u32; 2]);

/// The textures of one view's slots the presenter may read: those of its last
/// copied extent.
type Published = (CefViewId, [Option<SlotTexture>; WEB_GPU_SLOTS]);

/// The ring of one view, locked for the whole of a copy into it.
type Ring = Arc<Mutex<WebGpuSlots>>;

/// The destination slots of an instance's views: a ring of [`WEB_GPU_SLOTS`]
/// textures per view, because a ring holds one extent and views differ in size.
/// A view's ring is set up by its first copy and freed by its release.
#[derive(Default)]
pub(crate) struct WebGpuFrames {
    binding: OnceLock<Result<Arc<Gpu>, String>>,
    /// The rings of the views copied so far; `None` before binding and once retired.
    /// Held only to find, add or take a ring: a copy locks its own ring, so
    /// releasing another view never waits for it.
    copying: Mutex<Option<Vec<(CefViewId, Ring)>>>,
    published: Mutex<Vec<Published>>,
}

impl WebGpuFrames {
    pub(crate) fn bind(&self, gpu: &Arc<Gpu>) {
        self.binding.get_or_init(|| {
            // Rings are set up per view later; the device's support is checked once.
            WebGpuSlots::new(gpu)
                .map(|_| {
                    *self
                        .copying
                        .lock()
                        .expect("Web GPU ring list mutex poisoned") =
                        Some(Vec::with_capacity(CEF_MAX_VIEWS));
                    Arc::clone(gpu)
                })
                .map_err(|error| error.to_string())
        });
    }

    /// The texture of `slot` in its view's ring and the extent it was copied at.
    pub(crate) fn slot_texture(&self, slot: GpuSlot) -> Option<SlotTexture> {
        self.published
            .lock()
            .expect("Web GPU slot publication mutex poisoned")
            .iter()
            .find(|(view, _)| *view == slot.view)?
            .1
            .get(usize::try_from(slot.index).ok()?)?
            .clone()
    }

    /// Retires the slots after the copy worker is joined and the presenter has
    /// submitted its last read. Queue retirement also covers a timed-out copy.
    pub(crate) fn retire(&self) {
        let copying = self
            .copying
            .lock()
            .expect("Web GPU ring list mutex poisoned")
            .take();
        let published = std::mem::take(
            &mut *self
                .published
                .lock()
                .expect("Web GPU slot publication mutex poisoned"),
        );
        self.drop_after_submitted_work((copying, published));
    }

    /// Drops `resources` once the queue finished the work submitted so far, which
    /// includes every read of them the presenter submitted.
    fn drop_after_submitted_work(&self, resources: impl Send + 'static) {
        let Some(Ok(gpu)) = self.binding.get() else {
            return;
        };
        // The sink owns the queue, so the callback owns only the retired resources.
        gpu.queue.on_submitted_work_done(move || drop(resources));
        let _ = gpu.device.poll(wgpu::PollType::Poll);
    }
}

impl GpuFrameSink for WebGpuFrames {
    #[allow(
        unsafe_code,
        reason = "imports the CEF-owned DMA-BUF during its callback lease"
    )]
    fn copy_in(
        &self,
        view: CefViewId,
        slot: usize,
        frame: GpuFrame<'_>,
    ) -> Result<(), GpuFrameError> {
        let gpu = self
            .binding
            .get()
            .ok_or(GpuFrameError::Skip)?
            .as_ref()
            .map_err(|reason| GpuFrameError::Failed(reason.clone()))?;
        let ring = {
            let mut copying = self
                .copying
                .lock()
                .expect("Web GPU ring list mutex poisoned");
            let rings = copying
                .as_mut()
                .ok_or_else(|| GpuFrameError::Failed("Web GPU slots retired".into()))?;
            match rings.iter().find(|(id, _)| *id == view) {
                Some((_, ring)) => Arc::clone(ring),
                None if rings.len() < CEF_MAX_VIEWS => {
                    let ring = Arc::new(Mutex::new(
                        WebGpuSlots::new(gpu)
                            .map_err(|error| GpuFrameError::Failed(error.to_string()))?,
                    ));
                    rings.push((view, Arc::clone(&ring)));
                    ring
                }
                None => {
                    return Err(GpuFrameError::Failed(
                        "Web GPU slots of more views than an instance holds".into(),
                    ));
                }
            }
        };
        let mut slots = ring
            .lock()
            .expect("a panicked Web GPU copy may leave the slot state inconsistent");
        let frame = DmabufBgra {
            extent: frame.extent,
            modifier: frame.modifier,
            plane: DmabufPlane {
                fd: frame.fd,
                offset: frame.offset,
                pitch: frame.stride,
            },
        };
        let previous_extent = slots.extent();
        // SAFETY: The worker holds the fd during CEF's callback lease. The
        // helper waits for the host reply before returning to CEF and exits
        // on failure or timeout. The renderer checks the kernel's DMA-BUF
        // identity, size, layout and memory type, then copies only the checked
        // pixel rows into a host-owned slot texture. POLLIN observes pending
        // write fences but cannot stop the untrusted browser writing again.
        // Arbitrary or torn pixels are confined to this frame, and the copy
        // cannot reach host memory or other resources.
        let copied = unsafe { slots.copy_in(gpu, slot, frame) };
        match copied {
            Ok(CopyOutcome::Copied) => {
                let texture = slots
                    .slot_texture(slot)
                    .expect("a successful Web GPU copy initialized the slot");
                let mut published = self
                    .published
                    .lock()
                    .expect("Web GPU slot publication mutex poisoned");
                let at = match published.iter().position(|(id, _)| *id == view) {
                    Some(at) => at,
                    None => {
                        published.push((view, Default::default()));
                        published.len() - 1
                    }
                };
                let textures = &mut published[at].1;
                if previous_extent != Some(frame.extent) {
                    *textures = Default::default();
                }
                textures[slot] = Some(texture);
                Ok(())
            }
            Ok(CopyOutcome::Skipped) => Err(GpuFrameError::Skip),
            Err(error) => Err(GpuFrameError::Failed(error.to_string())),
        }
    }

    fn forget_sources(&self, view: CefViewId) {
        let ring = self
            .copying
            .lock()
            .expect("Web GPU ring list mutex poisoned")
            .as_ref()
            .and_then(|rings| rings.iter().find(|(id, _)| *id == view))
            .map(|(_, ring)| Arc::clone(ring));
        if let Some(ring) = ring {
            ring.lock()
                .expect("a panicked Web GPU copy may leave the slot state inconsistent")
                .forget_imports();
        }
    }

    fn release_view(&self, view: CefViewId) {
        // A copy of another view holds only its own ring.
        let ring = self
            .copying
            .lock()
            .expect("Web GPU ring list mutex poisoned")
            .as_mut()
            .and_then(|rings| {
                let at = rings.iter().position(|(id, _)| *id == view)?;
                Some(rings.swap_remove(at))
            });
        let textures = {
            let mut published = self
                .published
                .lock()
                .expect("Web GPU slot publication mutex poisoned");
            published
                .iter()
                .position(|(id, _)| *id == view)
                .map(|at| published.swap_remove(at))
        };
        self.drop_after_submitted_work((ring, textures));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs::File,
        os::fd::{AsFd, BorrowedFd},
        time::{Duration, Instant},
    };

    fn frame(fd: BorrowedFd<'_>) -> GpuFrame<'_> {
        GpuFrame {
            extent: [1, 1],
            stride: 4,
            offset: 0,
            modifier: 0,
            fd,
        }
    }

    fn slot(view: CefViewId, index: u32, extent: [u32; 2]) -> GpuSlot {
        GpuSlot {
            view,
            index,
            extent,
        }
    }

    #[test]
    fn unbound_sink_skips_without_accessing_the_frame() {
        let sink = WebGpuFrames::default();
        let fd = File::open("/dev/null").unwrap();
        let second = CefViewId::FIRST.next().unwrap();
        for view in [CefViewId::FIRST, second] {
            assert_eq!(
                sink.copy_in(view, 0, frame(fd.as_fd())),
                Err(GpuFrameError::Skip)
            );
            assert!(sink.slot_texture(slot(view, 0, [1, 1])).is_none());
        }
        sink.release_view(second);
    }

    #[test]
    fn unavailable_slots_refuse_copies_with_the_bind_error() {
        let sink = WebGpuFrames::default();
        let reason = "Web GPU slots unavailable: test adapter";
        // Seed the result of a failed bind without opening an adapter.
        assert!(sink.binding.set(Err(reason.into())).is_ok());
        let fd = File::open("/dev/null").unwrap();
        assert_eq!(
            sink.copy_in(CefViewId::FIRST, 0, frame(fd.as_fd())),
            Err(GpuFrameError::Failed(reason.into()))
        );
        assert!(
            sink.slot_texture(slot(CefViewId::FIRST, 0, [1, 1]))
                .is_none()
        );
    }

    #[test]
    fn presenter_can_read_slots_while_copying_is_locked() {
        let sink = Arc::new(WebGpuFrames::default());
        let copy = sink.copying.lock().unwrap();
        let presenter = Arc::clone(&sink);
        let (done, read) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            done.send(presenter.slot_texture(slot(CefViewId::FIRST, 0, [1, 1])))
                .unwrap();
        });
        let texture = read.recv_timeout(Duration::from_secs(1));
        drop(copy);
        worker.join().unwrap();
        assert!(
            texture
                .expect("presenter slot lookup must not wait for the copy")
                .is_none()
        );
    }

    #[test]
    #[ignore = "requires an offscreen Vulkan adapter"]
    fn release_view_does_not_wait_for_a_copy_of_another_view() {
        let Ok(gpu) = Gpu::new(Gpu::instance(), None) else {
            eprintln!("skipped Web GPU release test: no offscreen Vulkan device");
            return;
        };
        let gpu = Arc::new(gpu);
        let sink = Arc::new(WebGpuFrames::default());
        sink.bind(&gpu);
        let Some(Ok(_)) = sink.binding.get() else {
            eprintln!("skipped Web GPU release test: no DMA-BUF import on this device");
            return;
        };
        let second = CefViewId::FIRST.next().unwrap();
        let rings: Vec<(CefViewId, Ring)> = [CefViewId::FIRST, second]
            .into_iter()
            .map(|view| (view, Arc::new(Mutex::new(WebGpuSlots::new(&gpu).unwrap()))))
            .collect();
        let first_ring = Arc::clone(&rings[0].1);
        *sink.copying.lock().unwrap() = Some(rings);
        // A copy into the first view's ring is in progress.
        let copy = first_ring.lock().unwrap();
        let releasing = Arc::clone(&sink);
        let (done, released) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            releasing.release_view(second);
            done.send(()).unwrap();
        });
        let returned = released.recv_timeout(Duration::from_secs(1));
        drop(copy);
        worker.join().unwrap();
        returned.expect("releasing a view must not wait for a copy of another view");
        let copying = sink.copying.lock().unwrap();
        let views: Vec<_> = copying
            .as_ref()
            .unwrap()
            .iter()
            .map(|(view, _)| *view)
            .collect();
        assert_eq!(views, [CefViewId::FIRST]);
    }

    fn synthetic_texture(gpu: &Gpu, [width, height]: [u32; 2]) -> wgpu::Texture {
        gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("synthetic Web GPU slot"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Bgra8Unorm,
            usage: wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        })
    }

    #[test]
    #[ignore = "requires an offscreen Vulkan adapter"]
    fn release_view_keeps_the_other_views_textures() {
        let Ok(gpu) = Gpu::new(Gpu::instance(), None) else {
            eprintln!("skipped Web GPU release test: no offscreen Vulkan device");
            return;
        };
        let gpu = Arc::new(gpu);
        let sink = WebGpuFrames::default();
        // Seed a bound sink with synthetic published slots of two views of
        // different extents; DMA-BUF import is not needed to release them.
        assert!(sink.binding.set(Ok(Arc::clone(&gpu))).is_ok());
        *sink.copying.lock().unwrap() = Some(Vec::new());
        let second = CefViewId::FIRST.next().unwrap();
        let extents = [(CefViewId::FIRST, [2, 1]), (second, [1, 3])];
        for (view, extent) in extents {
            let mut textures: [Option<SlotTexture>; WEB_GPU_SLOTS] = Default::default();
            for texture in &mut textures[..2] {
                *texture = Some((synthetic_texture(&gpu, extent), extent));
            }
            sink.published.lock().unwrap().push((view, textures));
        }
        for (view, extent) in extents {
            let (_, published) = sink.slot_texture(slot(view, 1, extent)).unwrap();
            assert_eq!(published, extent);
        }

        sink.release_view(second);
        let _ = gpu.device.poll(wgpu::PollType::wait_indefinitely());
        assert!(sink.slot_texture(slot(second, 0, [1, 3])).is_none());
        for index in 0..2 {
            let (texture, extent) = sink
                .slot_texture(slot(CefViewId::FIRST, index, [2, 1]))
                .expect("the first view keeps its slots");
            assert_eq!(extent, [2, 1]);
            assert_eq!(texture.width(), 2);
        }
        // A second release of the same view finds nothing to free.
        sink.release_view(second);
        assert_eq!(sink.published.lock().unwrap().len(), 1);
        sink.retire();
        assert!(
            sink.slot_texture(slot(CefViewId::FIRST, 0, [2, 1]))
                .is_none()
        );
    }

    /// The first paint of `view` that passed readiness; earlier ones are recycled.
    fn ready_paint(
        session: &mut wlr_web::CefInstance,
        view: CefViewId,
        until: Instant,
    ) -> wlr_web::OwnedPaint {
        loop {
            let next = paint(session, view, until);
            if matches!(
                session.view(view).unwrap().document_state(),
                wlr_web::CefDocumentState::Ready { .. }
            ) {
                return next;
            }
            session.view_mut(view).unwrap().recycle_paint(next).unwrap();
        }
    }

    /// The next paint of `view`, servicing the instance while it waits.
    fn paint(
        session: &mut wlr_web::CefInstance,
        view: CefViewId,
        until: Instant,
    ) -> wlr_web::OwnedPaint {
        loop {
            assert!(
                Instant::now() < until,
                "bounded paint of view {}: {}",
                view.get(),
                session.diagnostics()
            );
            match session
                .view_mut(view)
                .expect("open view")
                .poll_frame()
                .expect("owned CEF stream")
            {
                wlr_web::CefPoll::Frame(paint) => return paint,
                wlr_web::CefPoll::Pending => std::thread::sleep(Duration::from_millis(2)),
                wlr_web::CefPoll::Stopped => {
                    panic!("stopped before a paint of view {}", view.get())
                }
            }
        }
    }

    /// The authored anchors of the animation page in the texture of `slot`:
    /// red, green, blue and white quarters at 85 % of its height.
    fn assert_anchors(gpu: &Gpu, sink: &WebGpuFrames, slot: GpuSlot) {
        let (texture, extent) = sink.slot_texture(slot).expect("published slot texture");
        assert_eq!(extent, slot.extent);
        let mut renderer =
            wlr_render::FrameRenderer::new(gpu, wgpu::TextureFormat::Rgba8Unorm).unwrap();
        renderer.present_web_texture(gpu, &texture, extent).unwrap();
        let rgba = renderer.capture(gpu, extent).unwrap();
        let [width, height] = extent.map(|side| side as usize);
        let y = height * 85 / 100;
        for (quarter, expected) in [
            [255, 0, 0, 255],
            [0, 255, 0, 255],
            [0, 0, 255, 255],
            [255, 255, 255, 255],
        ]
        .into_iter()
        .enumerate()
        {
            let x = width * (2 * quarter + 1) / 8;
            let at = (y * width + x) * 4;
            assert_eq!(
                rgba[at..at + 4],
                expected,
                "anchor {quarter} of view {} at {extent:?}",
                slot.view.get()
            );
        }
    }

    /// A browser of the fixture `project` with its declared user properties on the
    /// DMA-BUF frame path.
    fn dmabuf_session(
        project: &str,
        viewport: wlr_web::CefViewport,
    ) -> (wlr_web::CefInstance, Arc<Gpu>, Arc<WebGpuFrames>) {
        let helper = std::env::var_os("WLR_CEF_HELPER").expect("WLR_CEF_HELPER required");
        let runtime = std::env::var_os("WLR_CEF_RUNTIME").expect("WLR_CEF_RUNTIME required");
        let config = wlr_web::CefConfig::new(
            std::path::Path::new(&helper),
            std::path::Path::new(&runtime),
        )
        .expect("CEF configuration")
        .with_lifetime(wlr_web::CefLifetime::Bounded(Duration::from_secs(60)))
        .expect("CEF lifetime");
        let config = crate::web::hardware_or_software(config).expect("system hardware WebGL");
        assert!(
            config.dmabuf_frames_supported(),
            "DMA-BUF frame path unavailable on this GPU"
        );
        let gpu = crate::gpu_policy::process().expect("GPU policy").open();
        let gpu = Arc::new(gpu.expect("Vulkan adapter"));
        let sink = Arc::new(WebGpuFrames::default());
        sink.bind(&gpu);
        let config = config.with_gpu_frames(Arc::clone(&sink) as Arc<dyn GpuFrameSink>);
        let project = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/web")
            .join(project);
        let properties = wlr_content::load_project(&project)
            .expect("fixture project")
            .property_snapshot()
            .expect("fixture properties");
        let config = config
            .with_user_properties(&properties)
            .expect("fixture properties fit");
        let session = wlr_web::CefInstance::launch_project_scaled(
            &config,
            wlr_web::WebAssets::open(&project, "index.html").expect("fixture project"),
            viewport,
        )
        .expect("launched CEF instance");
        assert!(
            session.gpu_frames_active(),
            "DMA-BUF frame path unavailable on this GPU"
        );
        (session, gpu, sink)
    }

    /// DMA-BUF descriptors this process holds: the pins of kept imports.
    fn dmabuf_descriptors() -> usize {
        std::fs::read_dir("/proc/self/fd")
            .expect("own descriptors")
            .filter_map(|entry| std::fs::read_link(entry.ok()?.path()).ok())
            .filter(|target| target.to_string_lossy().starts_with("/dmabuf:"))
            .count()
    }

    /// Services the session until its browser confirmed `status`, returning every
    /// paint; the number of GPU paints delivered.
    fn settle(
        session: &mut wlr_web::CefInstance,
        status: wlr_web::CefBrowserActivityStatus,
    ) -> u32 {
        let until = Instant::now() + Duration::from_secs(10);
        let mut paints = 0;
        loop {
            let mut view = session.view_mut(CefViewId::FIRST).unwrap();
            if let wlr_web::CefPoll::Frame(paint) = view.poll_frame().expect("owned CEF stream") {
                paints += u32::from(paint.gpu_slot().is_some());
                let mut view = session.view_mut(CefViewId::FIRST).unwrap();
                view.recycle_paint(paint).unwrap();
                continue;
            }
            let reached = session
                .view(CefViewId::FIRST)
                .unwrap()
                .browser_activity()
                .unwrap()
                == status;
            // A resumed page is current again with its first paint.
            if reached && (status == wlr_web::CefBrowserActivityStatus::Paused || paints > 0) {
                return paints;
            }
            assert!(
                Instant::now() < until,
                "{status:?}: {}",
                session.diagnostics()
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// The page is black until its property listener paints it red, and then it is
    /// static. Its first frame, of every start, already shows the property.
    #[test]
    #[ignore = "requires WLR_CEF_HELPER/WLR_CEF_RUNTIME and a GPU with DMA-BUF modifiers"]
    fn the_first_frame_of_a_static_page_shows_its_properties() {
        for start in 0..10 {
            let viewport = wlr_web::CefViewport::new([320, 200], 120).unwrap();
            let (mut session, gpu, sink) = dmabuf_session("user-properties", viewport);
            let until = Instant::now() + Duration::from_secs(20);
            let first = paint(&mut session, CefViewId::FIRST, until);
            assert_eq!(first.sequence, 1, "start {start}");
            assert!(
                matches!(
                    session.view(CefViewId::FIRST).unwrap().document_state(),
                    wlr_web::CefDocumentState::Ready { .. }
                ),
                "start {start}: the first frame confirms the page"
            );
            let slot = first.gpu_slot().expect("a GPU paint");
            let (texture, extent) = sink.slot_texture(slot).expect("published slot texture");
            let mut renderer =
                wlr_render::FrameRenderer::new(&gpu, wgpu::TextureFormat::Rgba8Unorm).unwrap();
            renderer
                .present_web_texture(&gpu, &texture, extent)
                .unwrap();
            let rgba = renderer.capture(&gpu, extent).unwrap();
            assert!(
                rgba.as_chunks::<4>()
                    .0
                    .iter()
                    .all(|pixel| *pixel == [255, 0, 0, 255]),
                "start {start}: every pixel has the property's colour"
            );
            session
                .view_mut(CefViewId::FIRST)
                .unwrap()
                .recycle_paint(first)
                .unwrap();
            session.stop().unwrap();
            sink.retire();
        }
    }

    /// The browser allocates new capture buffers after every pause, and a static
    /// page paints too little to age the old imports out.
    #[test]
    #[ignore = "requires WLR_CEF_HELPER/WLR_CEF_RUNTIME and a GPU with DMA-BUF modifiers"]
    fn pauses_of_a_static_page_keep_no_browser_buffer() {
        use wlr_web::{CefBrowserActivity, CefBrowserActivityStatus};
        let viewport = wlr_web::CefViewport::new([320, 200], 120).unwrap();
        let (mut session, _gpu, sink) = dmabuf_session("cadence/static", viewport);
        let until = Instant::now() + Duration::from_secs(20);
        let first = ready_paint(&mut session, CefViewId::FIRST, until);
        assert!(first.gpu_slot().is_some());
        session
            .view_mut(CefViewId::FIRST)
            .unwrap()
            .recycle_paint(first)
            .unwrap();
        for pause in 0..12 {
            assert!(
                dmabuf_descriptors() > 0,
                "the current buffers stay imported"
            );
            for (activity, status) in [
                (CefBrowserActivity::Paused, CefBrowserActivityStatus::Paused),
                (CefBrowserActivity::Active, CefBrowserActivityStatus::Active),
            ] {
                let mut view = session.view_mut(CefViewId::FIRST).unwrap();
                view.request_browser_activity(activity).unwrap();
                settle(&mut session, status);
                if activity == CefBrowserActivity::Paused {
                    assert_eq!(dmabuf_descriptors(), 0, "after pause {pause}");
                }
            }
        }
        session.stop().unwrap();
        sink.retire();
    }

    #[test]
    #[ignore = "requires WLR_CEF_HELPER/WLR_CEF_RUNTIME and a GPU with DMA-BUF modifiers"]
    fn two_views_on_the_dmabuf_path_present_their_own_extents() {
        let first_viewport = wlr_web::CefViewport::new([320, 200], 120).unwrap();
        // Taller than the first view: the stub's output grows for it.
        let second_viewport = wlr_web::CefViewport::new([256, 400], 120).unwrap();
        let (mut session, gpu, sink) = dmabuf_session("cadence/animation", first_viewport);
        let until = Instant::now() + Duration::from_secs(20);
        let first = ready_paint(&mut session, CefViewId::FIRST, until);
        let second = session.create_view(second_viewport).unwrap();
        let other = ready_paint(&mut session, second, until);
        assert!(
            session.gpu_frames_active(),
            "DMA-BUF frame path unavailable on this GPU"
        );
        for (paint, view, viewport) in [
            (&first, CefViewId::FIRST, first_viewport),
            (&other, second, second_viewport),
        ] {
            assert!(
                matches!(
                    session.view(view).unwrap().document_state(),
                    wlr_web::CefDocumentState::Ready { .. }
                ),
                "view {} passed readiness",
                view.get()
            );
            let slot = paint.gpu_slot().expect("a GPU paint");
            assert_eq!(slot.view, view);
            assert_eq!(slot.extent, viewport.physical_size());
            assert_eq!([paint.width, paint.height], viewport.physical_size());
            assert_anchors(&gpu, &sink, slot);
        }
        let released = other.gpu_slot().unwrap();
        session
            .view_mut(CefViewId::FIRST)
            .unwrap()
            .recycle_paint(first)
            .unwrap();
        session
            .view_mut(second)
            .unwrap()
            .recycle_paint(other)
            .unwrap();

        session.close_view(second).unwrap();
        let closed = Instant::now();
        let mut painted_after = 0;
        // Chromium answers the output growing for the second view with one
        // software paint of the first view; it stays queued until polled here.
        let mut cpu_paints = 0;
        let mut gpu_seen = false;
        while closed.elapsed() < Duration::from_secs(1) || painted_after == 0 {
            let next = paint(
                &mut session,
                CefViewId::FIRST,
                closed + Duration::from_secs(3),
            );
            match next.gpu_slot() {
                Some(slot) => {
                    assert_eq!(slot.view, CefViewId::FIRST);
                    gpu_seen = true;
                }
                None => {
                    cpu_paints += 1;
                    assert!(
                        !gpu_seen && cpu_paints == 1,
                        "only the queued software paint precedes the GPU stream"
                    );
                }
            }
            if closed.elapsed() >= Duration::from_secs(1) {
                painted_after += 1;
            }
            session
                .view_mut(CefViewId::FIRST)
                .unwrap()
                .recycle_paint(next)
                .unwrap();
        }
        assert!(session.gpu_frames_active());
        assert!(
            sink.slot_texture(released).is_none(),
            "the closed view's ring is released"
        );
        session.stop().unwrap();
        sink.retire();
    }
}
