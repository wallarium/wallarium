//! Owned wgpu renderer for the explicitly supported image/effect scene profile.
mod authored;
#[cfg(all(test, target_os = "linux"))]
mod authored_base_gpu_tests;
#[cfg(test)]
mod authored_gpu_tests;
mod bloom;
mod camera;
#[cfg(test)]
mod camera_offscreen_tests;
mod camera_shake;
#[cfg(test)]
mod camera_shake_tests;
#[cfg(target_os = "linux")]
mod dmabuf;
#[cfg(target_os = "linux")]
pub use dmabuf::{
    CopyOutcome, DmabufBgra, DmabufPlane, DmabufYuv420, WEB_GPU_SLOTS, WebGpuSlots,
    web_frame_modifiers,
};
mod effect_cache;
mod frame;
mod gpu_budget;
mod gpu_queue;
pub use gpu_queue::{GpuInstance, GpuQueue, GpuSurface};
mod gpu_timing;
mod layer_work;
mod material_storage;
mod pipeline_builds;
mod pipeline_cache;
mod production;
#[cfg(test)]
mod pulse_legacy_tests;
mod puppet;
#[cfg(test)]
mod puppet_tests;
#[cfg(test)]
mod scene_thumbnail_gpu_tests;
mod scene_thumbnails;
use pipeline_builds::{Builds, BuiltPipeline};
pub use pipeline_cache::{CompiledPipelines, PipelineStore};
use pipeline_cache::{EntryPoint, Pipeline, PipelineCaches, ShaderModule};
pub use production::ProductionStatistics;
pub use scene_thumbnails::MediaThumbnail;

/// GPU memory profile for one scene and the GPU storage needed to display or capture it.
///
/// The reservation ledger checks retained storage and the initialization peak
/// before the first GPU allocation. Live replacements, capture, and Shared
/// targets and surfaces use the same profile (decision `scene/gpu-profile-1536mib`).
/// The fixed budget accommodates heavy authored scenes and protects system RAM on iGPUs.
pub const SCENE_GPU_PROFILE_BYTES: u64 = 1536 * 1024 * 1024;
/// Human-readable [`SCENE_GPU_PROFILE_BYTES`] for diagnostics.
pub const SCENE_GPU_PROFILE_MIB: u64 = SCENE_GPU_PROFILE_BYTES >> 20;
/// Set to `1` to log scene preparation and surface admission budgets to stderr.
pub const GPU_BUDGET_REPORT_ENV: &str = "WLR_GPU_BUDGET_REPORT";

/// Largest 2D texture side: the wgpu default `max_texture_dimension_2d` that
/// [`Gpu::new`] requests (decision `scene/texture-side-limit-8192`). Texture storage
/// is charged in bytes to [`SCENE_GPU_PROFILE_BYTES`].
pub(crate) const MAX_TEXTURE_SIDE: u32 = 8192;

/// Checks scene dimensions, layer limits and indexed animation bindings.
fn check_scene_shape(scene: &Scene) -> Result<(), RenderError> {
    if scene.width == 0
        || scene.height == 0
        || scene
            .images
            .get(MAX_SCENE_IMAGES..)
            .is_some_and(|suffix| suffix.iter().any(|image| image.initially_visible))
        || scene
            .images
            .iter()
            .any(|image| image.effects.len() > 32 * 32)
    {
        return Err(RenderError::Input(format!(
            "invalid scene dimensions or image count ({} images, limit {MAX_SCENE_IMAGES})",
            scene.images.len()
        )));
    }
    if scene
        .property_animations
        .windows(2)
        .any(|pair| pair[0].image >= pair[1].image)
        || scene
            .property_animations
            .last()
            .is_some_and(|binding| binding.image >= scene.images.len())
    {
        return Err(RenderError::Input(
            "property animations require unique, ascending image indices within the scene".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod scene_shape_tests {
    use super::{MAX_SCENE_IMAGES, RenderError, check_scene_shape};
    use wlr_content::{BlendMode, DecodedImage, ImageSource, Scene, SceneImage};

    fn scene(images: usize) -> Scene {
        let image = || SceneImage {
            pivot: [0.; 2],
            initially_visible: true,
            source: ImageSource::Texture(DecodedImage {
                width: 1,
                height: 1,
                rgba: vec![0; 4],
            }),
            origin: [0.; 3],
            size: [4.; 2],
            blend_mode: BlendMode::Translucent,
            color_blend_mode: None,
            parallax_depth: [0.; 2],
            perspective: false,
            scale: [1.; 3],
            angles: [0.; 3],
            color: [1.; 4],
            effects: vec![],
            puppet: None,
            mesh: None,
        };
        Scene {
            draw_order: None,
            width: 64,
            height: 64,
            parallax: None,
            camera_zoom: wlr_content::CameraZoom::ONE,
            shake: None,
            clear_color: [0.; 4],
            images: (0..images).map(|_| image()).collect(),
            particles: vec![],
            particle_atlases: vec![],
            sounds: vec![],
            property_animations: Vec::new(),
            property_modules: vec![],
            bloom: None,
        }
    }

    /// Decision `scene/image-layers-max-512`: a script audio bar (2 objects x 64 copies + 6 layers = 134)
    /// is admitted; the bound still refuses runaway layer counts.
    #[test]
    fn script_created_layer_counts_are_admitted_up_to_the_bound() {
        assert!(check_scene_shape(&scene(134)).is_ok());
        assert!(check_scene_shape(&scene(MAX_SCENE_IMAGES)).is_ok());
        assert!(matches!(
            check_scene_shape(&scene(MAX_SCENE_IMAGES + 1)),
            Err(RenderError::Input(reason)) if reason.contains("image count")
        ));
    }
}
mod margins;
#[cfg(test)]
mod native_crop_tests;
mod native_tint;
mod native_uniforms;
mod particles;
mod placement;
#[cfg(test)]
mod placement_gpu_tests;
mod preparation;
pub mod shared_scene;
mod timed_image;
mod visible_crop;
#[cfg(test)]
mod visible_crop_gpu_tests;
mod yuv420;
use bytemuck::{Pod, Zeroable};
pub use camera::{CameraConfig, CameraError, CameraOffset, CameraState, SceneUv, map_surface_uv};
pub use frame::FrameRenderer;
pub use gpu_timing::ENV as GPU_PASS_TIMING_ENV;
pub use placement::{Fit, Placement};
use std::{
    collections::{BTreeMap, BTreeSet},
    ops::{Index, IndexMut, Range},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    time::Duration,
};
pub use visible_crop::{ENV as VISIBLE_CROP_ENV, VisibleCrop};
use wlr_content::load_trace::{self, Phase};
use wlr_content::{
    BlendMode, DecodedImage, ImageEffect, MAX_SCENE_IMAGES, Scene, SceneImage, Vec3Slot, Vec3Target,
};

#[derive(Debug, thiserror::Error)]
pub enum RenderError {
    /// Compatible-surface adapter discovery failed; the app must still confirm
    /// pre-source ownership and successful cleanup before offering a clean retry.
    #[error("compatible surface unavailable: {0}")]
    CompatibleSurfaceUnavailable(String),
    #[error("GPU initialization failed: {0}")]
    Initialization(String),
    #[error("invalid render input: {0}")]
    Input(String),
    /// The wallpaper's source refused or failed; its own reason, as is.
    #[error("{0}")]
    Source(String),
    #[error("GPU {stage} preparation failed: {source}")]
    Preparation {
        stage: &'static str,
        #[source]
        source: wgpu::Error,
    },
    #[error("GPU readback failed: {0}")]
    Readback(String),
    /// Submitting or waiting for pending preparation uploads failed. The device
    /// cannot take further preparation work, so no shorter candidate is tried.
    #[error("GPU upload staging flush failed: {0}")]
    UploadFlush(String),
    /// A composition named a production that is no longer the renderer's current one.
    /// The caller should produce again (or skip the output); no state was changed.
    #[error("publication {requested:?} is not the current production {current:?}")]
    StalePublication {
        requested: shared_scene::Publication,
        current: Option<shared_scene::Publication>,
    },
}

/// The device, queue and adapter share one owner; no renderer has global GPU state.
#[derive(Debug)]
pub struct Gpu {
    pub instance: GpuInstance,
    pub adapter: wgpu::Adapter,
    pub device: wgpu::Device,
    pub queue: GpuQueue,
    device_lost: Arc<AtomicBool>,
    /// Staging bytes written by preparation uploads whose staging copies have
    /// not been submitted yet (see [`Gpu::bound_upload_staging`]).
    staged_upload_bytes: AtomicU64,
    /// `None`: pipelines are compiled without a store.
    pipelines: Option<PipelineCaches>,
}

/// Preparation flushes `write_texture` once this many staging bytes are pending
/// (decision `scene/gpu-profile-1536mib`). wgpu keeps every staging copy until the next queue
/// submission completes, so without a bound a scene's whole upload set existed
/// twice at the preparation peak.
const UPLOAD_STAGING_FLUSH_BYTES: u64 = 64 << 20;

#[cfg(test)]
#[derive(Clone, Copy)]
enum UploadStagingFlushFault {
    /// Every flush fails before any work.
    PollFailure,
    /// The next flush fails before any work; later flushes succeed.
    PollFailureOnce,
    /// A validation error outside the submit scope; the flush itself succeeds.
    Validation,
    /// A validation error inside the submit scope, reported as a failed submit.
    SubmitValidation,
}

#[cfg(test)]
thread_local! {
    static UPLOAD_STAGING_FLUSH_FAULT: std::cell::Cell<Option<UploadStagingFlushFault>> =
        const { std::cell::Cell::new(None) };
    static UPLOAD_STAGING_FLUSH_BYTES_OVERRIDE: std::cell::Cell<Option<u64>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(test)]
fn create_invalid_test_buffer(device: &wgpu::Device, label: &'static str) {
    // Gpu does not enable MAPPABLE_PRIMARY_BUFFERS.
    drop(device.create_buffer(&wgpu::BufferDescriptor {
        label: Some(label),
        size: 16,
        usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::VERTEX,
        mapped_at_creation: false,
    }));
}

impl Gpu {
    /// Accounts `bytes` of just-written preparation uploads; past
    /// [`UPLOAD_STAGING_FLUSH_BYTES`] submits the pending writes and waits for
    /// them so wgpu can release their staging memory before the next upload.
    ///
    /// # Errors
    /// Reports [`RenderError::UploadFlush`] when the submit or the wait fails.
    fn bound_upload_staging(&self, bytes: u64) -> Result<(), RenderError> {
        let pending = self
            .staged_upload_bytes
            .fetch_add(bytes, Ordering::Relaxed)
            .saturating_add(bytes);
        #[cfg(test)]
        let threshold = UPLOAD_STAGING_FLUSH_BYTES_OVERRIDE
            .get()
            .unwrap_or(UPLOAD_STAGING_FLUSH_BYTES);
        #[cfg(not(test))]
        let threshold = UPLOAD_STAGING_FLUSH_BYTES;
        if pending < threshold {
            return Ok(());
        }
        self.flush_upload_staging()
    }

    /// Submits pending queue writes and waits for them.
    ///
    /// # Errors
    /// Reports [`RenderError::UploadFlush`] with the submit error captured by its
    /// own scope, or with the wait failure (lost device or timeout).
    fn flush_upload_staging(&self) -> Result<(), RenderError> {
        #[cfg(test)]
        let fault = UPLOAD_STAGING_FLUSH_FAULT.get();
        #[cfg(test)]
        match fault {
            Some(UploadStagingFlushFault::PollFailure) => {
                return Err(RenderError::UploadFlush("injected poll failure".into()));
            }
            Some(UploadStagingFlushFault::PollFailureOnce) => {
                UPLOAD_STAGING_FLUSH_FAULT.set(None);
                return Err(RenderError::UploadFlush("injected poll failure".into()));
            }
            Some(UploadStagingFlushFault::Validation) => {
                create_invalid_test_buffer(&self.device, "upload staging flush validation fault");
            }
            Some(UploadStagingFlushFault::SubmitValidation) | None => {}
        }

        self.staged_upload_bytes.store(0, Ordering::Relaxed);
        // A failed submit reports to the current error scope and still returns its
        // index; waiting on that index then fails with an unrelated error. Scope the
        // submit itself so its own cause is reported. Every scope is always popped.
        let internal = self.device.push_error_scope(wgpu::ErrorFilter::Internal);
        let memory = self.device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
        let validation = self.device.push_error_scope(wgpu::ErrorFilter::Validation);
        #[cfg(test)]
        if matches!(fault, Some(UploadStagingFlushFault::SubmitValidation)) {
            create_invalid_test_buffer(&self.device, "upload staging submit validation fault");
        }
        let submission = self.queue.submit([]);
        let validation_error = pollster::block_on(validation.pop());
        let memory_error = pollster::block_on(memory.pop());
        let internal_error = pollster::block_on(internal.pop());
        if let Some(error) = memory_error.or(internal_error).or(validation_error) {
            return Err(RenderError::UploadFlush(format!("submit: {error}")));
        }
        self.device
            .poll(wgpu::PollType::Wait {
                submission_index: Some(submission),
                timeout: Some(Duration::from_secs(20)),
            })
            .map_err(|error| RenderError::UploadFlush(format!("wait: {error}")))?;
        Ok(())
    }
    /// Graphics APIs the renderer uses on this OS.
    ///
    /// - Linux and other non-Apple Unix: Vulkan only.
    /// - Windows: Vulkan first, DX12 as the fallback. With both enabled wgpu
    ///   ranks adapters by device type and keeps backend order (Vulkan before
    ///   DX12) for equal types, so a GPU with a Vulkan driver runs Vulkan and
    ///   DX12 covers machines without one (and WARP).
    /// - macOS: Metal; Vulkan would need MoltenVK.
    #[cfg(not(any(windows, target_vendor = "apple")))]
    pub const BACKENDS: wgpu::Backends = wgpu::Backends::VULKAN;
    /// Graphics APIs the renderer uses on this OS (see the Linux variant).
    #[cfg(windows)]
    pub const BACKENDS: wgpu::Backends = wgpu::Backends::VULKAN.union(wgpu::Backends::DX12);
    /// Graphics APIs the renderer uses on this OS (see the Linux variant).
    #[cfg(target_vendor = "apple")]
    pub const BACKENDS: wgpu::Backends = wgpu::Backends::METAL;

    pub fn instance() -> GpuInstance {
        load_trace::mark("instance-begin");
        let instance = GpuInstance::new(wgpu::InstanceDescriptor {
            backends: Self::BACKENDS,
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });
        load_trace::mark("instance-end");
        instance
    }
    /// The adapter the renderer chooses by default: low power first, compatible
    /// with `surface` when one is given. [`Gpu::new`] uses exactly this choice.
    ///
    /// # Errors
    /// No (compatible) adapter.
    pub fn default_adapter(
        instance: &GpuInstance,
        surface: Option<&wgpu::Surface<'_>>,
    ) -> Result<wgpu::Adapter, RenderError> {
        instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                compatible_surface: surface,
                power_preference: wgpu::PowerPreference::LowPower,
                force_fallback_adapter: false,
                ..Default::default()
            })
            .map_err(|e| {
                if surface.is_some() {
                    RenderError::CompatibleSurfaceUnavailable(e.to_string())
                } else {
                    RenderError::Initialization(e.to_string())
                }
            })
    }
    /// Opens the renderer on the default adapter (see [`Gpu::default_adapter`]).
    ///
    /// # Errors
    /// No (compatible) adapter, or device creation failed.
    pub fn new(
        instance: GpuInstance,
        surface: Option<&wgpu::Surface<'_>>,
    ) -> Result<Self, RenderError> {
        let adapter = Self::default_adapter(&instance, surface)?;
        Self::open(instance, adapter)
    }
    /// The adapter at `pci_address` (`dddd:bb:dd.f`), if this instance has one.
    pub fn adapter_at_pci(instance: &GpuInstance, pci_address: &str) -> Option<wgpu::Adapter> {
        instance
            .adapters(Self::BACKENDS)
            .into_iter()
            .find(|adapter| {
                adapter
                    .get_info()
                    .device_pci_bus_id
                    .eq_ignore_ascii_case(pci_address)
            })
    }
    /// Opens the renderer's device on an adapter already chosen on `instance`.
    ///
    /// # Errors
    /// Device creation failed.
    pub fn open(instance: GpuInstance, adapter: wgpu::Adapter) -> Result<Self, RenderError> {
        load_trace::mark("gpu-begin");
        let gpu = Self::open_on_adapter(
            instance,
            adapter,
            #[cfg(target_os = "linux")]
            dmabuf::open_with_foreign_queue,
            #[cfg(not(target_os = "linux"))]
            |_, _| Ok(None),
        )?;
        load_trace::mark("gpu-end");
        Ok(gpu)
    }

    /// Keeps compiled pipelines between processes in the store `open` gives.
    /// `open` is called only on a device that supports it (Vulkan); elsewhere
    /// pipelines are compiled every time.
    #[must_use]
    pub fn with_pipeline_store(
        mut self,
        open: impl FnOnce() -> Option<Arc<dyn PipelineStore>>,
    ) -> Self {
        self.pipelines = PipelineCaches::new(&self.adapter.get_info(), &self.device, open);
        self
    }

    /// Stores the pipelines compiled since the last call, on the store's thread.
    /// Call it after a present: the next process can then use them while this one
    /// still runs. Costs a lock when nothing was built.
    pub fn store_pipelines(&self) {
        if let Some(pipelines) = &self.pipelines {
            pipelines.store_used();
        }
    }

    fn create_shader_module(
        &self,
        label: &str,
        source: impl Into<std::borrow::Cow<'static, str>>,
    ) -> ShaderModule {
        let _trace = load_trace::span(Phase::GpuShaderModule);
        let source = source.into();
        ShaderModule {
            module: self
                .device
                .create_shader_module(wgpu::ShaderModuleDescriptor {
                    label: Some(label),
                    source: wgpu::ShaderSource::Wgsl(source.as_ref().into()),
                }),
            source,
        }
    }

    fn create_pipeline(&self, pipeline: &Pipeline<'_>) -> wgpu::RenderPipeline {
        let _trace = load_trace::span(Phase::GpuPipeline);
        match &self.pipelines {
            Some(caches) => caches.create(&self.device, pipeline),
            None => pipeline.create(&self.device, None),
        }
    }

    fn open_on_adapter(
        instance: GpuInstance,
        adapter: wgpu::Adapter,
        open_with_foreign: impl FnOnce(
            &wgpu::Adapter,
            &wgpu::DeviceDescriptor<'_>,
        ) -> Result<Option<(wgpu::Device, GpuQueue)>, RenderError>,
    ) -> Result<Self, RenderError> {
        let optional_features = wgpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF
            | wgpu::Features::TEXTURE_COMPRESSION_BC
            | wgpu::Features::TEXTURE_FORMAT_16BIT_NORM
            | wgpu::Features::PIPELINE_CACHE;
        let required_features =
            gpu_timing::requested_features(&adapter) | (adapter.features() & optional_features);
        let desc = wgpu::DeviceDescriptor {
            label: Some("wallarium"),
            // Default `Performance` allocates 128-256 MB blocks; a wallpaper
            // needs a small resident footprint more than allocation speed.
            memory_hints: wgpu::MemoryHints::MemoryUsage,
            required_features,
            ..Default::default()
        };
        let with_foreign = match open_with_foreign(&adapter, &desc) {
            Ok(device_queue) => device_queue,
            Err(error) => {
                let reason = error.to_string().replace(['\r', '\n'], " ");
                eprintln!(
                    "GPU: VK_EXT_queue_family_foreign device open failed ({reason}); retrying without the extension"
                );
                None
            }
        };
        let (device, queue) = match with_foreign {
            Some(device_queue) => device_queue,
            None => pollster::block_on(adapter.request_device(&desc))
                .map(|(device, queue)| (device, GpuQueue::new(queue)))
                .map_err(|e| RenderError::Initialization(e.to_string()))?,
        };
        let device_lost = Arc::new(AtomicBool::new(false));
        let reported_loss = Arc::clone(&device_lost);
        device.set_device_lost_callback(move |reason, message| {
            use std::io::Write as _;

            reported_loss.store(true, Ordering::Relaxed);
            let _ = writeln!(std::io::stderr(), "GPU device lost: {reason:?}: {message}");
        });
        Ok(Self {
            instance,
            adapter,
            device,
            queue,
            device_lost,
            staged_upload_bytes: AtomicU64::new(0),
            pipelines: None,
        })
    }

    /// Checks for device loss already reported by wgpu.
    ///
    /// # Errors
    /// Returns an initialization error once the device-loss callback has fired.
    pub fn ensure_device_available(&self) -> Result<(), RenderError> {
        check_device_loss(&self.device_lost)
    }

    /// Whether the device enabled Vulkan DMA-BUF texture import.
    pub fn dmabuf_import(&self) -> bool {
        self.device
            .features()
            .contains(wgpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF)
    }

    /// Whether this device enabled `VK_EXT_queue_family_foreign`.
    pub fn foreign_queue_family(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            dmabuf::has_foreign_queue(&self.device)
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }

    /// Whether the device can sample BC-compressed textures.
    pub fn bc_textures(&self) -> bool {
        self.device
            .features()
            .contains(wgpu::Features::TEXTURE_COMPRESSION_BC)
    }

    /// Whether the device can sample P010 planes (16-bit normalized textures).
    pub fn yuv420_p010(&self) -> bool {
        self.device
            .features()
            .contains(wgpu::Features::TEXTURE_FORMAT_16BIT_NORM)
    }

    /// PCI address (`dddd:bb:dd.f`) of the adapter, when the driver reports one.
    pub fn pci_address(&self) -> Option<String> {
        Some(self.adapter.get_info().device_pci_bus_id).filter(|address| !address.is_empty())
    }
}

fn check_device_loss(device_lost: &AtomicBool) -> Result<(), RenderError> {
    if device_lost.load(Ordering::Relaxed) {
        return Err(RenderError::Initialization(
            "GPU device lost: see worker log for wgpu reason".into(),
        ));
    }
    Ok(())
}

#[cfg(all(test, target_os = "linux"))]
#[allow(
    unsafe_code,
    reason = "reads the adapter's Vulkan extension list through wgpu-hal"
)]
mod gpu_open_tests {
    use super::{Gpu, RenderError, WebGpuSlots, dmabuf};

    #[test]
    fn unadvertised_foreign_extension_uses_the_ordinary_device_request() {
        let instance = Gpu::instance();
        let adapter = instance
            .adapters(wgpu::Backends::VULKAN)
            .into_iter()
            .filter(|adapter| adapter.get_info().device_type == wgpu::DeviceType::Cpu)
            .find(|adapter| {
                // SAFETY: Read only the extension list under the live adapter guard.
                unsafe { adapter.as_hal::<wgpu::hal::api::Vulkan>() }.is_some_and(|hal| {
                    !hal.physical_device_capabilities()
                        .supports_extension(ash::ext::queue_family_foreign::NAME)
                })
            });
        let Some(adapter) = adapter else {
            eprintln!(
                "skipping FOREIGN capability test: no software Vulkan adapter without FOREIGN"
            );
            return;
        };
        let gpu = Gpu::open_on_adapter(instance, adapter, |adapter, desc| {
            let opened = dmabuf::open_with_foreign_queue(adapter, desc);
            assert!(matches!(&opened, Ok(None)));
            opened
        })
        .expect("the ordinary device request must succeed on a software Vulkan adapter");
        assert!(!gpu.foreign_queue_family());
    }

    #[test]
    fn failed_foreign_open_creates_a_device_without_the_extension() {
        let instance = Gpu::instance();
        let adapter = match Gpu::default_adapter(&instance, None) {
            Ok(adapter) => adapter,
            Err(error) => {
                eprintln!("skipping FOREIGN fallback test: {error}");
                return;
            }
        };
        let mut attempted_foreign = false;
        let gpu = Gpu::open_on_adapter(instance, adapter, |_, _| {
            attempted_foreign = true;
            Err(RenderError::Initialization(
                "injected FOREIGN open failure".into(),
            ))
        })
        .expect("the ordinary device request must succeed after the injected failure");
        assert!(attempted_foreign);
        assert!(!gpu.foreign_queue_family());
        assert!(matches!(WebGpuSlots::new(&gpu), Err(RenderError::Input(_))));
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
struct Params {
    v: [[f32; 4]; 16],
}
impl Default for Params {
    fn default() -> Self {
        Self::zeroed()
    }
}
impl Params {
    /// Native composite pass selector in scene.wgsl.
    const COLOR_BLEND_COMPOSITE: f32 = 10.;
    /// Native pass that draws text over the scene behind it.
    const OVER_SCENE: f32 = 11.;

    fn set_direct_source(&mut self, info: &wlr_content::TextureInfo) {
        self.v[0][3] = 1.;
        let [width, height] = info.logical;
        let [storage_width, storage_height] = info.storage;
        self.v[13] = [
            width as f32,
            height as f32,
            storage_width as f32,
            storage_height as f32,
        ];
    }
}

/// Counts actual source-level write_texture submissions after the API returns.
/// It does not count presented frames, CPU decodes, render/copy or buffer writes.
#[derive(Debug, Default)]
struct SourceUploadCounter {
    value: AtomicU64,
    overflow: AtomicBool,
}
impl SourceUploadCounter {
    fn record(&self) {
        if self
            .value
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                value.checked_add(1)
            })
            .is_err()
        {
            self.overflow.store(true, Ordering::Relaxed);
        }
    }
    fn snapshot(&self) -> Option<u64> {
        if self.overflow.load(Ordering::Relaxed) {
            None
        } else {
            Some(self.value.load(Ordering::Relaxed))
        }
    }
}

#[derive(Debug)]
struct ImageTarget {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    source_uploads: SourceUploadCounter,
}
impl ImageTarget {
    fn new_scene(
        gpu: &Gpu,
        width: u32,
        height: u32,
        format: wgpu::TextureFormat,
    ) -> Result<Self, RenderError> {
        let _trace = load_trace::span(Phase::GpuTexture);
        Self::new(gpu, width, height, format)
    }

    fn new(
        gpu: &Gpu,
        width: u32,
        height: u32,
        format: wgpu::TextureFormat,
    ) -> Result<Self, RenderError> {
        Self::with_usage(
            gpu,
            width,
            height,
            format,
            wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::COPY_SRC
                | wgpu::TextureUsages::COPY_DST,
        )
    }

    /// A texture that is only written by uploads and sampled, for formats such
    /// as 16-bit normalized ones that need not be renderable.
    fn upload_only(
        gpu: &Gpu,
        width: u32,
        height: u32,
        format: wgpu::TextureFormat,
    ) -> Result<Self, RenderError> {
        Self::with_usage(
            gpu,
            width,
            height,
            format,
            wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        )
    }

    fn with_usage(
        gpu: &Gpu,
        width: u32,
        height: u32,
        format: wgpu::TextureFormat,
        usage: wgpu::TextureUsages,
    ) -> Result<Self, RenderError> {
        if width == 0 || height == 0 || width > MAX_TEXTURE_SIDE || height > MAX_TEXTURE_SIDE {
            return Err(RenderError::Input(format!(
                "texture extent {width}x{height} exceeds profile limits"
            )));
        }
        let texture = gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("scene-image"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage,
            view_formats: &[],
        });
        let view = texture.create_view(&Default::default());
        Ok(Self {
            texture,
            view,
            source_uploads: SourceUploadCounter::default(),
        })
    }
    fn upload(gpu: &Gpu, image: &DecodedImage) -> Result<Self, RenderError> {
        let _trace = load_trace::span(Phase::GpuTexture);
        if image.rgba.len() as u64 != u64::from(image.width) * u64::from(image.height) * 4 {
            return Err(RenderError::Input(
                "RGBA buffer length does not match extent".into(),
            ));
        }
        let target = Self::new(
            gpu,
            image.width,
            image.height,
            wgpu::TextureFormat::Rgba8Unorm,
        )?;
        target.write_source(gpu, 0, image);
        gpu.bound_upload_staging(authored::staging_bytes(
            wlr_content::TexelLayout::Rgba8,
            [image.width, image.height],
        ))?;
        Ok(target)
    }
    fn write_source(&self, gpu: &Gpu, level: u32, image: &DecodedImage) {
        self.write_source_pixels(
            gpu,
            level,
            [image.width, image.height],
            &image.rgba,
            wlr_content::TexelLayout::Rgba8,
        );
    }
    fn write_source_pixels(
        &self,
        gpu: &Gpu,
        level: u32,
        size: [u32; 2],
        pixels: &[u8],
        upload_layout: wlr_content::TexelLayout,
    ) {
        let (bytes_per_row, rows_per_image, copy_extent) =
            authored::upload_copy_layout(upload_layout, size);
        self.write_source_rows(
            gpu,
            level,
            pixels,
            bytes_per_row,
            rows_per_image,
            copy_extent,
        );
    }
    /// Writes a validated host frame of this target's extent, honoring its row
    /// stride; `Queue::write_texture` reads the borrowed rows without a copy here.
    fn write_source_frame(&self, gpu: &Gpu, frame: wlr_content::CpuFrameView<'_>) {
        let stride = u32::try_from(frame.stride).expect("a validated frame stride fits u32");
        self.write_source_rows(
            gpu,
            0,
            frame.pixels,
            stride,
            frame.height,
            authored::extent([frame.width, frame.height]),
        );
    }
    fn write_source_rows(
        &self,
        gpu: &Gpu,
        level: u32,
        pixels: &[u8],
        bytes_per_row: u32,
        rows_per_image: u32,
        copy_extent: wgpu::Extent3d,
    ) {
        gpu.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &self.texture,
                mip_level: level,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            pixels,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(bytes_per_row),
                rows_per_image: Some(rows_per_image),
            },
            copy_extent,
        );
        self.source_uploads.record();
    }
}

/// Committed target slots. Draws and cross-image bind groups keep their indices
/// when a live image returns its private slots to the pool.
#[derive(Debug)]
struct TargetPool {
    slots: Vec<Option<ImageTarget>>,
    free: Vec<usize>,
}

impl TargetPool {
    fn new(targets: Vec<ImageTarget>) -> Self {
        Self {
            slots: targets.into_iter().map(Some).collect(),
            free: Vec::new(),
        }
    }

    fn insert(&mut self, target: ImageTarget) -> usize {
        if let Some(index) = self.free.pop() {
            self.slots[index] = Some(target);
            index
        } else {
            let index = self.slots.len();
            self.slots.push(Some(target));
            index
        }
    }

    fn remove(&mut self, index: usize) -> ImageTarget {
        self.free.push(index);
        self.slots[index]
            .take()
            .expect("the retiring draw owns a live target slot")
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.slots.len() - self.free.len()
    }
}

impl Index<usize> for TargetPool {
    type Output = ImageTarget;
    fn index(&self, index: usize) -> &ImageTarget {
        self.slots[index]
            .as_ref()
            .expect("a prepared draw only references live slots")
    }
}

impl IndexMut<usize> for TargetPool {
    fn index_mut(&mut self, index: usize) -> &mut ImageTarget {
        self.slots[index]
            .as_mut()
            .expect("a prepared draw only references live slots")
    }
}

#[derive(Debug)]
struct Pass {
    bind: wgpu::BindGroup,
    uniform: wgpu::Buffer,
    params: Params,
    /// Targets bound to the image, base and noise slots.
    inputs: [usize; 3],
    output: usize,
    uploads: native_uniforms::State,
    /// Texels this production draws (`x, y, width, height`); `None` is the
    /// whole target (decision `render/visible-crop-native-chains`).
    scissor: Option<[u32; 4]>,
}
impl Pass {
    fn with_uniform_dependency(mut self, dependency: native_uniforms::Dependency) -> Self {
        self.uploads = native_uniforms::State::initialized(dependency);
        self
    }
    fn update_uniforms(&mut self, gpu: &Gpu, time: Duration, spectrum: &[[f32; 16]; 2]) {
        if !self.uploads.needs_write() {
            return;
        }
        let mut params = self.params;
        match self.uploads.dependency {
            native_uniforms::Dependency::Time => params.v[0][1] = time.as_secs_f32(),
            native_uniforms::Dependency::Audio => {
                params.v[0][1] = time.as_secs_f32();
                params.v[5][1] = pulse_response(spectrum, params.v[1], params.v[2]);
            }
            native_uniforms::Dependency::Immutable | native_uniforms::Dependency::Material => {}
        }
        gpu.queue
            .write_buffer(&self.uniform, 0, bytemuck::bytes_of(&params));
        self.uploads.written();
    }
}
#[derive(Debug)]
enum PreparedPass {
    Copy {
        source: usize,
        destination: usize,
        extent: [u32; 2],
    },
    Native(Pass),
    Authored(authored::PreparedPass),
}

const COLOR_BLEND_MULTIPLY: u32 = 2;
const HARDWARE_MULTIPLY_PIPELINE: usize = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ColorBlendPath {
    HardwareMultiply,
    PrefixCopy(u32),
}

fn color_blend_path(image: &wlr_content::SceneImage) -> Option<ColorBlendPath> {
    match image.color_blend_mode? {
        COLOR_BLEND_MULTIPLY if image.puppet.is_none() && image.mesh.is_none() => {
            Some(ColorBlendPath::HardwareMultiply)
        }
        // Indexed triangles can overlap. Each fragment must read the same prefix.
        mode => Some(ColorBlendPath::PrefixCopy(mode)),
    }
}

fn blend_prefix_reservation(
    size: [u32; 2],
    paths: &[Option<ColorBlendPath>],
) -> Result<u64, RenderError> {
    if paths
        .iter()
        .any(|path| matches!(path, Some(ColorBlendPath::PrefixCopy(_))))
    {
        authored::rgba_bytes(size)
    } else {
        Ok(0)
    }
}

#[derive(Debug)]
struct ImageDraw {
    /// Indices owned by this image, excluding scene globals and other images' reads.
    targets: Vec<usize>,
    timed_range: Range<usize>,
    has_history: bool,
    reserved_bytes: u64,
    effect_red_slots: material_storage::EffectRedSlots,
    script_constants: BTreeMap<(wlr_content::ScriptOwner, String), Vec<f32>>,
    passes: Vec<PreparedPass>,
    composite: ImageComposite,
    /// Scene prefix copy read by the composite through binding 2.
    blend_prefix: Option<usize>,
    blend: usize,
    base_origin: [f32; 2],
    base_size: [f32; 2],
    parallax: ParallaxLayer,
    /// Perspective layers and fullscreen layers reading the scene prefix stay fixed under shake.
    shake_fixed: bool,
    /// Index into `SceneRenderer::timed_images` of a native timed source.
    timed: Option<usize>,
    /// What live layer state may change on this image (SceneScript).
    live: LiveSource,
    /// Indexed geometry replacing the composite quad, with an optional puppet pose.
    puppet: Option<puppet::MeshDraw>,
    /// Placement of a lit base (its light transforms follow live moves).
    lit: Option<LitDraw>,
    /// Colour of glyphs drawn over the scene behind the layer by the first
    /// pass ([`ImageEffect::CopyBackground`]); `None` leaves it to the composite.
    over_scene: Option<OverScene>,
    /// Crop plan of an all-native chain nothing else reads (decision `render/visible-crop-native-chains`).
    crop: Option<visible_crop::ImagePlan>,
}

#[derive(Debug, Clone, Copy)]
struct OverScene {
    /// Index of the native pass in `ImageDraw::passes`.
    pass: usize,
    color: [f32; 4],
}

/// The `OVER_SCENE` pass of `scene.wgsl` for a layer drawn with these composite params: its
/// quad's UV mapped into the scene prefix, and the glyph colour.
fn over_scene_params(composite: &Params, scene_size: [u32; 2], color: [f32; 4]) -> Params {
    let [x, y, width, height] = composite.v[7];
    let (sin, cos) = composite.v[8][0].sin_cos();
    let [w, h] = scene_size.map(|side| side as f32);
    // Scene point of the quad's top-left corner, Y up.
    let corner = [
        x - cos * width * 0.5 - sin * height * 0.5,
        y - sin * width * 0.5 + cos * height * 0.5,
    ];
    let mut p = Params::default();
    p.v[0][0] = Params::OVER_SCENE;
    p.v[1] = [cos * width / w, sin * height / w, corner[0] / w, 0.];
    p.v[2] = [-sin * width / h, cos * height / h, 1. - corner[1] / h, 0.];
    p.v[5] = color;
    p
}

#[derive(Debug)]
enum ImageComposite {
    Prepared(Pass),
    Elided(Params),
}

impl ImageComposite {
    fn params(&self) -> &Params {
        match self {
            Self::Prepared(pass) => &pass.params,
            Self::Elided(params) => params,
        }
    }

    fn params_mut(&mut self) -> &mut Params {
        match self {
            Self::Prepared(pass) => &mut pass.params,
            Self::Elided(params) => params,
        }
    }

    fn prepared(&self) -> &Pass {
        let Self::Prepared(pass) = self else {
            unreachable!("only prepared images have a draw command or writable texture");
        };
        pass
    }

    fn prepared_mut(&mut self) -> &mut Pass {
        let Self::Prepared(pass) = self else {
            unreachable!("a writable texture always has a prepared composite");
        };
        pass
    }
}

fn image_composite_params(image: &wlr_content::SceneImage, scene_size: [u32; 2]) -> Params {
    let mut params = Params::default();
    let [width, height] = if image.initially_visible {
        [
            image.size[0] * image.scale[0],
            image.size[1] * image.scale[1],
        ]
    } else {
        [0.; 2]
    };
    params.v[7] = [image.origin[0], image.origin[1], width, height];
    params.v[8] = [
        image.angles[2],
        scene_size[0] as f32,
        scene_size[1] as f32,
        0.0,
    ];
    params.v[9] = match &image.source {
        wlr_content::ImageSource::AuthoredBase(_) => [1.; 4],
        _ if image.copies_background() => [1.; 4],
        _ => image.color,
    };
    params.v[10] = [1., 1., 0., 0.];
    params
}

fn image_blend_pipeline(mode: BlendMode) -> usize {
    match mode {
        BlendMode::Opaque => 0,
        BlendMode::Translucent => 1,
        BlendMode::Additive => 2,
    }
}

impl ImageDraw {
    /// Keep the original image slot and its live/hit-test geometry on the CPU.
    fn elided_group(image: &wlr_content::SceneImage, scene_size: [u32; 2]) -> Self {
        Self {
            targets: Vec::new(),
            timed_range: 0..0,
            has_history: false,
            reserved_bytes: 0,
            effect_red_slots: Default::default(),
            script_constants: BTreeMap::new(),
            passes: Vec::new(),
            composite: ImageComposite::Elided(image_composite_params(image, scene_size)),
            blend_prefix: None,
            blend: image_blend_pipeline(image.blend_mode),
            base_origin: [image.origin[0], image.origin[1]],
            base_size: image.size,
            parallax: ParallaxLayer::new(image.parallax_depth, image.pivot, scene_size),
            shake_fixed: image.perspective,
            timed: None,
            live: LiveSource::for_image(image, None, 0, false),
            puppet: None,
            lit: None,
            over_scene: None,
            crop: None,
        }
    }

    fn is_visible(&self) -> bool {
        let placement = &self.composite.params().v[7];
        placement[2] != 0.0 && placement[3] != 0.0
    }

    fn animated_passes(&self) -> impl Iterator<Item = usize> + '_ {
        self.passes.iter().enumerate().filter_map(|(index, pass)| {
            matches!(pass, PreparedPass::Authored(pass) if pass.has_animated_uniforms())
                .then_some(index)
        })
    }

    fn composite_is_identity(&self) -> bool {
        match &self.composite {
            ImageComposite::Elided(_) => true,
            ImageComposite::Prepared(pass) => {
                composite_is_identity(&pass.params, self.blend, self.blend_prefix, &self.live)
            }
        }
    }

    fn skips_composite(&self, #[cfg(test)] draw_identity_composites: bool) -> bool {
        #[cfg(test)]
        if draw_identity_composites && matches!(&self.composite, ImageComposite::Prepared(_)) {
            return false;
        }
        self.composite_is_identity()
    }

    fn write_script_constant(
        &mut self,
        gpu: &Gpu,
        owner: wlr_content::ScriptOwner,
        key: &str,
        value: &[f32],
    ) -> Result<Option<usize>, RenderError> {
        let mut found = false;
        for pass in &self.passes {
            if let PreparedPass::Authored(pass) = pass {
                found |= pass.validate_script_constant(owner, key, value.len())?;
            }
        }
        if !found {
            return Err(RenderError::Input(
                "image has no uniform driven by this script constant".into(),
            ));
        }
        let mut first_changed = None;
        for (index, pass) in self.passes.iter_mut().enumerate() {
            if let PreparedPass::Authored(pass) = pass
                && pass.set_script_constant(gpu, owner, key, value)
            {
                first_changed.get_or_insert(index);
            }
        }
        Ok(first_changed)
    }

    fn layer_placement(
        &self,
        scene_size: [u32; 2],
        camera: CameraOffset,
        state: &wlr_content::ImageLayerState,
    ) -> Result<[f32; 4], RenderError> {
        let finite = state
            .origin
            .iter()
            .chain(&state.size)
            .chain(&state.scale)
            .chain(&state.angles)
            .chain(&state.color)
            .all(|v| v.is_finite() && v.abs() <= 1.0e8);
        if !finite {
            return Err(RenderError::Input("live layer state must be finite".into()));
        }
        if state.angles[0].abs() > 0.0001 || state.angles[1].abs() > 0.0001 {
            return Err(RenderError::Input(
                "3D image rotations are not supported".into(),
            ));
        }
        let extent = [
            state.size[0] * state.scale[0],
            state.size[1] * state.scale[1],
        ];
        if let LiveSource::FixedPlacement {
            origin,
            extent: prepared_extent,
            angle,
        } = &self.live
            && (origin[..2] != state.origin[..2]
                || *prepared_extent != extent
                || *angle != state.angles[2])
        {
            return Err(RenderError::Input(
                "live placement of a scene-snapshot layer".into(),
            ));
        }
        // Hide the composite while keeping the layer's source placement.
        let [width, height] = if state.visible { extent } else { [0.; 2] };
        let [x, y] = camera_origin(
            camera,
            scene_size[0],
            [state.origin[0], state.origin[1]],
            ParallaxLayer::new(self.parallax.depth, state.pivot, scene_size),
        )?;
        Ok([x, y, width, height])
    }

    fn write_layer(
        &mut self,
        gpu: &Gpu,
        scene_size: [u32; 2],
        state: &wlr_content::ImageLayerState,
        placement: [f32; 4],
    ) -> Option<usize> {
        let model = layer_model_matrix(state.origin, state.scale, state.angles[2]);
        let reflection = self.lit.as_mut().and_then(|lit| {
            lit.frame = lit_frame(
                state.origin,
                state.size,
                state.scale,
                state.angles[2],
                lit.frame.extent,
            );
            lit.reflection
                .then(|| reflection_params(&lit.frame, scene_size, [0.; 2]))
        });
        let mut first_changed = None;
        for (index, pass) in self.passes.iter_mut().enumerate() {
            match pass {
                PreparedPass::Authored(pass) => {
                    let mut changed = pass.set_layer_model(gpu, &model);
                    if let Some(lit) = &self.lit {
                        changed |= pass.set_lit_frame(gpu, &lit.frame);
                    }
                    if changed {
                        first_changed.get_or_insert(index);
                    }
                }
                PreparedPass::Native(resample) => {
                    if let Some(params) = &reflection {
                        gpu.queue
                            .write_buffer(&resample.uniform, 0, bytemuck::bytes_of(params));
                    }
                }
                PreparedPass::Copy { .. } => {}
            }
        }
        let params = self.composite.params_mut();
        params.v[7] = placement;
        params.v[8][0] = state.angles[2];
        self.base_origin = [state.origin[0], state.origin[1]];
        self.parallax = ParallaxLayer::new(self.parallax.depth, state.pivot, scene_size);
        self.base_size = state.size;
        if !self.live.uses_composite_color() {
            // An indirect SceneScript write can reach an otherwise static alpha.
            // Revoke the proof before the new base value is visible to either compositor.
            if matches!(self.live, LiveSource::TransparentFlatBase) && state.color[3] != 0.0 {
                self.live = LiveSource::AuthoredBase;
            }
            // A lit reflection resample can precede the authored base.
            if let Some((index, base)) =
                self.passes
                    .iter_mut()
                    .enumerate()
                    .find_map(|(index, pass)| match pass {
                        PreparedPass::Authored(pass) => Some((index, pass)),
                        _ => None,
                    })
                && base.set_object_color(gpu, state.color)
            {
                let earliest = first_changed.map_or(index, |earlier| earlier.min(index));
                first_changed = Some(earliest);
            }
        } else if let Some(over_scene) = &mut self.over_scene {
            // The pass reads the scene anew in every production.
            over_scene.color = state.color;
        } else {
            params.v[9] = state.color;
        }
        first_changed
    }
}

/// A lit base: its frame and, when it reads `_rt_MipMappedFrameBuffer`,
/// the native resample pass at `passes[0]` that fills that read.
#[derive(Debug, Clone, Copy)]
struct LitDraw {
    frame: wlr_content::LayerFrame,
    reflection: bool,
}

/// Native params of the reflection resample (scene.wgsl mode 9): the output
/// texel `(u, t)` holds the prefix at local pixel `(u·w, t·h)` of the layer,
/// i.e. rows bottom-up, as the lit shader's GL screen coordinates address it.
/// `delta` is the layer's camera displacement in scene units.
fn reflection_params(frame: &wlr_content::LayerFrame, scene: [u32; 2], delta: [f32; 2]) -> Params {
    let m = frame.matrices().model;
    let [ex, ey] = frame.extent.map(|side| side as f32);
    let [w, h] = scene.map(|side| side as f32);
    let mut p = Params::default();
    p.v[0][0] = 9.;
    p.v[1] = [m[0] * ex / w, m[4] * ey / w, (m[12] + delta[0]) / w, 0.];
    p.v[2] = [
        -m[1] * ex / h,
        -m[5] * ey / h,
        1. - (m[13] + delta[1]) / h,
        0.,
    ];
    p
}

/// Frame of a lit base as content prepared it from the same image state.
fn lit_frame(
    origin: [f32; 3],
    size: [f32; 2],
    scale: [f32; 3],
    angle: f32,
    extent: [u32; 2],
) -> wlr_content::LayerFrame {
    wlr_content::LayerFrame {
        origin,
        size,
        scale,
        angle,
        extent,
    }
}

/// How an image's dynamic layer state reaches the GPU.
#[derive(Debug, Clone, PartialEq)]
enum LiveSource {
    /// Plain decoded texture drawn directly: its pixels may be replaced
    /// (rebuilt text). Colour lives in the composite params.
    Replaceable { target: usize },
    /// Decoded texture feeding an effect chain or a LayerOutput read. Its pixels
    /// may be replaced in place at the prepared extent, preserving bindings and
    /// packed resolutions (decision `scenescript/live-text-canvas-grows`).
    /// Colour lives in the composite params.
    ChainSource {
        /// The texture the chain reads first: the upload, or the
        /// normalized copy when the upload was retired at preparation.
        target: usize,
        /// Set when `target` is that normalized copy: a replacement is
        /// uploaded temporarily and normalized into it again.
        normalize: Option<Box<wlr_content::TextureInfo>>,
    },
    /// Other native sources: colour lives in the composite params.
    Composite,
    /// Authored base material: colour lives in its host builtins.
    AuthoredBase,
    /// A stock flat base with constant zero object alpha and no effects.
    TransparentFlatBase,
    /// Scene-snapshot base: placement is prepared with the prefix read.
    FixedPlacement {
        origin: [f32; 3],
        extent: [f32; 2],
        angle: f32,
    },
}

impl LiveSource {
    fn uses_composite_color(&self) -> bool {
        match self {
            Self::Replaceable { .. } | Self::ChainSource { .. } | Self::Composite => true,
            Self::AuthoredBase | Self::TransparentFlatBase | Self::FixedPlacement { .. } => false,
        }
    }

    fn for_image(
        image: &wlr_content::SceneImage,
        path: Option<authored::SourcePath<'_>>,
        target: usize,
        keep_binding: bool,
    ) -> Self {
        use wlr_content::ImageSource;

        match (&image.source, path) {
            (ImageSource::AuthoredBase(pass), _)
                if matches!(
                    pass.textures.get(&0),
                    Some(wlr_content::PassTexture::SceneSnapshot(_))
                ) =>
            {
                Self::FixedPlacement {
                    origin: image.origin,
                    extent: [
                        image.size[0] * image.scale[0],
                        image.size[1] * image.scale[1],
                    ],
                    angle: image.angles[2],
                }
            }
            (ImageSource::AuthoredBase(pass), _)
                if pass.constant_zero_alpha && image.effects.is_empty() =>
            {
                Self::TransparentFlatBase
            }
            (ImageSource::AuthoredBase(_), _) => Self::AuthoredBase,
            (ImageSource::Texture(_), _) | (_, Some(authored::SourcePath::Identity(_))) => {
                match path {
                    Some(authored::SourcePath::Normalize { copy, initialize }) => {
                        Self::ChainSource {
                            target,
                            normalize: initialize.then(|| Box::new(copy.info.clone())),
                        }
                    }
                    _ if keep_binding => Self::ChainSource {
                        target,
                        normalize: None,
                    },
                    _ => Self::Replaceable { target },
                }
            }
            _ => Self::Composite,
        }
    }
}

fn composite_is_identity(
    params: &Params,
    blend: usize,
    blend_prefix: Option<usize>,
    live: &LiveSource,
) -> bool {
    // Mode 0 multiplies the sample by v[9]. Both blend states preserve the
    // destination when source alpha is zero (decision `render/skip-identity-composite`).
    // A stock flat base with constant zero g_Alpha produces transparent texels
    // itself. With no effects after it, the same blend identity holds.
    ((params.v[9][3] == 0.0 && live.uses_composite_color())
        || matches!(live, LiveSource::TransparentFlatBase))
        && params.v[0][0] == 0.0
        && matches!(blend, 1 | 2)
        && blend_prefix.is_none()
}

/// Fix the extent of passless producers whose output or size a shader reads.
fn image_authored_passes(image: &SceneImage) -> impl Iterator<Item = &wlr_content::AuthoredPass> {
    let base = match &image.source {
        wlr_content::ImageSource::AuthoredBase(pass) => Some(pass.as_ref()),
        _ => None,
    };
    base.into_iter()
        .chain(image.effects.iter().filter_map(|effect| match effect {
            ImageEffect::AuthoredPass(pass) => Some(pass.as_ref()),
            _ => None,
        }))
}

/// Column-major `T(origin)·Rz(angle)·S(scale)` of an image layer for
/// `g_LayerModelMatrix`; the quad size is geometry, not part of the matrix.
fn layer_model_matrix(origin: [f32; 3], scale: [f32; 3], angle: f32) -> [f32; 16] {
    let (sin, cos) = angle.sin_cos();
    [
        cos * scale[0],
        sin * scale[0],
        0.,
        0.,
        -sin * scale[1],
        cos * scale[1],
        0.,
        0.,
        0.,
        0.,
        scale[2],
        0.,
        origin[0],
        origin[1],
        origin[2],
        1.,
    ]
}

fn normalized_quad_point(placement: [f32; 4], angle: f32, point: [f64; 2]) -> Option<[f64; 2]> {
    let [x, y, width, height] = placement.map(f64::from);
    if width == 0.0 || height == 0.0 {
        return None;
    }
    let [dx, dy] = [point[0] - x, point[1] - y];
    let (sin, cos) = f64::from(angle).sin_cos();
    let uv = [
        (cos * dx + sin * dy) / width + 0.5,
        (-sin * dx + cos * dy) / height + 0.5,
    ];
    uv.iter().all(|n| n.is_finite()).then_some(uv)
}

/// What camera parallax reads from a layer.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ParallaxLayer {
    depth: [f32; 2],
    /// Layer pivot relative to the scene centre, Y up.
    from_centre: [f32; 2],
}

impl ParallaxLayer {
    pub(crate) fn new(depth: [f32; 2], pivot: [f32; 2], scene_size: [u32; 2]) -> Self {
        Self {
            depth,
            from_centre: std::array::from_fn(|axis| pivot[axis] - scene_size[axis] as f32 * 0.5),
        }
    }
}

fn camera_origin(
    offset: CameraOffset,
    scene_width: u32,
    base: [f32; 2],
    layer: ParallaxLayer,
) -> Result<[f32; 2], RenderError> {
    let delta = offset
        .origin_delta(scene_width, layer.from_centre, layer.depth)
        .map_err(|error| RenderError::Input(format!("camera: {error}")))?;
    if delta
        .iter()
        .any(|value| !value.is_finite() || value.abs() > 1.0e8)
    {
        return Err(RenderError::Input(
            "camera origin delta outside finite scene range".into(),
        ));
    }
    let translated = [
        f64::from(base[0]) + f64::from(delta[0]),
        f64::from(base[1]) + f64::from(delta[1]),
    ];
    if translated
        .iter()
        .any(|value| !value.is_finite() || value.abs() > 1.0e8)
    {
        return Err(RenderError::Input(
            "camera translated origin outside finite scene range".into(),
        ));
    }
    Ok([translated[0] as f32, translated[1] as f32])
}

fn camera_candidate(
    camera: &CameraState,
    active_time: Duration,
    sample: Option<SceneUv>,
    scene_width: u32,
    layers: impl Iterator<Item = ([f32; 2], ParallaxLayer)>,
) -> Result<CameraState, RenderError> {
    let proposed = camera
        .advanced(active_time, sample)
        .map_err(|error| RenderError::Input(format!("camera: {error}")))?;
    for (base, depth) in layers {
        camera_origin(proposed.offset(), scene_width, base, depth)?;
    }
    Ok(proposed)
}

#[derive(Debug, Clone, Copy)]
struct Vec3Binding {
    target: Vec3Target,
    pass: Option<usize>,
    value: [f32; 3],
}

fn prepare_vec3_bindings(scene: &Scene) -> Result<BTreeMap<Vec3Slot, Vec3Binding>, RenderError> {
    if scene.property_modules.len() > 1 {
        return Err(RenderError::Input("more than one property module".into()));
    }
    let mut slots = BTreeMap::new();
    for module in &scene.property_modules {
        let Vec3Target::TintColor { image, effect } = module.target;
        let tint = scene
            .images
            .get(image)
            .and_then(|image| image.effects.get(effect));
        let Some(ImageEffect::Tint(tint)) = tint else {
            return Err(RenderError::Input(
                "property target is absent or not tint".into(),
            ));
        };
        if tint.slot != Some(module.slot)
            || tint.color != module.initial_vec3
            || !module.initial_vec3.iter().all(|v| v.is_finite())
            || module.identity.object_index >= 4096
            || module.identity.effect_index >= 32
            || module.identity.pass_index != 0
            || module.source.is_empty()
            || module.source.len() > 4 << 20
            || slots
                .insert(
                    module.slot,
                    Vec3Binding {
                        target: module.target,
                        pass: None,
                        value: module.initial_vec3,
                    },
                )
                .is_some()
        {
            return Err(RenderError::Input(
                "invalid/duplicate property slot, initial RGB or source".into(),
            ));
        }
    }
    for (image_index, image) in scene.images.iter().enumerate() {
        for (effect_index, effect) in image.effects.iter().enumerate() {
            if let ImageEffect::Tint(tint) = effect
                && let Some(slot) = tint.slot
                && slots.get(&slot).is_none_or(|binding| {
                    binding.target
                        != Vec3Target::TintColor {
                            image: image_index,
                            effect: effect_index,
                        }
                })
            {
                return Err(RenderError::Input(
                    "tint references an absent or differently targeted property slot".into(),
                ));
            }
        }
    }
    Ok(slots)
}

fn reserve_image(
    gpu: &Gpu,
    image: &wlr_content::SceneImage,
    plan: &authored::ImagePlan<'_>,
    material_storage: &material_storage::Plan,
) -> Result<(u64, u64), RenderError> {
    authored::local_capabilities(gpu, image)?;
    image_reservation(
        image,
        plan,
        material_storage,
        gpu.device.limits().max_buffer_size,
    )
}

fn image_reservation(
    image: &wlr_content::SceneImage,
    plan: &authored::ImagePlan<'_>,
    material_storage: &material_storage::Plan,
    max_buffer_size: u64,
) -> Result<(u64, u64), RenderError> {
    let bc = material_storage.bc_textures();
    let mut reservation = 0u64;
    let mut initialization_extra = 0u64;
    let (source_retained, mut extent) = match &image.source {
        wlr_content::ImageSource::Texture(_) | wlr_content::ImageSource::TextureWithInfo { .. } => {
            if let Some(source) = plan.source {
                let bytes = source.reservation(&image.source, bc)?;
                initialization_extra = initialization_extra.max(bytes.initialization_extra());
                (bytes.retained_bytes(), source.metadata().info.logical)
            } else {
                let extent = image.source.extent();
                (authored::rgba_bytes(extent)?, extent)
            }
        }
        wlr_content::ImageSource::Raw(source) => {
            (timed_image::reservation(source)?, source.extent())
        }
        wlr_content::ImageSource::Video(binding) => {
            (timed_image::video_reservation(binding)?, binding.extent())
        }
        wlr_content::ImageSource::AuthoredBase(pass) => {
            (material_storage.reserve(pass)?, pass.output_extent)
        }
    };
    reservation = reservation
        .checked_add(source_retained)
        .ok_or_else(|| RenderError::Input("scene reservation overflow".into()))?;
    // The final image composite owns one native uniform block too.
    reservation = reservation
        .checked_add(std::mem::size_of::<Params>() as u64)
        .ok_or_else(|| RenderError::Input("scene reservation overflow".into()))?;
    reservation = reservation
        .checked_add(puppet::reservation(image, max_buffer_size)?)
        .ok_or_else(|| RenderError::Input("scene reservation overflow".into()))?;
    for effect in &image.effects {
        let bytes = authored::rgba_bytes(extent)?;
        let additional = match effect {
            ImageEffect::CopyBackground => bytes + std::mem::size_of::<Params>() as u64,
            ImageEffect::LocalCopy(copy) => authored::rgba_bytes(copy.extent)?,
            ImageEffect::AuthoredPass(pass) => {
                extent = pass.output_extent;
                material_storage.reserve(pass)?
            }
            ImageEffect::Godrays(g) => {
                let half = [(extent[0] / 2).max(1), (extent[1] / 2).max(1)];
                bytes
                    + authored::rgba_bytes(half)? * 4
                    + std::mem::size_of::<Params>() as u64 * 5
                    + u64::from(g.noise.width) * u64::from(g.noise.height) * 4
                    + g.mask
                        .as_ref()
                        .map_or(0, |m| u64::from(m.width) * u64::from(m.height) * 4)
            }
            ImageEffect::Tint(t) => {
                let mask_bytes = native_tint::reservation(t, bc)?;
                if t.enabled {
                    bytes
                        .checked_add(std::mem::size_of::<Params>() as u64)
                        .and_then(|n| n.checked_add(mask_bytes))
                        .ok_or_else(|| RenderError::Input("Tint reservation overflow".into()))?
                } else {
                    0
                }
            }
            ImageEffect::WaterRipple(r) => {
                if ![
                    r.animation_speed,
                    r.scale,
                    r.scroll_speed,
                    r.direction,
                    r.ratio,
                    r.strength,
                ]
                .iter()
                .all(|v| v.is_finite())
                    || !(0. ..=0.5).contains(&r.animation_speed)
                    || !(0. ..=10.).contains(&r.scale)
                    || !(0. ..=0.5).contains(&r.scroll_speed)
                    || !(0. ..=10.).contains(&r.ratio)
                    || !(0. ..=1.).contains(&r.strength)
                {
                    return Err(RenderError::Input("invalid authored water ripple".into()));
                }
                bytes
                    + std::mem::size_of::<Params>() as u64
                    + u64::from(r.mask.width) * u64::from(r.mask.height) * 4
                    + u64::from(r.normal.width) * u64::from(r.normal.height) * 4
            }
            ImageEffect::AudioPulse(p) => {
                bytes
                    + std::mem::size_of::<Params>() as u64
                    + p.mask
                        .as_ref()
                        .map_or(0, |m| u64::from(m.width) * u64::from(m.height) * 4)
            }
        };
        reservation = reservation
            .checked_add(additional)
            .ok_or_else(|| RenderError::Input("scene reservation overflow".into()))?;
    }
    if let Some(scratch) = &plan.scratch {
        reservation = reservation
            .checked_sub(scratch.saved)
            .and_then(|bytes| bytes.checked_sub(scratch.native_saved))
            .ok_or_else(|| RenderError::Input("scratch reservation underflow".into()))?;
    }
    Ok((reservation, initialization_extra))
}

// One CPU admission path chooses the actual composition format and accounts
// for all bloom storage before SceneRenderer::new creates any GPU resources.
fn bloom_reservation(
    scene: &Scene,
    output_format: wgpu::TextureFormat,
    has_snapshot: bool,
) -> Result<(wgpu::TextureFormat, u64), RenderError> {
    capture_is_bgra(output_format)?;
    let Some(settings) = scene.bloom else {
        return Ok((output_format, 0));
    };
    capture_is_bgra(output_format).map_err(|_| {
        RenderError::Input("global LDR bloom requires RGBA8/BGRA8 UNORM output".into())
    })?;
    Ok((
        wgpu::TextureFormat::Rgba8Unorm,
        bloom::Bloom::reservation([scene.width, scene.height], settings, has_snapshot)?,
    ))
}

/// Equality key for scene cursor hit geometry (renderer identity, hit revision, shake bits).
pub type HitGeometryRevision = (u64, u64, [u64; 2]);

/// Prepared resources are reused every frame; frame time is an explicit input.
#[derive(Debug)]
pub struct SceneRenderer {
    layer_producer: u64,
    layer_revision: u64,
    /// Latest successful production; retired at the start of every `produce`.
    production: Option<production::Production>,
    #[cfg(test)]
    draw_identity_composites: bool,
    output_format: wgpu::TextureFormat,
    targets: TargetPool,
    images: Vec<ImageDraw>,
    original_image_count: usize,
    work: layer_work::LayerWork,
    layer_outputs: BTreeMap<usize, usize>,
    effect_cache: effect_cache::Cache,
    effect_pipeline: BuiltPipeline,
    output_pipelines: Vec<BuiltPipeline>,
    /// Fit and position of the scene on every output (cover by default).
    output_placement: Placement,
    /// Paints contain margins black after composition.
    margins: margins::Margins,
    /// Composite pipelines for skinned and static meshes.
    puppet_pipelines: Vec<BuiltPipeline>,
    clear: wgpu::Color,
    scene_size: [u32; 2],
    /// Camera zoom of the prepared scene, applied on top of `output_placement`
    /// on every output path (decision `scene/camera-zoom-scene-centre`).
    camera_zoom: wlr_content::CameraZoom,
    prepared_bytes: u64,
    /// Storage reserved by the host for outputs during live replacement.
    live_external_bytes: u64,
    retired_source_uploads: Option<u64>,
    audio_spectrum: wlr_content::AudioSpectrum,
    media_thumbnails: Option<Box<scene_thumbnails::Thumbnails>>,
    particles: particles::ParticleRenderer,
    vec3_slots: BTreeMap<Vec3Slot, Vec3Binding>,
    bloom: Option<bloom::Bloom>,
    camera: CameraState,
    shake: Option<camera_shake::Shake>,
    camera_sample: Option<SceneUv>,
    /// Last observed pointer in scene UV (Y down), shared by `g_PointerPosition`
    /// and particle control points (decision `shaders/pointer-position-raw`).
    pointer_position: Option<[f32; 2]>,
    timed_images: Vec<(usize, timed_image::TimedSource)>,
    draw_order: Vec<wlr_content::SceneDraw>,
    /// Composition membership by image index, retained across live draw replacement.
    composed_images: Vec<bool>,
    /// Group clip owner by member image index, from the admitted draw order.
    group_clip_owners: BTreeMap<usize, usize>,
    /// Only animated layers, sorted by image index for live layer updates.
    animated_layers: Vec<AnimatedLayer>,
    /// Draw indices for authored uniform timelines, visited once per frame.
    animated_passes: Vec<(usize, usize)>,
    snapshot: Option<SnapshotComposition>,
    /// Images read by another image; produced before prefix composition.
    producers: Vec<bool>,
    /// Producers whose output or packed extent an active shader reads.
    active_producers: Vec<bool>,
    /// Prefix scenes apply the production camera while composing.
    parallax: bool,
    histories: Vec<usize>,
    history_initialized: bool,
    history_last_time: Option<Duration>,
    /// Retained to rebind a replaced live texture (SceneScript text).
    pass_layout: wgpu::BindGroupLayout,
    linear_sampler: wgpu::Sampler,
    repeat_sampler: wgpu::Sampler,
    crop_mode: VisibleCrop,
    /// Output sizes whose visible union bounds the native chains.
    crop_outputs: visible_crop::Outputs,
    /// Per-pass needs of the chain being planned; kept to avoid per-frame allocation.
    crop_need: Vec<Option<visible_crop::Rect>>,
    /// Bumped by every live placement change; a production records it.
    placement_revision: u64,
    /// Tracks changes to cursor hit geometry apart from the current shake delta.
    hit_revision: u64,
    timing: Option<Box<gpu_timing::Timing>>,
}

#[derive(Debug)]
struct AnimatedLayer {
    image: usize,
    animations: wlr_content::ImagePropertyAnimations,
    base: wlr_content::ImageLayerState,
    written: wlr_content::ImageLayerState,
}
struct ImagePreparation<'a, 'scope, 'env> {
    gpu: &'a Gpu,
    builds: &'a Builds<'scope, 'env>,
    layout: &'a wgpu::BindGroupLayout,
    sampler: &'a wgpu::Sampler,
    repeat: &'a wgpu::Sampler,
    targets: &'a mut Vec<ImageTarget>,
    timed_images: &'a mut Vec<(usize, timed_image::TimedSource)>,
    histories: &'a mut Vec<usize>,
    retired_source_uploads: &'a mut Option<u64>,
    layer_outputs: &'a BTreeMap<usize, usize>,
    external_targets: Option<&'a TargetPool>,
    snapshot_target: Option<usize>,
    blend_prefix_target: Option<usize>,
    group_targets: &'a BTreeMap<usize, usize>,
    vec3_slots: &'a mut BTreeMap<Vec3Slot, Vec3Binding>,
    material_storage: &'a material_storage::Plan,
    scene_size: [u32; 2],
    parallax: bool,
    crop_scene: bool,
    fixed_source: bool,
    timing_enabled: bool,
}

impl ImagePreparation<'_, '_, '_> {
    fn prepare(
        self,
        image: &wlr_content::SceneImage,
        image_index: usize,
        blend_path: Option<ColorBlendPath>,
        plan: &authored::ImagePlan<'_>,
        consumed: bool,
        reserved_bytes: u64,
    ) -> Result<(ImageDraw, effect_cache::Layer), RenderError> {
        let Self {
            gpu,
            builds,
            layout,
            sampler,
            repeat,
            targets,
            timed_images,
            histories,
            retired_source_uploads,
            layer_outputs,
            external_targets,
            snapshot_target,
            blend_prefix_target,
            group_targets,
            vec3_slots,
            material_storage,
            scene_size,
            parallax,
            crop_scene,
            fixed_source,
            timing_enabled,
        } = self;
        let target_start = targets.len();
        let timed_start = timed_images.len();
        let history_start = histories.len();
        let scratch_plan = &plan.scratch;
        let mut scratch_storage = scratch_plan
            .as_ref()
            .map_or_else(Vec::new, authored::ScratchPlan::storage);
        if image.angles[0].abs() > 0.0001 || image.angles[1].abs() > 0.0001 {
            return Err(RenderError::Input(
                "3D image rotations are not supported".into(),
            ));
        }
        let direct_copy = match plan.source {
            Some(authored::SourcePath::Direct(copy)) => Some(copy),
            _ => None,
        };
        // Direct TEX layers use the shared linear-clamp sampler, matching how
        // the composite sampled the logical COPY target.
        let source_sampler = match &image.source {
            wlr_content::ImageSource::Raw(source) => {
                Some(authored::new_sampler(gpu, source.sampling())?)
            }
            wlr_content::ImageSource::Video(binding) => {
                Some(authored::new_sampler(gpu, binding.sampling)?)
            }
            wlr_content::ImageSource::AuthoredBase(pass) => match pass.textures.get(&0) {
                Some(wlr_content::PassTexture::Raw(source)) => {
                    Some(authored::new_sampler(gpu, source.sampling())?)
                }
                Some(wlr_content::PassTexture::Video(binding)) => {
                    Some(authored::new_sampler(gpu, binding.sampling)?)
                }
                Some(wlr_content::PassTexture::SceneSnapshot(read)) => {
                    Some(authored::new_sampler(gpu, read.sampling)?)
                }
                _ => None,
            },
            _ => None,
        };
        let legacy_source_sampler = source_sampler.as_ref().unwrap_or(sampler);
        let mut local_chain_sampler = None;
        let mut passes = Vec::new();
        let mut timed = None;
        let mut current = match &image.source {
            wlr_content::ImageSource::Texture(texture) => {
                targets.push(if let Some(source) = plan.source {
                    authored::upload_source(gpu, &image.source, source.metadata())?
                } else {
                    ImageTarget::upload(gpu, texture)?
                });
                targets.len() - 1
            }
            wlr_content::ImageSource::TextureWithInfo { copy, .. } => {
                targets.push(authored::upload_source(gpu, &image.source, copy)?);
                targets.len() - 1
            }
            wlr_content::ImageSource::Raw(source) => {
                targets.push(authored::upload_raw(gpu, source)?);
                let index = targets.len() - 1;
                timed_images.push((index, timed_image::TimedSource::new(source)));
                timed = Some(timed_images.len() - 1);
                index
            }
            wlr_content::ImageSource::Video(binding) => {
                // The host fills the canvas; the first production refuses until it has.
                targets.push(authored::new_target(gpu, binding.extent())?);
                let index = targets.len() - 1;
                timed_images.push((index, timed_image::TimedSource::video(binding)));
                timed = Some(timed_images.len() - 1);
                index
            }
            wlr_content::ImageSource::AuthoredBase(pass) => {
                // A lit reflection read: the prefix resampled under this
                // layer by a native pass ahead of the base.
                let reflection = if authored::reads_reflection(pass) {
                    let snapshot = snapshot_target
                        .ok_or_else(|| RenderError::Input("snapshot target absent".into()))?;
                    targets.push(authored::new_target(gpu, pass.output_extent)?);
                    let target = targets.len() - 1;
                    let frame = lit_frame(
                        image.origin,
                        image.size,
                        image.scale,
                        image.angles[2],
                        pass.output_extent,
                    );
                    passes.push(PreparedPass::Native(make_pass(
                        gpu,
                        layout,
                        [sampler, repeat, legacy_source_sampler],
                        targets,
                        [snapshot, snapshot, snapshot],
                        target,
                        reflection_params(&frame, scene_size, [0.; 2]),
                    )?));
                    Some(target)
                } else {
                    None
                };
                let output = if let Some(plan) = scratch_plan {
                    plan.target(
                        gpu,
                        targets,
                        &mut scratch_storage,
                        plan.base().ok_or_else(|| {
                            RenderError::Input("scratch base slot missing".into())
                        })?,
                    )?
                } else {
                    targets.push(authored::new_target(gpu, pass.output_extent)?);
                    targets.len() - 1
                };
                passes.push(PreparedPass::Authored(
                    authored::PreparedPass::new_with_storage(
                        gpu,
                        builds,
                        pass,
                        if let Some(reflection) = reflection {
                            Some(&targets[reflection])
                        } else {
                            match pass.textures.get(&0) {
                                Some(wlr_content::PassTexture::SceneSnapshot(read))
                                    if read.group =>
                                {
                                    Some(
                                        &targets[*group_targets.get(&image_index).ok_or_else(
                                            || RenderError::Input("group target absent".into()),
                                        )?],
                                    )
                                }
                                Some(wlr_content::PassTexture::SceneSnapshot(_)) => Some(
                                    &targets[snapshot_target.ok_or_else(|| {
                                        RenderError::Input("snapshot target absent".into())
                                    })?],
                                ),
                                _ => None,
                            }
                        },
                        output,
                        &BTreeMap::new(),
                        &BTreeMap::new(),
                        &layer_views(pass, layer_outputs, |index| {
                            external_targets.map_or_else(|| &targets[index], |pool| &pool[index])
                        }),
                        Some(material_storage),
                        targets,
                        timing_enabled,
                    )?,
                ));
                output
            }
        };
        // The texture a live replacement writes (decision `scenescript/live-text-canvas-grows`).
        let source_target = current;
        if let Some(authored::SourcePath::Normalize { copy, initialize }) = plan.source {
            let output = if let Some(plan) = scratch_plan {
                plan.target(
                    gpu,
                    targets,
                    &mut scratch_storage,
                    plan.copy()
                        .ok_or_else(|| RenderError::Input("scratch copy slot missing".into()))?,
                )?
            } else {
                targets.push(authored::new_target(gpu, copy.info.logical)?);
                targets.len() - 1
            };
            let mut copy_pass =
                authored::PreparedPass::copy(gpu, &targets[current], &copy.info, output)?;
            if initialize {
                // No source/copy index has escaped to any downstream binding.
                // Copy is the first allocated scratch slot for this immutable
                // source. Retire it before the next image starts allocation.
                if output != current + 1 || output + 1 != targets.len() {
                    return Err(RenderError::Input(
                        "copy initialization indices are not an isolated tail pair".into(),
                    ));
                }
                authored::checked(gpu, || {
                    let mut encoder =
                        gpu.device
                            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                                label: Some("immutable-source-normalization"),
                            });
                    copy_pass.render(
                        gpu,
                        &mut encoder,
                        &targets[output].view,
                        0.,
                        &wlr_content::AudioSpectrum::SILENT,
                        authored::PointerUniforms::CENTRE,
                        None,
                    );
                    let submission = gpu.queue.submit([encoder.finish()]);
                    gpu.device
                        .poll(wgpu::PollType::Wait {
                            submission_index: Some(submission),
                            timeout: Some(Duration::from_secs(20)),
                        })
                        .map_err(|error| {
                            RenderError::Input(format!("copy initialization completion: {error}"))
                        })?;
                    Ok(())
                })?;
                drop(copy_pass); // Release the last COPY binding to original.
                let normalized = targets.pop().expect("checked normalized tail");
                let original = targets.pop().expect("checked original tail");
                *retired_source_uploads = retired_source_uploads.and_then(|count| {
                    original
                        .source_uploads
                        .snapshot()
                        .and_then(|uploads| count.checked_add(uploads))
                });
                drop(original);
                targets.push(normalized); // Earlier indices never shift.
                let plan = scratch_plan.as_ref().expect("checked initializer plan");
                scratch_storage[plan.copy().expect("checked copy slot")] = Some(current);
            } else {
                copy_pass.cache_reads.targets.push(current);
                passes.push(PreparedPass::Authored(copy_pass));
                current = output;
            }
        }
        let mut local_targets = authored::LocalTargets::default();
        for effect in &image.effects {
            if let ImageEffect::LocalCopy(copy) = effect {
                targets.push(authored::new_target(gpu, copy.extent)?);
                let target = targets.len() - 1;
                local_targets.add_history(copy.destination, target)?;
                histories.push(target);
            }
        }
        let mut final_pulse_input = None;
        let mut over_scene = None;
        for (effect_index, effect) in image.effects.iter().enumerate() {
            let source_sampler = local_chain_sampler
                .as_ref()
                .unwrap_or(legacy_source_sampler);
            let effect_extent = [
                targets[current].texture.width(),
                targets[current].texture.height(),
            ];
            match effect {
                ImageEffect::CopyBackground => {
                    let scene_index = snapshot_target
                        .ok_or_else(|| RenderError::Input("snapshot target absent".into()))?;
                    targets.push(authored::new_target(gpu, effect_extent)?);
                    let out = targets.len() - 1;
                    let glyphs = &targets[current].view;
                    let scene_view = &external_targets
                        .map_or_else(|| &targets[scene_index], |pool| &pool[scene_index])
                        .view;
                    over_scene = Some(OverScene {
                        pass: passes.len(),
                        color: image.color,
                    });
                    // Placement and colour are written with every production.
                    let pass = make_pass_with_views(
                        gpu,
                        layout,
                        [sampler, repeat, source_sampler],
                        [glyphs, scene_view, glyphs],
                        [current; 3],
                        out,
                        over_scene_params(
                            &image_composite_params(image, scene_size),
                            scene_size,
                            image.color,
                        ),
                    )?;
                    passes.push(PreparedPass::Native(
                        pass.with_uniform_dependency(native_uniforms::Dependency::Material),
                    ));
                    current = out;
                }
                ImageEffect::LocalCopy(copy) => {
                    let (source, destination) = local_targets.copy_indices(copy)?;
                    if source == destination {
                        return Err(RenderError::Input("history copy aliases source".into()));
                    }
                    passes.push(PreparedPass::Copy {
                        source,
                        destination,
                        extent: copy.extent,
                    });
                }
                ImageEffect::AuthoredPass(pass) => {
                    local_targets.capture(pass, current)?;
                    let output = if let Some(plan) = scratch_plan {
                        plan.target(
                            gpu,
                            targets,
                            &mut scratch_storage,
                            plan.output(effect_index).ok_or_else(|| {
                                RenderError::Input("scratch effect slot missing".into())
                            })?,
                        )?
                    } else {
                        targets.push(authored::new_target(gpu, pass.output_extent)?);
                        targets.len() - 1
                    };
                    local_targets.validate_attachment(pass, current, output)?;
                    passes.push(PreparedPass::Authored(
                        authored::PreparedPass::new_with_storage(
                            gpu,
                            builds,
                            pass,
                            Some(&targets[current]),
                            output,
                            &local_targets.resources(targets)?,
                            &local_targets.history_resources(targets)?,
                            &layer_views(pass, layer_outputs, |index| {
                                external_targets
                                    .map_or_else(|| &targets[index], |pool| &pool[index])
                            }),
                            Some(material_storage),
                            targets,
                            timing_enabled,
                        )?,
                    ));
                    local_targets.written(pass, output)?;
                    if let wlr_content::PassContext::LocalEffect(local) = pass.context {
                        local_chain_sampler = Some(authored::new_local_sampler(
                            gpu,
                            local.output_sampling,
                            authored::output_anisotropy(local.output_sampling)?,
                        )?);
                    }
                    current = output;
                }
                ImageEffect::Godrays(g) => {
                    if ![7, 9].contains(&g.blend_mode)
                        || ![30, 50].contains(&g.samples)
                        || g.kernel > 2
                    {
                        return Err(RenderError::Input(
                            "unsupported godrays blend/sample/kernel".into(),
                        ));
                    }
                    targets.push(ImageTarget::upload(gpu, &g.noise)?);
                    let noise = targets.len() - 1;
                    let base = current;
                    let mask = if let Some(mask) = &g.mask {
                        targets.push(ImageTarget::upload(gpu, mask)?);
                        targets.len() - 1
                    } else {
                        current
                    };
                    let half = [(effect_extent[0] / 2).max(1), (effect_extent[1] / 2).max(1)];
                    for mode in 1..=5 {
                        let size = if mode == 5 {
                            [effect_extent[0], effect_extent[1]]
                        } else {
                            half
                        };
                        targets.push(ImageTarget::new_scene(
                            gpu,
                            size[0],
                            size[1],
                            wgpu::TextureFormat::Rgba8Unorm,
                        )?);
                        let out = targets.len() - 1;
                        let mut p = Params::default();
                        p.v[0] = [mode as f32, 0.0, 0.0, 0.0];
                        p.v[1] = [
                            g.noise_amount,
                            g.noise_scale,
                            g.noise_smoothness,
                            g.noise_speed,
                        ];
                        p.v[2] = [g.threshold, g.center[0], g.center[1], g.length];
                        p.v[11] = [
                            f32::from(g.mask.is_some()),
                            f32::from(g.direction.is_some()),
                            g.direction.map_or(0., |d| d[0]),
                            g.direction.map_or(0., |d| d[1]),
                        ];
                        p.v[12][0] = g.blend_mode as f32;
                        p.v[3] = [g.color[0], g.color[1], g.color[2], g.intensity];
                        p.v[4] = [
                            g.samples as f32,
                            g.kernel as f32,
                            g.blur_scale[0] / half[0] as f32,
                            g.blur_scale[1] / half[1] as f32,
                        ];
                        passes.push(PreparedPass::Native(
                            make_pass(
                                gpu,
                                layout,
                                [sampler, repeat, source_sampler],
                                targets,
                                [current, if mode == 1 { mask } else { base }, noise],
                                out,
                                p,
                            )?
                            .with_uniform_dependency(if mode == 1 {
                                native_uniforms::Dependency::Time
                            } else {
                                native_uniforms::Dependency::Immutable
                            }),
                        ));
                        current = out;
                    }
                }
                ImageEffect::WaterRipple(r) => {
                    targets.push(ImageTarget::upload(gpu, &r.mask)?);
                    let mask = targets.len() - 1;
                    targets.push(ImageTarget::upload(gpu, &r.normal)?);
                    let normal = targets.len() - 1;
                    targets.push(ImageTarget::new_scene(
                        gpu,
                        effect_extent[0],
                        effect_extent[1],
                        wgpu::TextureFormat::Rgba8Unorm,
                    )?);
                    let out = targets.len() - 1;
                    let mut p = Params::default();
                    p.v[0][0] = 8.;
                    p.v[1] = [r.animation_speed, r.scale, r.scroll_speed, r.direction];
                    p.v[2] = [
                        r.ratio,
                        r.strength,
                        effect_extent[0] as f32 / effect_extent[1] as f32,
                        0.,
                    ];
                    passes.push(PreparedPass::Native(make_pass(
                        gpu,
                        layout,
                        [sampler, repeat, source_sampler],
                        targets,
                        [current, mask, normal],
                        out,
                        p,
                    )?));
                    current = out;
                }
                ImageEffect::AudioPulse(pulse) => {
                    if !(1..=3).contains(&pulse.channel)
                        || pulse.frequencies[0] > pulse.frequencies[1]
                        || pulse.frequencies[1] >= 16
                        || ![0, 7, 9, 31].contains(&pulse.blend_mode)
                        || !pulse
                            .bounds
                            .iter()
                            .chain(pulse.tints.iter().flatten())
                            .chain([&pulse.exponent, &pulse.amount])
                            .all(|v| v.is_finite())
                        || pulse
                            .mask_uv_scale
                            .iter()
                            .any(|v| !v.is_finite() || *v <= 0. || *v > 1.)
                        || pulse.bounds[0] >= pulse.bounds[1]
                        || !(0. ..=4.).contains(&pulse.exponent)
                        || !(0. ..=2.).contains(&pulse.amount)
                    {
                        return Err(RenderError::Input("invalid authored audio pulse".into()));
                    }
                    let mask = if let Some(mask) = &pulse.mask {
                        targets.push(ImageTarget::upload(gpu, mask)?);
                        targets.len() - 1
                    } else {
                        current
                    };
                    let out = if let Some((plan, slot)) = scratch_plan
                        .as_ref()
                        .and_then(|plan| plan.output(effect_index).map(|slot| (plan, slot)))
                    {
                        let out = plan.target(gpu, targets, &mut scratch_storage, slot)?;
                        if out == current {
                            return Err(RenderError::Input(
                                "audio pulse output aliases input".into(),
                            ));
                        }
                        let texture = &targets[out].texture;
                        if [texture.width(), texture.height()] != effect_extent {
                            return Err(RenderError::Input(
                                "audio pulse scratch extent differs from input".into(),
                            ));
                        }
                        final_pulse_input = Some(current);
                        out
                    } else {
                        targets.push(ImageTarget::new_scene(
                            gpu,
                            effect_extent[0],
                            effect_extent[1],
                            wgpu::TextureFormat::Rgba8Unorm,
                        )?);
                        targets.len() - 1
                    };
                    let mut p = Params::default();
                    p.v[0][0] = 7.;
                    p.v[1] = [
                        pulse.channel as f32,
                        pulse.frequencies[0] as f32,
                        pulse.frequencies[1] as f32,
                        pulse.exponent,
                    ];
                    p.v[2] = [
                        pulse.bounds[0],
                        pulse.bounds[1],
                        pulse.amount,
                        pulse.blend_mode as f32,
                    ];
                    p.v[3] = [
                        pulse.tints[0][0],
                        pulse.tints[0][1],
                        pulse.tints[0][2],
                        f32::from(pulse.pulse_color),
                    ];
                    p.v[4] = [
                        pulse.tints[1][0],
                        pulse.tints[1][1],
                        pulse.tints[1][2],
                        f32::from(pulse.pulse_alpha),
                    ];
                    p.v[5][0] = f32::from(pulse.mask.is_some());
                    p.v[5][2..].copy_from_slice(&pulse.mask_uv_scale);
                    passes.push(PreparedPass::Native(
                        make_pass(
                            gpu,
                            layout,
                            [sampler, repeat, source_sampler],
                            targets,
                            [current, mask, current],
                            out,
                            p,
                        )?
                        .with_uniform_dependency(native_uniforms::Dependency::Audio),
                    ));
                    current = out;
                }
                ImageEffect::Tint(t) => {
                    if !t.enabled {
                        continue;
                    }
                    let (mask, mask_sampler, mask_params) =
                        native_tint::prepare(gpu, t, current, targets, timed_images)?;
                    targets.push(authored::new_target(gpu, effect_extent)?);
                    let out = targets.len() - 1;
                    let mut p = Params::default();
                    p.v[0] = [6., 0., t.blend_mode as f32, 0.];
                    p.v[5] = [t.color[0], t.color[1], t.color[2], t.alpha];
                    p.v[6] = mask_params;
                    if let Some(slot) = t.slot {
                        let binding = vec3_slots.get_mut(&slot).ok_or_else(|| {
                            RenderError::Input("missing prepared tint slot".into())
                        })?;
                        binding.pass = Some(passes.len());
                        p.v[5][..3].copy_from_slice(&binding.value);
                    }
                    let pass = authored::checked(gpu, || {
                        make_pass(
                            gpu,
                            layout,
                            [
                                mask_sampler.as_ref().unwrap_or(sampler),
                                repeat,
                                source_sampler,
                            ],
                            targets,
                            [current, mask, current],
                            out,
                            p,
                        )
                    })?;
                    passes.push(PreparedPass::Native(
                        pass.with_uniform_dependency(native_uniforms::Dependency::Material),
                    ));
                    current = out;
                }
            }
        }
        let source_sampler = if image.mesh.is_some() {
            // Clamp the filtering footprint at the edges of the mesh's
            // normalized target UV (decision `scene/shape-quad-directdraw`).
            sampler
        } else {
            local_chain_sampler
                .as_ref()
                .unwrap_or(legacy_source_sampler)
        };
        let mut p = image_composite_params(image, scene_size);
        let (blend_prefix, blend) = match blend_path {
            Some(ColorBlendPath::HardwareMultiply) => {
                // The composite's .y flag selects the fixed-function Multiply factor.
                p.v[0] = [Params::COLOR_BLEND_COMPOSITE, 1., 0., 0.];
                (None, HARDWARE_MULTIPLY_PIPELINE)
            }
            Some(ColorBlendPath::PrefixCopy(mode)) => {
                p.v[0][0] = Params::COLOR_BLEND_COMPOSITE;
                p.v[0][2] = mode as f32;
                let target = blend_prefix_target
                    .ok_or_else(|| RenderError::Input("color blend prefix target absent".into()))?;
                (Some(target), 0)
            }
            None => (None, image_blend_pipeline(image.blend_mode)),
        };
        if let Some(copy) = direct_copy {
            p.set_direct_source(&copy.info);
        }
        let current_view = &targets[current].view;
        let prefix_view = blend_prefix.map_or(current_view, |index| {
            &external_targets
                .map_or_else(|| &targets[index], |pool| &pool[index])
                .view
        });
        let composite = make_pass_with_views(
            gpu,
            layout,
            [sampler, repeat, source_sampler],
            [current_view, prefix_view, current_view],
            [current, blend_prefix.unwrap_or(current), current],
            0,
            p,
        )?;
        let frame_fixed = matches!(
            &image.source,
            wlr_content::ImageSource::AuthoredBase(pass)
                if pass.textures.values().any(|texture| matches!(
                    texture,
                    wlr_content::PassTexture::SceneSnapshot(read) if !read.layer_quad
                ))
        );
        let live = LiveSource::for_image(
            image,
            plan.source,
            source_target,
            !passes.is_empty() || fixed_source,
        );
        let puppet = puppet::MeshDraw::new(gpu, image)?;
        let model = layer_model_matrix(image.origin, image.scale, image.angles[2]);
        for pass in &mut passes {
            if let PreparedPass::Authored(pass) = pass {
                pass.set_layer_model(gpu, &model);
                pass.set_texel_size(gpu, scene_size);
            }
        }
        let lit = match &image.source {
            wlr_content::ImageSource::AuthoredBase(pass)
                if passes
                    .iter()
                    .any(|p| matches!(p, PreparedPass::Authored(p) if p.is_lit())) =>
            {
                Some(LitDraw {
                    frame: lit_frame(
                        image.origin,
                        image.size,
                        image.scale,
                        image.angles[2],
                        pass.output_extent,
                    ),
                    reflection: authored::reads_reflection(pass),
                })
            }
            _ => None,
        };
        // Puppet pose affects only composition. Authored bases draw their own geometry.
        // A reused Pulse follows an authored draw, so visible crop is ineligible.
        // The dynamic Pulse rewrites its entire output before composition and LayerOutput.
        // Pin its input across frames and let physical reads set the earlier cutoffs
        // (decision `render/native-final-pulse-scratch-reuse`).
        let cache_layer = effect_cache::Layer::from_passes(
            image_index,
            &mut passes,
            final_pulse_input.unwrap_or(current),
            timed.is_some_and(|index| timed_images[index].1.is_animated()),
            &timed_images[timed_start..],
        );
        let crop = (crop_scene
            && lit.is_none()
            && !consumed
            && !(parallax && image.parallax_depth != [0.; 2]))
            .then(|| {
                // Texture sources sample with linear-clamp; raw and video sources keep their own address.
                let address = match &image.source {
                    wlr_content::ImageSource::Raw(source) => Some(source.sampling().address),
                    wlr_content::ImageSource::Video(binding) => Some(binding.sampling.address),
                    _ => None,
                };
                let wraps = address
                    .is_some_and(|address| address != wlr_content::TextureAddress::ClampToEdge);
                visible_crop::ImagePlan::new(
                    image,
                    &passes,
                    current,
                    wraps,
                    cache_layer.cacheable_prefix(),
                )
            })
            .flatten();
        Ok((
            ImageDraw {
                targets: (target_start..targets.len()).collect(),
                timed_range: timed_start..timed_images.len(),
                has_history: history_start != histories.len(),
                reserved_bytes,
                effect_red_slots: material_storage.effect_red_slots(image),
                script_constants: BTreeMap::new(),
                passes,
                composite: ImageComposite::Prepared(composite),
                blend_prefix,
                blend,
                base_origin: [image.origin[0], image.origin[1]],
                base_size: image.size,
                parallax: ParallaxLayer::new(image.parallax_depth, image.pivot, scene_size),
                shake_fixed: image.perspective || frame_fixed,
                timed,
                live,
                puppet,
                lit,
                over_scene,
                crop,
            },
            cache_layer,
        ))
    }
}

#[derive(Debug)]
struct SnapshotComposition {
    target: usize,
    present: Pass,
    prefix_pipelines: Vec<BuiltPipeline>,
    puppet_prefix_pipelines: Vec<BuiltPipeline>,
    /// Composition group image -> its scene-sized transparent target.
    groups: BTreeMap<usize, usize>,
    /// Member composites over transparency: full RGBA writes (decision `text/group-buffer-blending`).
    group_pipelines: Vec<BuiltPipeline>,
    /// Indexed member composites over transparency (decision `text/group-buffer-blending`).
    puppet_group_pipelines: Vec<BuiltPipeline>,
}
impl SceneRenderer {
    /// Prepares a scene with zero bytes reserved for outputs or capture.
    ///
    /// # Errors
    /// Returns the preparation errors documented by [`Self::new_with_reserved`].
    pub fn new(
        gpu: &Gpu,
        scene: &Scene,
        output_format: wgpu::TextureFormat,
    ) -> Result<Self, RenderError> {
        Self::new_with_reserved(gpu, scene, output_format, 0)
    }

    /// Prepares the scene, leaving `reserved_bytes` for outputs or capture
    /// when admitting initially hidden images. After a GPU preparation failure,
    /// retries halve the optional tail until a prefix prepares successfully or
    /// the mandatory prefix fails.
    ///
    /// # Errors
    /// Reports invalid scene resources, unsupported formats, mandatory scene
    /// storage beyond the full GPU profile, and GPU preparation failures.
    pub fn new_with_reserved(
        gpu: &Gpu,
        scene: &Scene,
        output_format: wgpu::TextureFormat,
        reserved_bytes: u64,
    ) -> Result<Self, RenderError> {
        load_trace::mark("renderer-begin");
        capture_is_bgra(output_format)?;
        let (renderer, rejected) = Self::prepare_with_admission(
            gpu,
            scene,
            output_format,
            reserved_bytes,
            #[cfg(test)]
            false,
            #[cfg(test)]
            false,
        )?;
        for image in renderer.discarded_images().rev() {
            let reason = if image >= MAX_SCENE_IMAGES {
                "scene image count limit"
            } else {
                rejected.reason_for(image)
            };
            wlr_content::report_warning(
                "scene",
                format!("hidden image {image} was not prepared: {reason}; it cannot be shown live"),
            );
        }
        load_trace::mark("renderer-end");
        Ok(renderer)
    }

    #[cfg(test)]
    fn force_bloom_snapshot_copy(&mut self, gpu: &Gpu, settings: wlr_content::BloomSettings) {
        self.bloom = Some(
            pipeline_builds::scope(gpu, |builds| {
                bloom::Bloom::new(
                    gpu,
                    builds,
                    self.scene_size,
                    settings,
                    self.output_format,
                    None,
                )
            })
            .unwrap(),
        );
        self.prepared_bytes += authored::rgba_bytes(self.scene_size).unwrap();
    }

    #[cfg(test)]
    fn prepare(
        gpu: &Gpu,
        scene: &Scene,
        output_format: wgpu::TextureFormat,
        reserved_bytes: u64,
        force_prefix_copy: bool,
    ) -> Result<Self, RenderError> {
        Self::prepare_scene(
            gpu,
            scene,
            output_format,
            reserved_bytes,
            force_prefix_copy,
            false,
        )
    }

    #[cfg(test)]
    fn prepare_scene(
        gpu: &Gpu,
        scene: &Scene,
        output_format: wgpu::TextureFormat,
        reserved_bytes: u64,
        force_prefix_copy: bool,
        draw_empty_composition_groups: bool,
    ) -> Result<Self, RenderError> {
        Self::prepare_with_admission(
            gpu,
            scene,
            output_format,
            reserved_bytes,
            force_prefix_copy,
            draw_empty_composition_groups,
        )
        .map(|(renderer, _)| renderer)
    }

    fn prepare_with_admission(
        gpu: &Gpu,
        scene: &Scene,
        output_format: wgpu::TextureFormat,
        reserved_bytes: u64,
        #[cfg(test)] force_prefix_copy: bool,
        #[cfg(test)] draw_empty_composition_groups: bool,
    ) -> Result<(Self, gpu_budget::RejectedPrefixes), RenderError> {
        check_scene_shape(scene)?;
        let maximum = scene.images.len().min(MAX_SCENE_IMAGES);
        let color_blend_paths: Vec<_> = scene.images[..maximum]
            .iter()
            .map(|image| {
                let path = color_blend_path(image);
                #[cfg(test)]
                if force_prefix_copy && path == Some(ColorBlendPath::HardwareMultiply) {
                    return Some(ColorBlendPath::PrefixCopy(COLOR_BLEND_MULTIPLY));
                }
                path
            })
            .collect();
        let mut retrying = false;
        let mut flush_error = None;
        let admission = gpu_budget::ScenePlan::admit(
            gpu,
            scene,
            output_format,
            &color_blend_paths,
            reserved_bytes,
            #[cfg(test)]
            draw_empty_composition_groups,
            |plan| {
                if retrying && flush_error.is_none() {
                    // Drain the dropped candidate's writes before retrying. Discard
                    // scope errors from those writes and keep any flush failure.
                    drop(preparation::checked(gpu, "scene retry uploads", || {
                        flush_error = gpu.flush_upload_staging().err();
                        Ok(())
                    }));
                }
                if let Some(error) = &flush_error {
                    // Admission may call us again. Keep the original error for the caller.
                    return Err(RenderError::Input(error.to_string()));
                }
                match pipeline_builds::scope(gpu, |builds| {
                    preparation::checked_scene(gpu, || {
                        Self::build_scene(
                            gpu,
                            builds,
                            scene,
                            output_format,
                            &color_blend_paths,
                            plan,
                        )
                    })
                }) {
                    // A flush while building fails every shorter candidate as well.
                    Err(error @ RenderError::UploadFlush(_)) => {
                        let copy = RenderError::Input(error.to_string());
                        flush_error = Some(error);
                        Err(copy)
                    }
                    candidate => {
                        retrying = candidate.is_err();
                        candidate
                    }
                }
            },
        );
        if let Some(error) = flush_error {
            return Err(error);
        }
        let (renderer, rejected) = admission?;
        if let Some(timing) = &renderer.timing {
            timing.write_layout(&renderer, scene);
        }
        Ok((renderer, rejected))
    }

    fn build_scene(
        gpu: &Gpu,
        builds: &Builds<'_, '_>,
        scene: &Scene,
        output_format: wgpu::TextureFormat,
        color_blend_paths: &[Option<ColorBlendPath>],
        plan: gpu_budget::ScenePlan<'_>,
    ) -> Result<Self, RenderError> {
        let image_count = plan.image_plans.len();
        let gpu_budget::ScenePlan {
            draw_order,
            composed_images,
            composition_format,
            has_snapshot,
            blend_prefix_bytes,
            group_images,
            media_thumbnails,
            reservation,
            material_storage,
            producers,
            image_plans,
            image_bytes_by_index,
            ..
        } = plan;
        let group_clip_owners = draw_order
            .iter()
            .filter_map(|draw| match *draw {
                wlr_content::SceneDraw::GroupMember { group, image } => Some((image, group)),
                _ => None,
            })
            .collect();
        let source_images = &scene.images[..image_count];
        let color_blend_paths = &color_blend_paths[..image_count];
        let animated_layers = scene
            .property_animations
            .iter()
            .take_while(|binding| binding.image < image_count)
            .map(|binding| {
                let image = binding.image;
                let layer = &scene.images[image];
                let base = wlr_content::ImageLayerState {
                    origin: layer.origin,
                    pivot: layer.pivot,
                    size: layer.size,
                    scale: layer.scale,
                    angles: layer.angles,
                    color: layer.color,
                    visible: layer.initially_visible,
                };
                AnimatedLayer {
                    image,
                    // The renderer can drop rejected curves from its own copy.
                    animations: binding.animations.clone(),
                    written: base.clone(),
                    base,
                }
            })
            .collect();
        // Every particle system uses the final shake raster pose
        // (decision `particles/production-camera-for-all`).
        let shake = scene.shake.map(camera_shake::Shake::new).transpose()?;
        let config = scene.parallax.unwrap_or(wlr_content::CameraParallax {
            amount: 0.,
            delay: 0.,
            mouse_influence: 0.,
        });
        let camera = CameraState::new(
            CameraConfig::new(
                f64::from(config.amount),
                f64::from(config.delay),
                f64::from(config.mouse_influence),
            )
            .map_err(|error| RenderError::Input(format!("camera: {error}")))?,
        );
        for image in source_images {
            camera_origin(
                camera.offset(),
                scene.width,
                [image.origin[0], image.origin[1]],
                ParallaxLayer::new(
                    image.parallax_depth,
                    image.pivot,
                    [scene.width, scene.height],
                ),
            )?;
        }
        let mut vec3_slots = prepare_vec3_bindings(scene)?;
        let shader = gpu.create_shader_module("supported-scene-wgsl", include_str!("scene.wgsl"));
        let entries = [
            wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            },
            texture_entry(1),
            texture_entry(2),
            texture_entry(3),
            wgpu::BindGroupLayoutEntry {
                binding: 4,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 5,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 6,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                count: None,
            },
        ];
        let layout = gpu
            .device
            .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("scene-bindings"),
                entries: &entries,
            });
        let pipeline_layout = gpu
            .device
            .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("scene-layout"),
                bind_group_layouts: &[Some(&layout)],
                immediate_size: 0,
            });
        let effect_pipeline = request_scene_pipeline(
            builds,
            &shader,
            &pipeline_layout,
            wgpu::TextureFormat::Rgba8Unorm,
            None,
        );
        let output_pipelines = vec![
            request_scene_pipeline(builds, &shader, &pipeline_layout, composition_format, None),
            request_scene_pipeline(
                builds,
                &shader,
                &pipeline_layout,
                composition_format,
                Some(wgpu::BlendState::ALPHA_BLENDING),
            ),
            request_scene_pipeline(
                builds,
                &shader,
                &pipeline_layout,
                composition_format,
                Some(additive_blend()),
            ),
        ];
        let has_meshes = source_images.iter().zip(&image_plans).any(|(image, plan)| {
            plan.is_some() && (image.puppet.is_some() || image.mesh.is_some())
        });
        let puppet_pipelines = if has_meshes {
            puppet::pipelines(
                builds,
                &shader,
                &pipeline_layout,
                composition_format,
                wgpu::ColorWrites::ALL,
            )
        } else {
            Vec::new()
        };
        let sampler = gpu.device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("linear-clamp"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let repeat = gpu.device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("linear-repeat-noise"),
            address_mode_u: wgpu::AddressMode::Repeat,
            address_mode_v: wgpu::AddressMode::Repeat,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let mut targets = Vec::new();
        let mut histories = Vec::new();
        let snapshot_target = if has_snapshot {
            targets.push(ImageTarget::new_scene(
                gpu,
                scene.width,
                scene.height,
                wgpu::TextureFormat::Rgba8Unorm,
            )?);
            Some(0)
        } else {
            None
        };
        let blend_prefix_target = if blend_prefix_bytes != 0 {
            targets.push(ImageTarget::new_scene(
                gpu,
                scene.width,
                scene.height,
                wgpu::TextureFormat::Rgba8Unorm,
            )?);
            Some(targets.len() - 1)
        } else {
            None
        };
        // Content validation keeps groups inside snapshot composition.
        let mut group_targets = BTreeMap::new();
        for &image in &group_images {
            targets.push(ImageTarget::new_scene(
                gpu,
                scene.width,
                scene.height,
                wgpu::TextureFormat::Rgba8Unorm,
            )?);
            group_targets.insert(image, targets.len() - 1);
        }
        let mut images = Vec::new();
        let mut timed_images = Vec::new();
        let mut retired_source_uploads = Some(0u64);
        let mut animated_passes = Vec::new();
        let mut effect_cache = effect_cache::Cache::new(image_count);
        // Whole-scene compositions (prefix snapshot, bloom) read the layers
        // outside the output crop; their chains stay whole (decision `render/visible-crop-native-chains`).
        let crop_scene = !has_snapshot && scene.bloom.is_none();
        let work = layer_work::LayerWork::new(source_images, &draw_order);
        let active_producers = work.active_producers();
        let mut layer_outputs: BTreeMap<usize, usize> = BTreeMap::new();
        let timing_sink = gpu_timing::Timing::sink(gpu);
        for (image_index, (image, plan)) in source_images.iter().zip(&image_plans).enumerate() {
            let Some(plan) = plan else {
                images.push(ImageDraw::elided_group(image, [scene.width, scene.height]));
                effect_cache.push_image(effect_cache::Layer::from_passes(
                    image_index,
                    &mut [],
                    0,
                    false,
                    &[],
                ));
                continue;
            };
            let (draw, cache_layer) = ImagePreparation {
                gpu,
                builds,
                layout: &layout,
                sampler: &sampler,
                repeat: &repeat,
                targets: &mut targets,
                timed_images: &mut timed_images,
                histories: &mut histories,
                retired_source_uploads: &mut retired_source_uploads,
                layer_outputs: &layer_outputs,
                external_targets: None,
                snapshot_target,
                blend_prefix_target,
                group_targets: &group_targets,
                vec3_slots: &mut vec3_slots,
                material_storage: &material_storage,
                scene_size: [scene.width, scene.height],
                parallax: scene.parallax.is_some(),
                crop_scene,
                fixed_source: active_producers[image_index],
                timing_enabled: timing_sink.is_some(),
            }
            .prepare(
                image,
                image_index,
                color_blend_paths[image_index],
                plan,
                producers[image_index],
                image_bytes_by_index[image_index],
            )?;
            if producers[image_index] {
                layer_outputs.insert(image_index, draw.composite.prepared().inputs[0]);
            }
            effect_cache.push_image(cache_layer);
            animated_passes.extend(draw.animated_passes().map(|pass| (image_index, pass)));
            images.push(draw);
        }
        let snapshot = if let Some(target) = snapshot_target {
            let mut params = Params::default();
            params.v[7] = [
                scene.width as f32 * 0.5,
                scene.height as f32 * 0.5,
                scene.width as f32,
                scene.height as f32,
            ];
            params.v[8] = [0.0, scene.width as f32, scene.height as f32, 0.0];
            params.v[9] = [1.0; 4];
            params.v[10] = [1.0, 1.0, 0.0, 0.0];
            let present = make_pass(
                gpu,
                &layout,
                [&sampler, &repeat, &sampler],
                &targets,
                [target; 3],
                target,
                params,
            )?;
            let rgb = prefix_color_writes();
            let mut prefix_pipelines = vec![
                request_scene_pipeline_with_mask(
                    builds,
                    &shader,
                    &pipeline_layout,
                    wgpu::TextureFormat::Rgba8Unorm,
                    None,
                    rgb,
                ),
                request_scene_pipeline_with_mask(
                    builds,
                    &shader,
                    &pipeline_layout,
                    wgpu::TextureFormat::Rgba8Unorm,
                    Some(wgpu::BlendState::ALPHA_BLENDING),
                    rgb,
                ),
                request_scene_pipeline_with_mask(
                    builds,
                    &shader,
                    &pipeline_layout,
                    wgpu::TextureFormat::Rgba8Unorm,
                    Some(additive_blend()),
                    rgb,
                ),
            ];
            if color_blend_paths.contains(&Some(ColorBlendPath::HardwareMultiply)) {
                prefix_pipelines.push(request_scene_pipeline_with_mask(
                    builds,
                    &shader,
                    &pipeline_layout,
                    wgpu::TextureFormat::Rgba8Unorm,
                    Some(hardware_multiply_blend()),
                    rgb,
                ));
            }
            let puppet_prefix_pipelines = if has_meshes {
                puppet::pipelines(
                    builds,
                    &shader,
                    &pipeline_layout,
                    wgpu::TextureFormat::Rgba8Unorm,
                    rgb,
                )
            } else {
                Vec::new()
            };
            let puppet_group_pipelines = if has_meshes && !group_targets.is_empty() {
                puppet::pipelines(
                    builds,
                    &shader,
                    &pipeline_layout,
                    wgpu::TextureFormat::Rgba8Unorm,
                    wgpu::ColorWrites::ALL,
                )
            } else {
                Vec::new()
            };
            let group_pipelines = if group_targets.is_empty() {
                Vec::new()
            } else {
                [
                    None,
                    Some(wgpu::BlendState::ALPHA_BLENDING),
                    Some(additive_blend()),
                ]
                .into_iter()
                .map(|blend| {
                    request_scene_pipeline(
                        builds,
                        &shader,
                        &pipeline_layout,
                        wgpu::TextureFormat::Rgba8Unorm,
                        blend,
                    )
                })
                .collect()
            };
            Some(SnapshotComposition {
                target,
                present,
                prefix_pipelines,
                puppet_prefix_pipelines,
                groups: group_targets,
                puppet_group_pipelines,
                group_pipelines,
            })
        } else {
            if !group_targets.is_empty() {
                return Err(RenderError::Input(
                    "composition group outside snapshot composition".into(),
                ));
            }
            None
        };
        let particles = particles::ParticleRenderer::new(
            gpu,
            builds,
            scene,
            if has_snapshot {
                wgpu::TextureFormat::Rgba8Unorm
            } else {
                composition_format
            },
        )?;
        let bloom = scene
            .bloom
            .map(|settings| {
                // Both targets are scene-sized RGBA8 UNORM. The v[7]/v[8] quad
                // with identity placement samples texel centers in mode 0 and
                // v[9] = [1; 4] preserves RGBA. output_pipelines[0] covers the
                // clear by replacing all four channels without blending.
                // Live image rebuilds keep the renderer's snapshot slot intact.
                bloom::Bloom::new(
                    gpu,
                    builds,
                    [scene.width, scene.height],
                    settings,
                    output_format,
                    snapshot_target.map(|target| &targets[target].view),
                )
            })
            .transpose()?;
        let c = scene.clear_color;
        Ok(Self {
            layer_producer: shared_scene::producer_identity()?,
            layer_revision: 0,
            production: None,
            #[cfg(test)]
            draw_identity_composites: false,
            output_format,
            targets: TargetPool::new(targets),
            images,
            original_image_count: scene.images.len(),
            work,
            layer_outputs,
            effect_cache,
            effect_pipeline,
            output_pipelines,
            output_placement: Placement::default(),
            margins: margins::Margins::new(gpu, builds, output_format),
            puppet_pipelines,
            clear: wgpu::Color {
                r: c[0] as f64,
                g: c[1] as f64,
                b: c[2] as f64,
                a: c[3] as f64,
            },
            scene_size: [scene.width, scene.height],
            camera_zoom: scene.camera_zoom,
            prepared_bytes: reservation,
            live_external_bytes: 0,
            retired_source_uploads,
            audio_spectrum: wlr_content::AudioSpectrum::SILENT,
            media_thumbnails,
            particles,
            vec3_slots,
            bloom,
            camera,
            shake,
            camera_sample: None,
            pointer_position: None,
            timed_images,
            draw_order,
            composed_images,
            group_clip_owners,
            animated_layers,
            animated_passes,
            snapshot,
            producers,
            active_producers,
            parallax: scene.parallax.is_some(),
            histories,
            history_initialized: false,
            history_last_time: None,
            pass_layout: layout,
            linear_sampler: sampler,
            repeat_sampler: repeat,
            crop_mode: VisibleCrop::from_env(),
            crop_outputs: visible_crop::Outputs::default(),
            crop_need: Vec::new(),
            placement_revision: 0,
            hit_revision: 0,
            timing: timing_sink.map(|sink| gpu_timing::Timing::new(gpu, sink)),
        })
    }

    /// Original image indices omitted during scene admission. All
    /// admitted images retain their original indices.
    pub fn discarded_images(&self) -> Range<usize> {
        self.images.len()..self.original_image_count
    }

    /// Returns the nonzero generation identifying this renderer's source lifetime.
    /// It changes on renderer replacement, never on animation or frame production.
    pub fn source_generation(&self) -> u64 {
        self.layer_producer
    }

    /// Counts actual source-level `Queue::write_texture` calls for this renderer.
    /// Initial uploads, mip levels and changed animation frames count per GPU
    /// usage after the API returns; buffer/render/copy writes and CPU decodes do
    /// not. This is submission accounting, not GPU completion or display count.
    /// None remains sticky after a checked counter/aggregate overflow.
    pub fn source_upload_count(&self) -> Option<u64> {
        let mut count = self.retired_source_uploads?;
        if let Some(thumbnails) = &self.media_thumbnails {
            count = count.checked_add(thumbnails.uploads.snapshot()?)?;
        }
        for target in self.targets.slots.iter().flatten() {
            count = count.checked_add(target.source_uploads.snapshot()?)?;
        }
        for image in &self.images {
            for pass in &image.passes {
                if let PreparedPass::Authored(pass) = pass {
                    count = count.checked_add(pass.source_upload_count()?)?;
                }
            }
        }
        count.checked_add(self.particles.source_upload_count()?)
    }

    /// Reports whether any prepared image uses timed source frames, puppet poses,
    /// keyed layer properties or keyed constants. The host uses its active scene clock.
    pub fn has_animated_images(&self) -> bool {
        !self.animated_layers.is_empty()
            || !self.animated_passes.is_empty()
            || self
                .timed_images
                .iter()
                .any(|(_, source)| source.is_animated())
            || self
                .images
                .iter()
                .filter_map(|image| image.puppet.as_ref())
                .any(puppet::MeshDraw::is_animated)
            || self.images.iter().flat_map(|image| &image.passes).any(
                |pass| matches!(pass, PreparedPass::Authored(pass) if pass.has_animated_images()),
            )
    }

    /// Every prepared timed source: native image sources and authored pass textures.
    fn timed_sources(&self) -> impl Iterator<Item = &timed_image::TimedSource> {
        self.timed_images.iter().map(|(_, source)| source).chain(
            self.images
                .iter()
                .flat_map(|image| &image.passes)
                .filter_map(|pass| match pass {
                    PreparedPass::Authored(pass) => Some(pass),
                    PreparedPass::Copy { .. } | PreparedPass::Native(_) => None,
                })
                .flat_map(|pass| pass.timed_images()),
        )
    }

    /// The scene videos whose frames this renderer shows, in ascending id order.
    /// The host feeds each through [`Self::set_video_frame`] before the first production.
    pub fn video_textures(&self) -> Vec<wlr_content::VideoTextureId> {
        self.timed_sources()
            .filter_map(timed_image::TimedSource::video_id)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    /// Writes one host-decoded frame of scene video `id` into every target that
    /// shows it; the frame is uploaded from the borrowed rows, never retained.
    ///
    /// # Errors
    /// `RenderError::Input` for an id this renderer does not show, a malformed
    /// frame, a frame whose extent differs from the video's logical extent, or
    /// a frame that is not encoded sRGB RGBA8 with straight or opaque alpha
    /// (the layout of `VideoOutput::RgbaSrgb` decoder frames). Nothing is
    /// written then.
    pub fn set_video_frame(
        &mut self,
        gpu: &Gpu,
        id: wlr_content::VideoTextureId,
        frame: wlr_content::CpuFrameView<'_>,
    ) -> Result<(), RenderError> {
        frame
            .validate()
            .map_err(|error| RenderError::Input(error.to_string()))?;
        // Scene image targets hold straight-alpha encoded RGBA, like decoded TEX pixels.
        if frame.format != wlr_content::PixelFormat::Rgba8
            || frame.color != wlr_content::ColorSpace::Srgb
            || frame.alpha == wlr_content::AlphaMode::Premultiplied
        {
            return Err(RenderError::Input(format!(
                "video texture {id} frame is {:?} {:?} {:?}, not straight sRGB RGBA8",
                frame.format, frame.alpha, frame.color
            )));
        }
        let mut written = 0;
        for (target, source) in &mut self.timed_images {
            written +=
                usize::from(source.write_video_frame(gpu, &self.targets[*target], id, frame)?);
        }
        for pass in self.images.iter_mut().flat_map(|image| &mut image.passes) {
            if let PreparedPass::Authored(pass) = pass {
                written += pass.write_video_frame(gpu, id, frame)?;
            }
        }
        if written == 0 {
            return Err(RenderError::Input(format!(
                "video texture {id} is not shown by this renderer"
            )));
        }
        Ok(())
    }

    /// Refuses a production while a shown video has not received its first
    /// frame: an empty canvas is never presented.
    fn check_video_frames(&self) -> Result<(), RenderError> {
        match self
            .timed_sources()
            .find_map(timed_image::TimedSource::missing_frame)
        {
            Some(id) => Err(RenderError::Input(format!(
                "video texture {id} has no frame"
            ))),
            None => Ok(()),
        }
    }

    /// Reports whether an image's prepared source and full pass chain are static.
    ///
    /// Includes earlier layers read through LayerOutput. Setters can still change
    /// the pixels and invalidate cached passes. Callers check composition, camera
    /// motion, puppet poses and particles separately. An unknown index returns false.
    pub fn static_image_chain(&self, image: usize) -> bool {
        self.effect_cache.image_static(image)
    }

    /// Replaces the held top-left logical surface sample, normalized to `[0, 1]`,
    /// mapped onto the scene through the placement. None returns toward
    /// neutral; a point in a contain margin changes nothing. The host owns
    /// input generation/geometry fencing.
    ///
    /// # Errors
    /// Rejects invalid dimensions/coordinates before replacing the held sample.
    pub fn set_camera_sample(
        &mut self,
        surface_uv: Option<[f64; 2]>,
        output_size: [u32; 2],
    ) -> Result<(), RenderError> {
        if output_size.contains(&0) {
            return Err(RenderError::Input(
                "camera output dimensions must be nonzero".into(),
            ));
        }
        let sample = match surface_uv {
            None => None,
            Some(uv) => {
                let surface = SceneUv::new(uv)
                    .map_err(|error| RenderError::Input(format!("camera: {error}")))?;
                // A point in a contain margin is not on the scene: no event,
                // the held sample and the pointer stay as they were.
                let Some(scene) = self
                    .on_output(output_size)
                    .surface_to_content(surface.components())
                else {
                    return Ok(());
                };
                Some(
                    SceneUv::new(scene)
                        .map_err(|error| RenderError::Input(format!("camera: {error}")))?,
                )
            }
        };
        if let Some(sample) = sample {
            self.pointer_position = Some(sample.components().map(|component| component as f32));
        }
        self.camera_sample = sample;
        Ok(())
    }

    /// Places the scene on every later composition, capture and pointer
    /// mapping: fit and position of the crop window. Output sizes already
    /// known keep bounding the visible crop under the new placement.
    pub fn set_placement(&mut self, placement: Placement) {
        if self.output_placement != placement {
            self.hit_revision = self.hit_revision.wrapping_add(1);
        }
        self.output_placement = placement;
    }

    pub fn placement(&self) -> Placement {
        self.output_placement
    }

    /// Camera zoom of the prepared scene; pointer mapping outside the renderer
    /// passes it to [`Placement::surface_to_content_uv`].
    pub fn camera_zoom(&self) -> wlr_content::CameraZoom {
        self.camera_zoom
    }

    /// The scene on an output of `output` pixels: the user's placement of the
    /// camera window, the scene zoomed inside it. Every output path of the
    /// scene takes its transform, margins and pointer mapping from here.
    fn on_output(&self, output: [u32; 2]) -> placement::ScenePlacement {
        self.output_placement
            .scene(self.scene_size, output, self.camera_zoom)
    }

    /// Supplies the target production interval for adaptive particle solving.
    /// With `None`, eligible particle batches may always use the shared pool.
    pub fn set_frame_interval(&mut self, interval: Option<Duration>) {
        self.particles.set_frame_interval(interval);
    }

    /// Equality key for caching image quad coordinates and group clip tests.
    /// The renderer identity covers composition and group membership fixed at
    /// preparation. The hit revision covers live and animated layer placement
    /// (including visibility and unscaled size), image replacement (including
    /// whether it is fixed under shake), retained camera centres and output
    /// placement. The current production's shake delta is compared by value.
    /// Puppet poses leave the hit quad unchanged.
    #[must_use]
    pub fn hit_geometry_revision(&self) -> HitGeometryRevision {
        (
            self.layer_producer,
            self.hit_revision,
            self.hit_shake_delta().map(f64::to_bits),
        )
    }

    fn hit_shake_delta(&self) -> [f64; 2] {
        self.production
            .as_ref()
            .map_or([0.0; 2], |production| production.shake_delta)
    }

    /// Scene point in the image quad's normalized frame, with U right and V up.
    /// Applies the current production's shake to the retained camera/parallax
    /// centre for layers affected by shake. Points outside the quad are
    /// returned unclamped. Only images in the scene composition (including
    /// group members) have a frame, regardless of opacity. Missing, degenerate
    /// or invalid quads return `None`. For hover, also check
    /// [`Self::image_group_clip_contains`].
    #[must_use]
    pub fn image_quad_point(&self, image: usize, point: [f64; 2]) -> Option<[f64; 2]> {
        if !*self.composed_images.get(image)? {
            return None;
        }
        self.drawn_quad_point(image, point)
    }

    /// Whether the scene point is within the image's composition group clip.
    /// Images without a group are unrestricted.
    #[must_use]
    pub fn image_group_clip_contains(&self, image: usize, point: [f64; 2]) -> bool {
        self.group_clip_owners.get(&image).is_none_or(|&group| {
            self.drawn_quad_point(group, point)
                .is_some_and(|uv| uv.into_iter().all(|v| (0.0..=1.0).contains(&v)))
        })
    }

    fn drawn_quad_point(&self, image: usize, point: [f64; 2]) -> Option<[f64; 2]> {
        let image = &self.images[image];
        let params = image.composite.params();
        let [x, y, width, height] = params.v[7];
        let [x, y] =
            camera_shake::translated([x, y], self.hit_shake_delta(), image.shake_fixed).ok()?;
        normalized_quad_point([x, y, width, height], params.v[8][0], point)
    }

    /// Advances once on the host's active clock, independently of render/capture.
    /// All layer origins are checked before committing either state or CPU Params.
    ///
    /// # Errors
    /// Rejects invalid translated origins without a partial commit. A backward
    /// active timestamp proposes a neutral reset, matching the CPU camera policy.
    pub fn advance_camera(&mut self, active_time: Duration) -> Result<(), RenderError> {
        let proposed = camera_candidate(
            &self.camera,
            active_time,
            self.camera_sample,
            self.scene_size[0],
            self.images
                .iter()
                .map(|image| (image.base_origin, image.parallax)),
        )?;
        let offset = proposed.offset();
        self.particles.validate_camera(offset)?;
        let mut moved = false;
        for image in &mut self.images {
            let origin = camera_origin(
                offset,
                self.scene_size[0],
                image.base_origin,
                image.parallax,
            )
            .expect("same owned origins and candidate were checked before mutation");
            let centre = &mut image.composite.params_mut().v[7][..2];
            moved |= *centre != origin[..];
            centre.copy_from_slice(&origin);
        }
        if moved {
            self.hit_revision = self.hit_revision.wrapping_add(1);
        }
        self.camera = proposed;
        Ok(())
    }

    /// Retains displacement and replaces its active-time anchor after a pause or long gap.
    pub fn reanchor_camera(&mut self, active_time: Duration) {
        self.camera.reanchor(active_time);
    }

    /// Resets displacement after backward seek/new scene generation, preserving base origins.
    ///
    /// # Errors
    /// A layer whose resting displacement leaves the camera's range; nothing is
    /// reset then.
    pub fn reset_camera(&mut self, active_time: Duration) -> Result<(), RenderError> {
        let mut camera = CameraState::new(self.camera.config());
        camera.reset(active_time);
        let origins = self
            .images
            .iter()
            .map(|image| {
                camera_origin(
                    camera.offset(),
                    self.scene_size[0],
                    image.base_origin,
                    image.parallax,
                )
            })
            .collect::<Result<Vec<_>, _>>()?;
        self.camera = camera;
        self.camera_sample = None;
        let mut moved = false;
        for (image, origin) in self.images.iter_mut().zip(origins) {
            let centre = &mut image.composite.params_mut().v[7][..2];
            moved |= *centre != origin[..];
            centre.copy_from_slice(&origin);
        }
        if moved {
            self.hit_revision = self.hit_revision.wrapping_add(1);
        }
        Ok(())
    }
    /// Writes a SceneScript constant value (`constant_script`) into every
    /// uniform of `image` driven by `(owner, key)`. Takes effect on the next
    /// production; the value persists until written again.
    ///
    /// # Errors
    /// Unknown image, no such scripted uniform, non-finite value or a value
    /// length that differs from the uniform type; nothing is written then.
    pub fn set_script_constant(
        &mut self,
        gpu: &Gpu,
        image: usize,
        owner: wlr_content::ScriptOwner,
        key: &str,
        value: &[f32],
    ) -> Result<(), RenderError> {
        if value.is_empty()
            || value.len() > 4
            || !value.iter().all(|v| v.is_finite() && v.abs() <= 1.0e8)
        {
            return Err(RenderError::Input(
                "script constant value must be 1..4 finite scalars".into(),
            ));
        }
        let draw = self
            .images
            .get_mut(image)
            .ok_or_else(|| RenderError::Input("unknown script constant image".into()))?;
        if let Some(pass) = draw.write_script_constant(gpu, owner, key, value)? {
            self.effect_cache.invalidate(image, pass);
        }
        draw.script_constants
            .insert((owner, key.to_owned()), value.to_vec());
        Ok(())
    }

    /// Applies a live (SceneScript) layer state to one prepared image without
    /// rebuilding pipelines: placement, size, Z rotation and visibility go to
    /// the composite params, colour to the composite or to the base material's
    /// host builtins. Takes effect on the next production.
    ///
    /// # Errors
    /// Unknown image, non-finite values, 3D rotation, or a placement change on
    /// a scene-snapshot base; nothing is changed then.
    pub fn set_image_layer(
        &mut self,
        gpu: &Gpu,
        image: usize,
        state: &wlr_content::ImageLayerState,
    ) -> Result<(), RenderError> {
        let draw = self
            .images
            .get(image)
            .ok_or_else(|| RenderError::Input("unknown live layer image".into()))?;
        let placement = draw.layer_placement(self.scene_size, self.camera.offset(), state)?;
        self.update_layer_base(gpu, image, state, placement);
        Ok(())
    }

    fn animated_layer_mut(&mut self, image: usize) -> Option<&mut AnimatedLayer> {
        let index = self
            .animated_layers
            .binary_search_by_key(&image, |layer| layer.image)
            .ok()?;
        Some(&mut self.animated_layers[index])
    }

    fn update_layer_base(
        &mut self,
        gpu: &Gpu,
        image: usize,
        state: &wlr_content::ImageLayerState,
        placement: [f32; 4],
    ) {
        if let Some(layer) = self.animated_layer_mut(image) {
            let size_changed = layer.base.size != state.size;
            layer.base = state.clone();
            // A live size is acknowledged before the animated quad is sampled.
            if size_changed {
                self.hit_revision = self.hit_revision.wrapping_add(1);
            }
        } else {
            self.write_image_layer(gpu, image, state, placement);
        }
    }

    fn write_image_layer(
        &mut self,
        gpu: &Gpu,
        image: usize,
        state: &wlr_content::ImageLayerState,
        placement: [f32; 4],
    ) {
        let draw = &mut self.images[image];
        let was_visible = draw.is_visible();
        let was_identity = draw.composite_is_identity();
        let params = draw.composite.params();
        let placement_changed = params.v[7] != placement
            || params.v[8][0] != state.angles[2]
            || draw.base_origin[..] != state.origin[..2]
            || draw.base_size != state.size;
        if let Some(pass) = draw.write_layer(gpu, self.scene_size, state, placement) {
            self.effect_cache.invalidate(image, pass);
        }
        if was_visible != draw.is_visible() || was_identity != draw.composite_is_identity() {
            self.work.visibility_changed();
        }
        self.placement_revision = self.placement_revision.wrapping_add(1);
        if placement_changed {
            self.hit_revision = self.hit_revision.wrapping_add(1);
        }
    }

    fn sample_layer_animations(&mut self, gpu: &Gpu, time: Duration) {
        if self.animated_layers.is_empty() {
            return;
        }
        let seconds = time.as_secs_f64();
        let camera = self.camera.offset();
        for index in 0..self.animated_layers.len() {
            let layer = &mut self.animated_layers[index];
            let animations = &mut layer.animations;
            let image = layer.image;
            let place = |state: &wlr_content::ImageLayerState| {
                self.images[image].layer_placement(self.scene_size, camera, state)
            };
            let mut state = layer.base.clone();
            for binding in &animations.properties {
                binding.apply(seconds, animations.anchor, &mut state);
            }
            if state == layer.written {
                continue;
            }
            let placement = match place(&state) {
                Ok(placement) => placement,
                Err(_) => {
                    // A failed combined update falls back property by property.
                    // Each rejected curve is removed before the next production.
                    state = layer.base.clone();
                    let anchor = animations.anchor;
                    let asset = &animations.asset;
                    animations.properties.retain(|binding| {
                        let mut candidate = state.clone();
                        binding.apply(seconds, anchor, &mut candidate);
                        match place(&candidate) {
                            Ok(_) => {
                                state = candidate;
                                true
                            }
                            Err(error) => {
                                eprintln!(
                                    "keyframe animation for {:?}.{} disabled: {error}",
                                    asset,
                                    binding.property().name(),
                                );
                                false
                            }
                        }
                    });
                    let Ok(placement) = place(&state) else {
                        continue;
                    };
                    placement
                }
            };
            if state != layer.written {
                layer.written = state.clone();
                self.write_image_layer(gpu, image, &state, placement);
            }
        }
    }

    /// Writes new scene light state (live SceneScript light values) into
    /// every lit base; takes effect on the next production. The light set and
    /// combo slots are fixed at preparation.
    pub fn set_lighting(&mut self, gpu: &Gpu, lighting: &wlr_content::SceneLighting) {
        for (image, draw) in self.images.iter_mut().enumerate() {
            for (index, pass) in draw.passes.iter_mut().enumerate() {
                if let PreparedPass::Authored(pass) = pass
                    && pass.set_lighting(gpu, lighting)
                {
                    self.effect_cache.invalidate(image, index);
                }
            }
        }
    }

    /// Pins the albedo animation of one image to a script-owned position
    /// (SceneScript `ITextureAnimation` detached from the shared clock,
    /// decision `scene/get-texture-animation`), or returns it to the scene clock with `None`. Takes
    /// effect on the next production.
    ///
    /// # Errors
    /// An image index out of range, an image without a timed albedo
    /// (sprite sheet or GIF) source, or a video albedo, whose playback the
    /// host owns. Nothing is changed then.
    pub fn set_texture_animation(
        &mut self,
        image: usize,
        clock: Option<Duration>,
    ) -> Result<(), RenderError> {
        let draw = self
            .images
            .get_mut(image)
            .ok_or_else(|| RenderError::Input("texture animation image out of range".into()))?;
        if let Some(index) = draw.timed {
            return self.timed_images[index].1.set_clock(clock);
        }
        if let Some(PreparedPass::Authored(base)) = draw.passes.first_mut()
            && base.set_albedo_clock(clock)?
        {
            return Ok(());
        }
        Err(RenderError::Input(
            "image has no animated albedo texture".into(),
        ))
    }

    /// Includes separately owned output storage in live GPU admission. The
    /// host updates this reservation before committing live image changes.
    pub fn set_live_external_gpu_bytes(&mut self, bytes: u64) {
        self.live_external_bytes = bytes;
    }

    /// Current writable extent of a decoded live image source.
    pub fn image_texture_extent(&self, image: usize) -> Option<[u32; 2]> {
        let target = match self.images.get(image)?.live {
            LiveSource::Replaceable { target } | LiveSource::ChainSource { target, .. } => target,
            _ => return None,
        };
        let texture = &self.targets[target].texture;
        Some([texture.width(), texture.height()])
    }

    /// Uploads a grown text canvas and prepares its single image draw before
    /// publishing either. `input` carries the same text layer's effect graph,
    /// packed for the new extent by content. Other draws keep their resources.
    ///
    /// # Errors
    /// Returns a budget, input or GPU preparation error without replacing the draw.
    pub fn grow_text_canvas(
        &mut self,
        gpu: &Gpu,
        image: usize,
        input: &wlr_content::SceneImage,
        state: &wlr_content::ImageLayerState,
    ) -> Result<(), RenderError> {
        let before = self
            .image_texture_extent(image)
            .ok_or_else(|| RenderError::Input("unknown live text canvas source".into()))?;
        let extent = input.source.extent();
        if self.producers[image]
            || !matches!(input.source, wlr_content::ImageSource::Texture(_))
            || input.puppet.is_some()
            || input.mesh.is_some()
            || state.size != extent.map(|side| side as f32)
            || extent == before
            || (0..2).any(|axis| {
                extent[axis] < before[axis]
                    || extent[axis] > 4096
                    || !(extent[axis] - before[axis]).is_multiple_of(2)
            })
        {
            return Err(RenderError::Input("invalid live text canvas growth".into()));
        }

        let old = &self.images[image];
        // Canvas growth can only use the prepared draw's prefix or Multiply pipeline.
        let blend_path = match color_blend_path(input) {
            Some(ColorBlendPath::HardwareMultiply) if old.blend != HARDWARE_MULTIPLY_PIPELINE => {
                Some(ColorBlendPath::PrefixCopy(COLOR_BLEND_MULTIPLY))
            }
            path => path,
        };
        let bc = gpu.bc_textures();
        let plan = authored::ImagePlan::new(input, false, bc)?;
        let material_storage =
            material_storage::Plan::for_canvas(input, bc, &old.effect_red_slots)?;
        let (bytes, extra) = reserve_image(gpu, input, &plan, &material_storage)?;
        // The old draw remains usable through all candidate allocations,
        // including any one-shot source normalization.
        if self
            .prepared_bytes
            .saturating_add(self.live_external_bytes)
            .saturating_add(bytes)
            .saturating_add(extra)
            > SCENE_GPU_PROFILE_BYTES
        {
            return Err(RenderError::Input(format!(
                "live text canvas growth exceeds {SCENE_GPU_PROFILE_MIB} MiB GPU profile during replacement"
            )));
        }
        let prepared_bytes = self.prepared_bytes - old.reserved_bytes + bytes;
        let mut targets = Vec::new();
        let mut timed_images = Vec::new();
        let mut histories = Vec::new();
        let mut retired = self.retired_source_uploads;
        let mut vec3_slots = self.vec3_slots.clone();
        let (mut candidate, cache_layer) = pipeline_builds::scope(gpu, |builds| {
            preparation::checked(gpu, "live text canvas", || {
                let (mut draw, cache_layer) = ImagePreparation {
                    gpu,
                    builds,
                    layout: &self.pass_layout,
                    sampler: &self.linear_sampler,
                    repeat: &self.repeat_sampler,
                    targets: &mut targets,
                    timed_images: &mut timed_images,
                    histories: &mut histories,
                    retired_source_uploads: &mut retired,
                    layer_outputs: &self.layer_outputs,
                    external_targets: Some(&self.targets),
                    snapshot_target: self.snapshot.as_ref().map(|snapshot| snapshot.target),
                    blend_prefix_target: old.blend_prefix,
                    group_targets: &BTreeMap::new(),
                    vec3_slots: &mut vec3_slots,
                    material_storage: &material_storage,
                    scene_size: self.scene_size,
                    parallax: self.parallax,
                    crop_scene: self.snapshot.is_none() && self.bloom.is_none(),
                    fixed_source: self.active_producers[image],
                    timing_enabled: self.timing.is_some(),
                }
                .prepare(input, image, blend_path, &plan, false, bytes)?;
                if timed_images.len() != old.timed_range.len() {
                    return Err(RenderError::Input(
                        "live text changed its timed bindings".into(),
                    ));
                }
                let placement =
                    draw.layer_placement(self.scene_size, self.camera.offset(), state)?;
                let _ = draw.write_layer(gpu, self.scene_size, state, placement);
                for ((owner, key), value) in &old.script_constants {
                    let _ = draw.write_script_constant(gpu, *owner, key, value)?;
                }
                if let Some(thumbnails) = &self.media_thumbnails {
                    for pass in &mut draw.passes {
                        if let PreparedPass::Authored(pass) = pass {
                            pass.bind_media_thumbnails(thumbnails);
                        }
                    }
                }
                if !histories.is_empty() {
                    let mut encoder =
                        gpu.device
                            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                                label: Some("clear-grown-text-history"),
                            });
                    for &index in &histories {
                        drop(begin_pass(
                            &mut encoder,
                            &targets[index].view,
                            wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        ));
                    }
                    gpu.queue.submit([encoder.finish()]);
                }
                Ok((draw, cache_layer))
            })
        })?;

        // From here the transaction is infallible. Only the candidate's target
        // references need translating from temporary indices.
        let old = &mut self.images[image];
        for index in &old.targets {
            let target = self.targets.remove(*index);
            retired =
                retired.and_then(|count| count.checked_add(target.source_uploads.snapshot()?));
        }
        for pass in &old.passes {
            if let PreparedPass::Authored(pass) = pass {
                retired = retired.and_then(|count| count.checked_add(pass.source_upload_count()?));
            }
        }
        let slots: Vec<_> = targets
            .into_iter()
            .map(|target| self.targets.insert(target))
            .collect();
        let remap = |index: usize| slots[index];
        for pass in &mut candidate.passes {
            match pass {
                PreparedPass::Copy {
                    source,
                    destination,
                    ..
                } => {
                    *source = remap(*source);
                    *destination = remap(*destination);
                }
                PreparedPass::Native(pass) => {
                    pass.inputs = pass.inputs.map(remap);
                    pass.output = remap(pass.output);
                }
                PreparedPass::Authored(pass) => pass.output = remap(pass.output),
            }
        }
        let composite = candidate.composite.prepared_mut();
        let [source, _, auxiliary] = composite.inputs;
        let source = remap(source);
        composite.inputs = [
            source,
            candidate.blend_prefix.unwrap_or(source),
            remap(auxiliary),
        ];
        match &mut candidate.live {
            LiveSource::Replaceable { target } | LiveSource::ChainSource { target, .. } => {
                *target = remap(*target);
            }
            _ => unreachable!("a grown canvas was prepared from a decoded texture"),
        }
        for (index, (target, source)) in old.timed_range.clone().zip(timed_images) {
            self.timed_images[index] = (remap(target), source);
        }
        self.histories.retain(|index| !old.targets.contains(index));
        self.histories.extend(histories.into_iter().map(remap));
        candidate.targets = slots;
        candidate.timed_range = old.timed_range.clone();
        candidate.script_constants = std::mem::take(&mut old.script_constants);
        self.animated_passes.retain(|&(index, _)| index != image);
        self.animated_passes
            .extend(candidate.animated_passes().map(|pass| (image, pass)));
        *old = candidate;
        self.work.replace_image(image, input);
        // The cache stores cutoffs and layer dependencies, so remapping this
        // draw's private targets leaves the new entry valid for its layout.
        self.effect_cache.replace_image(image, cache_layer);
        self.vec3_slots = vec3_slots;
        self.retired_source_uploads = retired;
        self.prepared_bytes = prepared_bytes;
        self.production = None;
        self.placement_revision = self.placement_revision.wrapping_add(1);
        self.hit_revision = self.hit_revision.wrapping_add(1);
        if let Some(layer) = self.animated_layer_mut(image) {
            layer.base = state.clone();
            layer.written = state.clone();
        }
        Ok(())
    }

    /// Validates both parts of a live update before uploading its pixels and
    /// publishing the placement. This is the same-extent path for effect chains.
    ///
    /// # Errors
    /// Refuses invalid placement or incompatible pixels.
    pub fn set_image_texture_and_layer(
        &mut self,
        gpu: &Gpu,
        image: usize,
        pixels: &DecodedImage,
        state: &wlr_content::ImageLayerState,
    ) -> Result<(), RenderError> {
        let draw = self
            .images
            .get(image)
            .ok_or_else(|| RenderError::Input("unknown live layer image".into()))?;
        let placement = draw.layer_placement(self.scene_size, self.camera.offset(), state)?;
        self.replace_image_texture(gpu, image, pixels)?;
        self.update_layer_base(gpu, image, state, placement);
        Ok(())
    }

    /// Replaces the pixels of a decoded texture image (rebuilt SceneScript
    /// text). A plain directly drawn texture gets a new texture of the new
    /// size and only its composite is rebound. This operation writes in place
    /// at the prepared extent when an effect chain or an active LayerOutput
    /// reader uses the texture (decision `scenescript/live-text-canvas-grows`).
    /// Pipelines are kept either way.
    ///
    /// # Errors
    /// Images whose source is not a decoded texture, empty or oversized
    /// pixels, or pixels incompatible with a fixed source format or extent.
    /// Nothing is changed then.
    pub fn replace_image_texture(
        &mut self,
        gpu: &Gpu,
        image: usize,
        pixels: &DecodedImage,
    ) -> Result<(), RenderError> {
        let draw = self
            .images
            .get(image)
            .ok_or_else(|| RenderError::Input("unknown live layer image".into()))?;
        let target = match &draw.live {
            LiveSource::Replaceable { target } => *target,
            LiveSource::ChainSource { target, normalize } => {
                let normalize = normalize.as_deref().cloned();
                return self.replace_chain_source(gpu, image, *target, normalize, pixels);
            }
            _ => {
                return Err(RenderError::Input(
                    "live texture replacement needs a decoded texture layer".into(),
                ));
            }
        };
        let old = &self.targets[target].texture;
        let old_bytes = authored::texture_level_bytes(old.format(), [old.width(), old.height()])?;
        let new_bytes = authored::rgba_bytes([pixels.width, pixels.height])?;
        self.check_live_texture_peak(new_bytes)?;
        let prepared = self
            .prepared_bytes
            .checked_sub(old_bytes)
            .and_then(|n| n.checked_add(new_bytes))
            .ok_or_else(|| RenderError::Input("live texture reservation overflow".into()))?;
        // Keep the current uniform and rebind its inputs to the new texture.
        let (replacement, bind) = preparation::checked(gpu, "live texture", || {
            let replacement = ImageTarget::upload(gpu, pixels)?;
            let prefix_view = draw
                .blend_prefix
                .map_or(&replacement.view, |prefix| &self.targets[prefix].view);
            let bind = pass_bind_group(
                gpu,
                &self.pass_layout,
                [
                    &self.linear_sampler,
                    &self.repeat_sampler,
                    &self.linear_sampler,
                ],
                [&replacement.view, prefix_view, &replacement.view],
                &draw.composite.prepared().uniform,
            );
            Ok((replacement, bind))
        })?;
        let original = std::mem::replace(&mut self.targets[target], replacement);
        // Upload accounting stays monotonic across the replacement.
        self.retired_source_uploads = self.retired_source_uploads.and_then(|count| {
            original
                .source_uploads
                .snapshot()
                .and_then(|uploads| count.checked_add(uploads))
        });
        let draw = &mut self.images[image];
        draw.composite.prepared_mut().bind = bind;
        draw.reserved_bytes = draw.reserved_bytes - old_bytes + new_bytes;
        self.prepared_bytes = prepared;
        self.effect_cache.source_changed(image);
        Ok(())
    }

    fn check_live_texture_peak(&self, additional_bytes: u64) -> Result<(), RenderError> {
        if self
            .prepared_bytes
            .saturating_add(self.live_external_bytes)
            .saturating_add(additional_bytes)
            > SCENE_GPU_PROFILE_BYTES
        {
            return Err(RenderError::Input(format!(
                "live texture exceeds {SCENE_GPU_PROFILE_MIB} MiB GPU profile"
            )));
        }
        Ok(())
    }

    /// Writes new pixels into the first texture of an image's effect chain.
    fn replace_chain_source(
        &mut self,
        gpu: &Gpu,
        image: usize,
        target: usize,
        normalize: Option<wlr_content::TextureInfo>,
        pixels: &DecodedImage,
    ) -> Result<(), RenderError> {
        let texture = &self.targets[target].texture;
        let extent = [texture.width(), texture.height()];
        if [pixels.width, pixels.height] != extent {
            return Err(RenderError::Input(format!(
                "live texture {}x{} differs from its effect chain source {}x{}",
                pixels.width, pixels.height, extent[0], extent[1]
            )));
        }
        if pixels.rgba.len() as u64 != u64::from(pixels.width) * u64::from(pixels.height) * 4 {
            return Err(RenderError::Input(
                "RGBA buffer length does not match extent".into(),
            ));
        }
        match normalize {
            None => {
                // The chain reads this upload (directly or through its
                // per-frame COPY pass): overwrite its only level.
                if texture.format() != wgpu::TextureFormat::Rgba8Unorm {
                    return Err(RenderError::Input(
                        "live texture replacement requires an RGBA8 effect chain source".into(),
                    ));
                }
                if texture.mip_level_count() != 1 {
                    return Err(RenderError::Input(
                        "live texture replacement of a mipmapped effect source".into(),
                    ));
                }
                self.targets[target].write_source(gpu, 0, pixels);
            }
            Some(info) => {
                // The upload was retired after normalization at preparation:
                // upload the new pixels temporarily and normalize them into
                // the same retained target again.
                let copy = wlr_content::SourceCopy {
                    texels: wlr_content::TexelLayout::Rgba8,
                    info,
                    additional_mips: Vec::new(),
                };
                let upload_bytes = authored::source_upload_bytes(
                    (extent, &pixels.rgba),
                    &copy,
                    gpu.bc_textures(),
                )?;
                // The destination of COPY is already counted in prepared_bytes.
                let copy_uniform =
                    authored::copy_bytes(&copy)? - authored::rgba_bytes(copy.info.logical)?;
                self.check_live_texture_peak(upload_bytes + copy_uniform)?;
                let upload = authored::upload_rgba_source(gpu, pixels, &copy)?;
                let pass = authored::PreparedPass::copy(gpu, &upload, &copy.info, target)?;
                let view = &self.targets[target].view;
                authored::checked(gpu, || {
                    let mut encoder =
                        gpu.device
                            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                                label: Some("live-source-normalization"),
                            });
                    pass.render(
                        gpu,
                        &mut encoder,
                        view,
                        0.,
                        &wlr_content::AudioSpectrum::SILENT,
                        authored::PointerUniforms::CENTRE,
                        None,
                    );
                    gpu.queue.submit([encoder.finish()]);
                    Ok(())
                })?;
                drop(pass);
                // Upload accounting stays monotonic across the retired upload.
                self.retired_source_uploads = self.retired_source_uploads.and_then(|count| {
                    upload
                        .source_uploads
                        .snapshot()
                        .and_then(|uploads| count.checked_add(uploads))
                });
            }
        }
        self.effect_cache.source_changed(image);
        Ok(())
    }

    /// Commits a finite RGB to a known tint slot without changing alpha, blend or visibility.
    /// Disabled tint slots retain their value and own no GPU pass.
    ///
    /// # Errors
    /// Rejects unknown slots, non-finite values and inconsistent prepared targets before mutation.
    pub fn set_vec3(&mut self, slot: Vec3Slot, value: [f32; 3]) -> Result<(), RenderError> {
        if !value.iter().all(|v| v.is_finite()) {
            return Err(RenderError::Input("property Vec3 must be finite".into()));
        }
        // This tiny copy separates immutable target validation from the owned Params update.
        let binding = self
            .vec3_slots
            .get(&slot)
            .copied()
            .ok_or_else(|| RenderError::Input("unknown property Vec3 slot".into()))?;
        if let Some(pass_index) = binding.pass {
            let Vec3Target::TintColor { image, .. } = binding.target;
            let prepared = self
                .images
                .get_mut(image)
                .and_then(|image| image.passes.get_mut(pass_index));
            let Some(PreparedPass::Native(pass)) = prepared else {
                return Err(RenderError::Input(
                    "property slot has no native tint pass".into(),
                ));
            };
            if pass.params.v[0][0] != 6.0 {
                return Err(RenderError::Input(
                    "property slot targets another pass kind".into(),
                ));
            }
            if pass.params.v[5][..3] != value {
                pass.params.v[5][..3].copy_from_slice(&value);
                pass.uploads.material_changed();
                self.effect_cache.invalidate(image, pass_index);
            }
        }
        // No fallible operation follows the sole Params write.
        self.vec3_slots
            .get_mut(&slot)
            .expect("validated owned slot remains present")
            .value = value;
        Ok(())
    }

    /// Replaces the current 16/32/64-band stereo spectrum; zeroes represent silence.
    ///
    /// # Errors
    /// Rejects non-finite or negative amplitudes before changing any band.
    pub fn set_audio_spectrum(
        &mut self,
        spectrum: &wlr_content::AudioSpectrum,
    ) -> Result<(), RenderError> {
        self.set_audio_spectrum_changed(spectrum).map(|_| ())
    }

    /// Replaces the spectrum and reports exact changes in native AudioPulse responses.
    /// Changes outside a pass's selected bands or inside its clamped plateau are quiet.
    /// This does not classify other sources of scene animation.
    ///
    /// # Errors
    /// Rejects non-finite or negative amplitudes without replacing either channel.
    pub fn set_audio_spectrum_changed(
        &mut self,
        spectrum: &wlr_content::AudioSpectrum,
    ) -> Result<bool, RenderError> {
        // Every resolution is validated before any band is replaced.
        if !spectrum.is_valid() {
            return Err(RenderError::Input("invalid scene audio spectrum".into()));
        }
        // Authored spectrum readers have no closed response model: any band
        // change is conservatively a visual change.
        let authored_changed = *spectrum != self.audio_spectrum
            && self.images.iter().flat_map(|image| &image.passes).any(
                |pass| matches!(pass, PreparedPass::Authored(pass) if pass.reads_audio_spectrum()),
            );
        // Native AudioPulse reads only the sixteen-band spectrum.
        let native_changed = replace_audio_spectrum(
            &mut self.audio_spectrum.bands16,
            spectrum.bands16,
            self.images
                .iter()
                .flat_map(|image| &image.passes)
                .filter_map(|pass| {
                    if let PreparedPass::Native(pass) = pass
                        && pass.params.v[0][0] == 7.
                    {
                        Some((pass.params.v[1], pass.params.v[2]))
                    } else {
                        None
                    }
                }),
        )?;
        self.audio_spectrum = *spectrum;
        Ok(native_changed || authored_changed)
    }

    /// Whether the renderer has slots for current or previous media covers.
    pub fn has_media_thumbnail_slots(&self) -> bool {
        self.media_thumbnails.is_some()
    }

    /// Updates the shared covers and returns whether the scene needs a new frame.
    /// A missing cover selects the authored fallback. Identical IDs reuse the upload.
    ///
    /// # Errors
    /// Rejects a changed thumbnail with invalid RGBA8 bytes or a side outside 1..=256.
    pub fn set_media_thumbnails(
        &mut self,
        current: Option<MediaThumbnail<'_>>,
        previous: Option<MediaThumbnail<'_>>,
    ) -> Result<bool, RenderError> {
        let Some(thumbnails) = &mut self.media_thumbnails else {
            return Ok(false);
        };
        let (changed, rebind) = thumbnails.update([current, previous])?;
        if !changed.contains(&true) {
            return Ok(false);
        }
        let mut needs_frame = false;
        for (image, draw) in self.images.iter_mut().enumerate() {
            for (index, pass) in draw.passes.iter_mut().enumerate() {
                if let PreparedPass::Authored(pass) = pass
                    && pass.reads_media_thumbnails(changed)
                {
                    if pass.reads_media_thumbnails(rebind) {
                        pass.bind_media_thumbnails(thumbnails);
                    }
                    self.effect_cache.invalidate(image, index);
                    needs_frame = true;
                }
            }
        }
        Ok(needs_frame)
    }
    /// Renders an exact scene timestamp, incrementally scheduling capacity-limited particles.
    ///
    /// Equivalent to [`produce`](Self::produce) followed by
    /// [`compose_current`](Self::compose_current) with the runtime camera; the
    /// production stays current for further outputs.
    ///
    /// # Errors
    /// Returns an explicit error when a particle seek or replay exceeds the frame
    /// work budget. Live hosts should supply an active clock that pauses long gaps.
    pub fn render(
        &mut self,
        gpu: &Gpu,
        output: &wgpu::Texture,
        time: Duration,
        _epoch_millis: u64,
    ) -> Result<(), RenderError> {
        let publication = self.produce(gpu, time)?;
        self.compose_current(gpu, output, self.camera.offset(), publication)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "one image's passes need the history-copy counter and the optional GPU timing"
    )]
    fn encode_image_effects<const TIMED: bool>(
        &self,
        gpu: &Gpu,
        encoder: &mut wgpu::CommandEncoder,
        image_index: usize,
        image: &ImageDraw,
        time: Duration,
        history_copies: &mut u64,
        timing: Option<&mut gpu_timing::Timing>,
    ) -> u64 {
        self.encode_image_effect_suffix::<TIMED, true>(
            gpu,
            encoder,
            image_index,
            image,
            self.effect_cache.reusable_prefix(image_index),
            time,
            history_copies,
            timing,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "one image's passes need the history-copy counter and the optional GPU timing"
    )]
    fn encode_image_effect_suffix<const TIMED: bool, const REDRAW: bool>(
        &self,
        gpu: &Gpu,
        encoder: &mut wgpu::CommandEncoder,
        image_index: usize,
        image: &ImageDraw,
        skip: usize,
        time: Duration,
        history_copies: &mut u64,
        timing: Option<&mut gpu_timing::Timing>,
    ) -> u64 {
        let mut timing = if TIMED { timing } else { None };
        let prefix = if REDRAW { "redraw/" } else { "" };
        let mut effect_passes = 0;
        for (offset, pass) in image.passes[skip..].iter().enumerate() {
            let pass_index = skip + offset;
            if let PreparedPass::Copy {
                source,
                destination,
                extent,
            } = pass
            {
                let span = timing.as_deref_mut().and_then(|timing| {
                    let label = gpu_timing::history_copy_label(prefix, image_index, pass_index);
                    timing.open(encoder, &label)
                });
                encoder.copy_texture_to_texture(
                    self.targets[*source].texture.as_image_copy(),
                    self.targets[*destination].texture.as_image_copy(),
                    wgpu::Extent3d {
                        width: extent[0],
                        height: extent[1],
                        depth_or_array_layers: 1,
                    },
                );
                if let Some(timing) = timing.as_deref() {
                    timing.close(encoder, span);
                }
                *history_copies += 1;
                continue;
            }
            if let PreparedPass::Native(pass) = pass
                && pass.scissor == Some(visible_crop::SKIP)
            {
                continue;
            }
            effect_passes += 1;
            let pass = match pass {
                PreparedPass::Copy { .. } => unreachable!("copy handled before draw"),
                PreparedPass::Native(pass) => pass,
                PreparedPass::Authored(pass) => {
                    let span = timing
                        .as_deref_mut()
                        .and_then(|timing| timing.open(encoder, "authored"));
                    let output = &self.targets[pass.output];
                    let timestamp_writes = timing.as_deref_mut().and_then(|timing| {
                        let label = gpu_timing::authored_pass_label(
                            prefix,
                            image_index,
                            pass_index,
                            pass,
                            &output.texture,
                        );
                        timing.pass(&label)
                    });
                    pass.render(
                        gpu,
                        encoder,
                        &output.view,
                        time.as_secs_f32(),
                        &self.audio_spectrum,
                        authored::PointerUniforms {
                            parallax: self.camera.parallax_position(),
                            position: self.pointer_position.unwrap_or([0.5; 2]),
                        },
                        timestamp_writes,
                    );
                    if let Some(timing) = timing.as_deref() {
                        timing.close(encoder, span);
                    }
                    continue;
                }
            };
            // Texels outside the scissor are never read by a visible
            // fragment; the poison test mode makes any such read visible.
            let clear = if pass.scissor.is_some() && self.crop_mode == VisibleCrop::Poison {
                visible_crop::POISON
            } else {
                wgpu::Color::TRANSPARENT
            };
            let mut render = begin_timed_pass(
                encoder,
                &self.targets[pass.output].view,
                wgpu::LoadOp::Clear(clear),
                timing.as_deref_mut().and_then(|timing| {
                    let mode = gpu_timing::native_label(pass.params.v[0][0]);
                    let label =
                        gpu_timing::native_pass_label(prefix, image_index, pass_index, mode);
                    timing.pass_with_aggregate(&label, Some(mode))
                }),
            );
            if let Some([x, y, width, height]) = pass.scissor {
                render.set_scissor_rect(x, y, width, height);
            }
            render.set_pipeline(self.effect_pipeline.get());
            render.set_bind_group(0, &pass.bind, &[]);
            render.draw(0..6, 0..1);
        }
        effect_passes
    }

    /// Runs and submits the source-level work of one frame for [`Self::produce`].
    /// Returns the particle snapshot, work counts (effect passes, history
    /// copies, skipped composites) and the committed revision.
    fn produce_layers<const TIMED: bool>(
        &mut self,
        gpu: &Gpu,
        time: Duration,
        timing: Option<&mut gpu_timing::Timing>,
    ) -> Result<(particles::PreparedParticles, [u64; 3], u64), RenderError> {
        let mut timing = if TIMED { timing } else { None };
        if !self.histories.is_empty()
            && self
                .history_last_time
                .is_some_and(|previous| time < previous)
        {
            return Err(RenderError::Input(
                "history requires nondecreasing source time; recreate for backward seek".into(),
            ));
        }
        let revision = self
            .layer_revision
            .checked_add(1)
            .ok_or_else(|| RenderError::Input("scene production revision overflow".into()))?;
        let needed = &self.work.needed;
        for &(image, index) in &self.animated_passes {
            if !needed[image] {
                continue;
            }
            let PreparedPass::Authored(pass) = &mut self.images[image].passes[index] else {
                unreachable!("the animation index contains only authored passes");
            };
            if pass.sample_property_animations(gpu, time.as_secs_f64()) {
                self.effect_cache.invalidate(image, index);
            }
        }
        self.effect_cache.prepare(revision, needed);
        for (image, &produce) in self.images.iter_mut().zip(needed) {
            if !produce {
                continue;
            }
            // Every timed input samples the current source time on its first
            // visible frame, even when it skipped every earlier production.
            for (target, source) in &mut self.timed_images[image.timed_range.clone()] {
                source.update(gpu, &self.targets[*target], time);
            }
            if let Some(puppet) = &mut image.puppet {
                puppet.update(gpu, time);
            }
            for pass in &mut image.passes {
                if let PreparedPass::Authored(pass) = pass {
                    pass.update_images(gpu, time);
                }
            }
        }
        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("scene-shared-layer-production"),
            });
        let span = timing.as_deref_mut().and_then(|timing| {
            timing.begin();
            timing.open(&mut encoder, "produce")
        });
        self.particles
            .set_audio_spectrum(&self.audio_spectrum.bands16);
        self.particles.set_pointer_position(self.pointer_position);
        let particles = self.particles.prepare(gpu, time)?;
        for (image, &produce) in self.images.iter_mut().zip(needed) {
            if !produce {
                continue;
            }
            for pass in &mut image.passes {
                if let PreparedPass::Native(pass) = pass {
                    pass.update_uniforms(gpu, time, &self.audio_spectrum.bands16);
                }
            }
        }
        if !self.history_initialized {
            for &index in &self.histories {
                drop(begin_timed_pass(
                    &mut encoder,
                    &self.targets[index].view,
                    wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                    timing
                        .as_deref_mut()
                        .and_then(|timing| timing.pass(&format!("history_clear/target{index}"))),
                ));
            }
        }
        let mut effect_passes = 0;
        let mut history_copies = 0;
        let mut skipped_composites = 0;
        if let Some(snapshot) = &self.snapshot {
            let view = &self.targets[snapshot.target].view;
            // Prefix scenes compose once, with the production camera and this
            // production's shake; the output path then presents that
            // composition without moving it, so a layer reading the prefix
            // sees the scene where it is drawn (decision `scene/camera-shake-with-snapshot`).
            let shake = self.shake.map_or([0.0; 2], |shake| shake.delta(time));
            let camera = (self.parallax || shake != [0.0; 2]).then(|| self.camera.offset());
            // Producers never read the prefix (content-validated), so their
            // outputs are complete before the first consumer draw. History
            // on a retained member whose group was discarded also runs here.
            for (index, image) in self.images.iter().enumerate() {
                if needed[index] && (self.producers[index] || !self.composed_images[index]) {
                    effect_passes += self.encode_image_effect_suffix::<TIMED, false>(
                        gpu,
                        &mut encoder,
                        index,
                        image,
                        self.effect_cache.planned_prefix(index),
                        time,
                        &mut history_copies,
                        timing.as_deref_mut(),
                    );
                }
            }
            {
                let _clear = begin_timed_pass(
                    &mut encoder,
                    view,
                    wgpu::LoadOp::Clear(self.clear),
                    timing
                        .as_deref_mut()
                        .and_then(|timing| timing.pass("snapshot_clear")),
                );
            }
            for (&group, &target) in &snapshot.groups {
                if !needed[group] {
                    continue;
                }
                let _clear = begin_timed_pass(
                    &mut encoder,
                    &self.targets[target].view,
                    wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                    timing
                        .as_deref_mut()
                        .and_then(|timing| timing.pass(&format!("group_clear/img{group}"))),
                );
            }
            for command in &self.draw_order {
                let (index, group_needed, view, pipelines, puppet_pipelines) = match *command {
                    wlr_content::SceneDraw::Image(index) => (
                        index,
                        true,
                        view,
                        &snapshot.prefix_pipelines,
                        &snapshot.puppet_prefix_pipelines,
                    ),
                    wlr_content::SceneDraw::GroupMember { group, image } => {
                        let target = snapshot.groups.get(&group).ok_or_else(|| {
                            RenderError::Input("group member without group target".into())
                        })?;
                        (
                            image,
                            needed[group],
                            &self.targets[*target].view,
                            &snapshot.group_pipelines,
                            &snapshot.puppet_group_pipelines,
                        )
                    }
                    wlr_content::SceneDraw::Particles { start, len } => {
                        let pose = match camera {
                            None => particles::RasterPose::STILL,
                            Some(camera) => {
                                particles::RasterPose::new(camera, self.scene_size, shake)?
                            }
                        };
                        // The snapshot prefix is scene-sized: never placed or zoomed.
                        self.particles.draw_range_with_camera::<TIMED>(
                            gpu,
                            &mut encoder,
                            view,
                            &particles,
                            (start, len),
                            pose,
                            placement::Transform::IDENTITY,
                            timing.as_deref_mut(),
                        )?;
                        continue;
                    }
                };
                let image = &self.images[index];
                let draw_composite = if group_needed && image.is_visible() {
                    let skip = image.skips_composite(
                        #[cfg(test)]
                        self.draw_identity_composites,
                    );
                    skipped_composites += u64::from(skip);
                    !skip
                } else {
                    false
                };
                if !needed[index] {
                    continue;
                }
                {
                    {
                        let mut params = *image.composite.params();
                        if let Some(camera) = camera {
                            let origin = camera_origin(
                                camera,
                                self.scene_size[0],
                                image.base_origin,
                                image.parallax,
                            )?;
                            let origin =
                                camera_shake::translated(origin, shake, image.shake_fixed)?;
                            let delta = [
                                origin[0] - image.base_origin[0],
                                origin[1] - image.base_origin[1],
                            ];
                            if let Some(PreparedPass::Authored(base)) = image.passes.first() {
                                base.shift_screen(
                                    gpu,
                                    [
                                        2. * delta[0] / self.scene_size[0] as f32,
                                        -2. * delta[1] / self.scene_size[1] as f32,
                                    ],
                                );
                            }
                            // A reflection read follows the layer it is drawn under.
                            if let Some(lit) = image.lit.filter(|lit| lit.reflection)
                                && let Some(PreparedPass::Native(resample)) = image.passes.first()
                            {
                                let params = reflection_params(&lit.frame, self.scene_size, delta);
                                gpu.queue.write_buffer(
                                    &resample.uniform,
                                    0,
                                    bytemuck::bytes_of(&params),
                                );
                            }
                            params.v[7][..2].copy_from_slice(&origin);
                        }
                        if let Some(over_scene) = image.over_scene {
                            let PreparedPass::Native(pass) = &image.passes[over_scene.pass] else {
                                unreachable!("the scene behind a layer is read by a native pass");
                            };
                            gpu.queue.write_buffer(
                                &pass.uniform,
                                0,
                                bytemuck::bytes_of(&over_scene_params(
                                    &params,
                                    self.scene_size,
                                    over_scene.color,
                                )),
                            );
                        }
                        if !self.producers[index] {
                            effect_passes += self.encode_image_effect_suffix::<TIMED, false>(
                                gpu,
                                &mut encoder,
                                index,
                                image,
                                self.effect_cache.planned_prefix(index),
                                time,
                                &mut history_copies,
                                timing.as_deref_mut(),
                            );
                        }
                        if !draw_composite {
                            continue;
                        }
                        let composite = image.composite.prepared();
                        if let Some(prefix) = image.blend_prefix {
                            // Copy the whole accumulator so rotated and skinned
                            // geometry can sample its exact post-camera pixels.
                            let source = &self.targets[snapshot.target].texture;
                            let span = timing.as_deref_mut().and_then(|timing| {
                                timing.open(&mut encoder, &format!("prefix_copy/img{index}"))
                            });
                            encoder.copy_texture_to_texture(
                                source.as_image_copy(),
                                self.targets[prefix].texture.as_image_copy(),
                                source.size(),
                            );
                            if let Some(timing) = timing.as_deref() {
                                timing.close(&mut encoder, span);
                            }
                            history_copies += 1;
                        }
                        // RGB-only stores preserve the opaque clear alpha for EVERY
                        // frame and arbitrary authored/material alpha values.
                        gpu.queue
                            .write_buffer(&composite.uniform, 0, bytemuck::bytes_of(&params));
                        let mut draw = begin_timed_pass(
                            &mut encoder,
                            view,
                            wgpu::LoadOp::Load,
                            timing.as_deref_mut().and_then(|timing| {
                                let label = match command {
                                    wlr_content::SceneDraw::GroupMember { .. } => "group_composite",
                                    _ => "prefix_composite",
                                };
                                timing.pass(&format!("{label}/img{index}"))
                            }),
                        );
                        draw.set_bind_group(0, &composite.bind, &[]);
                        if let Some(puppet) = &image.puppet {
                            draw.set_pipeline(puppet_pipelines[image.blend].get());
                            puppet.draw(&mut draw);
                        } else {
                            draw.set_pipeline(pipelines[image.blend].get());
                            draw.draw(0..6, 0..1);
                        }
                    }
                }
            }
        } else {
            for (index, image) in self.images.iter().enumerate() {
                if !needed[index] {
                    continue;
                }
                effect_passes += self.encode_image_effect_suffix::<TIMED, false>(
                    gpu,
                    &mut encoder,
                    index,
                    image,
                    self.effect_cache.planned_prefix(index),
                    time,
                    &mut history_copies,
                    timing.as_deref_mut(),
                );
            }
        }
        if let Some(timing) = timing.as_deref_mut() {
            timing.close(&mut encoder, span);
            timing.resolve(&mut encoder);
        }
        // Submit production before any output-local uniforms are written. Every
        // later output submission has a queue dependency on these effect stores.
        // Bloom's snapshot reads are submitted on this same queue before the
        // next production can submit writes to the snapshot.
        gpu.queue.submit([encoder.finish()]);
        if let Some(timing) = timing {
            timing.submitted(gpu);
        }
        self.effect_cache.commit();
        self.layer_revision = revision;
        if !self.histories.is_empty() {
            self.history_initialized = true;
            self.history_last_time = Some(time);
        }
        Ok((
            particles,
            [effect_passes, history_copies, skipped_composites],
            revision,
        ))
    }

    /// Reports reserved scene GPU bytes for a host's aggregate output admission budget.
    pub fn prepared_gpu_bytes(&self) -> u64 {
        self.prepared_bytes
    }
    /// GPU bytes for a capture target and its aligned readback buffer.
    pub fn capture_gpu_bytes(size: [u32; 2]) -> u64 {
        let row = u64::from(size[0]) * 4;
        let readback_stride = row.div_ceil(256) * 256;
        (row + readback_stride).saturating_mul(u64::from(size[1]))
    }

    /// Captures an exact requested timestamp. Stateless scenes permit backward replay;
    /// persistent histories require nondecreasing source time or renderer recreation.
    ///
    /// # Errors
    /// Reports unsupported capture formats, output/resource limits, excessive pool
    /// replay work and GPU readback failures. Only encoded RGBA8/BGRA8 UNORM
    /// outputs support capture; returned channels are always RGBA order.
    pub fn capture(
        &mut self,
        gpu: &Gpu,
        size: [u32; 2],
        time: Duration,
        epoch_millis: u64,
    ) -> Result<Vec<u8>, RenderError> {
        let bgra = capture_is_bgra(self.output_format)?;
        let capture_bytes = Self::capture_gpu_bytes(size);
        if self.prepared_bytes.saturating_add(capture_bytes) > SCENE_GPU_PROFILE_BYTES {
            return Err(RenderError::Input(format!(
                "scene plus output/readback exceeds {SCENE_GPU_PROFILE_MIB} MiB GPU profile"
            )));
        }
        // A capture is its own output: crop to its size alone (decision `render/visible-crop-native-chains`).
        let outputs = self.crop_outputs.replace(&[size], self.layer_revision);
        let pixels =
            shared_scene::SharedSceneTarget::new(gpu, self, size).and_then(|mut target| {
                let frame = target.render(time, epoch_millis)?;
                readback(gpu, &frame.target.image, size)
            });
        self.crop_outputs = outputs;
        let mut pixels = pixels?;
        if bgra {
            for pixel in pixels.as_chunks_mut::<4>().0 {
                pixel.swap(0, 2);
            }
        }
        Ok(pixels)
    }
    /// Reports whether incremental capacity-limited particles need an active live clock.
    ///
    /// Exact offscreen captures still use their requested timestamp and replay budget.
    pub fn uses_particle_pool(&self) -> bool {
        self.particles.uses_pool()
    }

    pub fn scene_size(&self) -> [u32; 2] {
        self.scene_size
    }

    /// Announces the physical sizes of the outputs this renderer composes into.
    ///
    /// Native layer effect chains then draw only what the union of their
    /// visible (cover-cropped) rectangles needs (decision `render/visible-crop-native-chains`). Composing into
    /// a size outside the announced ones still produces an exact frame: that
    /// size joins the set and the chains are redrawn for it before composing.
    /// Sizes not composed for a while stop widening the region. An empty list
    /// forgets every size, so the next production is whole again.
    ///
    /// # Errors
    /// Rejects zero dimensions; nothing changes then.
    pub fn set_visible_outputs(&mut self, outputs: &[[u32; 2]]) -> Result<(), RenderError> {
        if outputs.iter().any(|size| size.contains(&0)) {
            return Err(RenderError::Input(
                "visible output dimensions must be nonzero".into(),
            ));
        }
        self.crop_outputs.replace(outputs, self.layer_revision);
        Ok(())
    }

    /// Selects whether native chains are cropped; [`VISIBLE_CROP_ENV`] sets the
    /// initial mode. Takes effect on the next production.
    pub fn set_visible_crop(&mut self, mode: VisibleCrop) {
        self.crop_mode = mode;
    }

    /// Sets every eligible chain's scissors for `region` (scene units) seen
    /// with `camera` and this production's `shake`; `None` makes every chain
    /// whole. Returns whether any pass is cropped.
    fn plan_crop(
        &mut self,
        region: Option<visible_crop::Rect>,
        camera: CameraOffset,
        shake: [f64; 2],
    ) -> bool {
        let mut need = std::mem::take(&mut self.crop_need);
        let mut cropped = false;
        for (image, &produce) in self.images.iter_mut().zip(&self.work.needed) {
            if !produce {
                continue;
            }
            let ImageDraw {
                passes,
                composite,
                base_origin,
                parallax,
                shake_fixed,
                crop,
                ..
            } = image;
            let Some(plan) = crop else { continue };
            let placed = region.and_then(|region| {
                camera_origin(camera, self.scene_size[0], *base_origin, *parallax)
                    .and_then(|origin| camera_shake::translated(origin, shake, *shake_fixed))
                    .ok()
                    .map(|origin| (region, origin))
            });
            match placed {
                Some((region, origin)) => {
                    cropped |= plan.apply(
                        passes,
                        &self.targets,
                        composite.params(),
                        origin,
                        region,
                        &mut need,
                    );
                }
                None => visible_crop::clear(passes),
            }
        }
        self.crop_need = need;
        cropped
    }
}
/// Centered fill: scale both scene axes by one physical pixel scale, then crop.
pub(crate) fn cover_scale(scene: [u32; 2], output: [u32; 2]) -> [f32; 2] {
    let scale = (output[0] as f32 / scene[0] as f32).max(output[1] as f32 / scene[1] as f32);
    [
        scene[0] as f32 * scale / output[0] as f32,
        scene[1] as f32 * scale / output[1] as f32,
    ]
}

fn capture_is_bgra(format: wgpu::TextureFormat) -> Result<bool, RenderError> {
    match format {
        wgpu::TextureFormat::Rgba8Unorm => Ok(false),
        wgpu::TextureFormat::Bgra8Unorm => Ok(true),
        _ => Err(RenderError::Input(format!(
            "scene capture requires RGBA8/BGRA8 UNORM output, got {format:?}"
        ))),
    }
}

fn readback(gpu: &Gpu, target: &ImageTarget, size: [u32; 2]) -> Result<Vec<u8>, RenderError> {
    let stride = (size[0] * 4).div_ceil(256) * 256;
    let buffer = gpu.device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("frame-readback"),
        size: u64::from(stride) * u64::from(size[1]),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = gpu.device.create_command_encoder(&Default::default());
    encoder.copy_texture_to_buffer(
        wgpu::TexelCopyTextureInfo {
            texture: &target.texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        wgpu::TexelCopyBufferInfo {
            buffer: &buffer,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(stride),
                rows_per_image: Some(size[1]),
            },
        },
        wgpu::Extent3d {
            width: size[0],
            height: size[1],
            depth_or_array_layers: 1,
        },
    );
    gpu.queue.submit([encoder.finish()]);
    let (tx, rx) = mpsc::sync_channel(1);
    gpu.queue.map_read(buffer.slice(..), move |r| {
        let _ = tx.send(r);
    });
    gpu.device
        .poll(wgpu::PollType::Wait {
            submission_index: None,
            timeout: Some(Duration::from_secs(20)),
        })
        .map_err(|e| RenderError::Readback(e.to_string()))?;
    rx.recv_timeout(Duration::from_secs(1))
        .map_err(|e| RenderError::Readback(e.to_string()))?
        .map_err(|e| RenderError::Readback(e.to_string()))?;
    let bytes = buffer
        .slice(..)
        .get_mapped_range()
        .map_err(|e| RenderError::Readback(e.to_string()))?;
    let mut rgba = Vec::with_capacity((size[0] * size[1] * 4) as usize);
    for row in bytes.chunks(stride as usize) {
        rgba.extend_from_slice(&row[..size[0] as usize * 4]);
    }
    drop(bytes);
    buffer.unmap();
    Ok(rgba)
}

/// Producer targets bound by this pass's cross-image reads; empty (and
/// allocation-free) for every pass without one.
fn layer_views<'t>(
    pass: &wlr_content::AuthoredPass,
    outputs: &BTreeMap<usize, usize>,
    target_at: impl Fn(usize) -> &'t ImageTarget,
) -> BTreeMap<usize, &'t ImageTarget> {
    pass.textures
        .values()
        .filter_map(|texture| match texture {
            wlr_content::PassTexture::LayerOutput(read) => outputs
                .get(&read.image)
                .map(|&target| (read.image, target_at(target))),
            _ => None,
        })
        .collect()
}

fn texture_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: true },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    }
}
fn make_pass(
    gpu: &Gpu,
    layout: &wgpu::BindGroupLayout,
    samplers: [&wgpu::Sampler; 3],
    targets: &(impl Index<usize, Output = ImageTarget> + ?Sized),
    inputs: [usize; 3],
    output: usize,
    params: Params,
) -> Result<Pass, RenderError> {
    make_pass_with_views(
        gpu,
        layout,
        samplers,
        inputs.map(|index| &targets[index].view),
        inputs,
        output,
        params,
    )
}

fn make_pass_with_views(
    gpu: &Gpu,
    layout: &wgpu::BindGroupLayout,
    samplers: [&wgpu::Sampler; 3],
    views: [&wgpu::TextureView; 3],
    inputs: [usize; 3],
    output: usize,
    params: Params,
) -> Result<Pass, RenderError> {
    let uniform = preparation::buffer_init(
        &gpu.device,
        &wgpu::util::BufferInitDescriptor {
            label: Some("pass-uniform"),
            contents: bytemuck::bytes_of(&params),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        },
    )?;
    let bind = pass_bind_group(gpu, layout, samplers, views, &uniform);
    Ok(Pass {
        bind,
        uniform,
        params,
        inputs,
        output,
        uploads: native_uniforms::State::initialized(native_uniforms::Dependency::Time),
        scissor: None,
    })
}

fn pass_bind_group(
    gpu: &Gpu,
    layout: &wgpu::BindGroupLayout,
    samplers: [&wgpu::Sampler; 3],
    views: [&wgpu::TextureView; 3],
    uniform: &wgpu::Buffer,
) -> wgpu::BindGroup {
    gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("pass-inputs"),
        layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: uniform.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::TextureView(views[0]),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: wgpu::BindingResource::TextureView(views[1]),
            },
            wgpu::BindGroupEntry {
                binding: 3,
                resource: wgpu::BindingResource::TextureView(views[2]),
            },
            wgpu::BindGroupEntry {
                binding: 4,
                resource: wgpu::BindingResource::Sampler(samplers[0]),
            },
            wgpu::BindGroupEntry {
                binding: 5,
                resource: wgpu::BindingResource::Sampler(samplers[1]),
            },
            wgpu::BindGroupEntry {
                binding: 6,
                resource: wgpu::BindingResource::Sampler(samplers[2]),
            },
        ],
    })
}
/// Whether an image is a composition group: its base reads its own group target.
fn group_read(image: &wlr_content::SceneImage) -> bool {
    matches!(&image.source, wlr_content::ImageSource::AuthoredBase(pass)
        if matches!(pass.textures.get(&0), Some(wlr_content::PassTexture::SceneSnapshot(read)) if read.group))
}
fn prefix_color_writes() -> wgpu::ColorWrites {
    wgpu::ColorWrites::RED | wgpu::ColorWrites::GREEN | wgpu::ColorWrites::BLUE
}
fn scene_pipeline(
    gpu: &Gpu,
    shader: &ShaderModule,
    layout: &wgpu::PipelineLayout,
    format: wgpu::TextureFormat,
    blend: Option<wgpu::BlendState>,
) -> wgpu::RenderPipeline {
    scene_pipeline_with_mask(gpu, shader, layout, format, blend, wgpu::ColorWrites::ALL)
}
fn scene_pipeline_with_mask(
    gpu: &Gpu,
    shader: &ShaderModule,
    layout: &wgpu::PipelineLayout,
    format: wgpu::TextureFormat,
    blend: Option<wgpu::BlendState>,
    write_mask: wgpu::ColorWrites,
) -> wgpu::RenderPipeline {
    gpu.create_pipeline(&Pipeline {
        label: "scene-pass",
        layout,
        vertex: EntryPoint {
            module: shader,
            entry: "vertex",
        },
        buffers: &[],
        fragment: EntryPoint {
            module: shader,
            entry: "fragment",
        },
        target: wgpu::ColorTargetState {
            format,
            blend,
            write_mask,
        },
    })
}
/// Requests [`scene_pipeline`] for a renderer candidate.
fn request_scene_pipeline(
    builds: &Builds<'_, '_>,
    shader: &ShaderModule,
    layout: &wgpu::PipelineLayout,
    format: wgpu::TextureFormat,
    blend: Option<wgpu::BlendState>,
) -> BuiltPipeline {
    request_scene_pipeline_with_mask(
        builds,
        shader,
        layout,
        format,
        blend,
        wgpu::ColorWrites::ALL,
    )
}
fn request_scene_pipeline_with_mask(
    builds: &Builds<'_, '_>,
    shader: &ShaderModule,
    layout: &wgpu::PipelineLayout,
    format: wgpu::TextureFormat,
    blend: Option<wgpu::BlendState>,
    write_mask: wgpu::ColorWrites,
) -> BuiltPipeline {
    let (shader, layout) = (shader.clone(), layout.clone());
    builds.request("scene", move |gpu| {
        scene_pipeline_with_mask(gpu, &shader, &layout, format, blend, write_mask)
    })
}
fn additive_blend() -> wgpu::BlendState {
    wgpu::BlendState {
        color: wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::SrcAlpha,
            dst_factor: wgpu::BlendFactor::One,
            operation: wgpu::BlendOperation::Add,
        },
        alpha: wgpu::BlendComponent::OVER,
    }
}
fn hardware_multiply_blend() -> wgpu::BlendState {
    wgpu::BlendState {
        color: wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::Zero,
            dst_factor: wgpu::BlendFactor::Src,
            operation: wgpu::BlendOperation::Add,
        },
        alpha: wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::Zero,
            dst_factor: wgpu::BlendFactor::One,
            operation: wgpu::BlendOperation::Add,
        },
    }
}
fn begin_pass<'a>(
    encoder: &'a mut wgpu::CommandEncoder,
    view: &wgpu::TextureView,
    load: wgpu::LoadOp<wgpu::Color>,
) -> wgpu::RenderPass<'a> {
    begin_timed_pass(encoder, view, load, None)
}
fn begin_timed_pass<'a>(
    encoder: &'a mut wgpu::CommandEncoder,
    view: &wgpu::TextureView,
    load: wgpu::LoadOp<wgpu::Color>,
    timestamp_writes: Option<wgpu::RenderPassTimestampWrites<'_>>,
) -> wgpu::RenderPass<'a> {
    encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some("scene-draw"),
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view,
            depth_slice: None,
            resolve_target: None,
            ops: wgpu::Operations {
                load,
                store: wgpu::StoreOp::Store,
            },
        })],
        depth_stencil_attachment: None,
        timestamp_writes,
        occlusion_query_set: None,
        multiview_mask: None,
    })
}

fn replace_audio_spectrum(
    current: &mut [[f32; 16]; 2],
    spectrum: [[f32; 16]; 2],
    mut pulses: impl Iterator<Item = ([f32; 4], [f32; 4])>,
) -> Result<bool, RenderError> {
    if spectrum
        .iter()
        .flatten()
        .any(|value| !value.is_finite() || *value < 0.)
    {
        return Err(RenderError::Input("invalid scene audio spectrum".into()));
    }
    let changed = pulses.any(|(frequency, response)| {
        pulse_response(current, frequency, response)
            != pulse_response(&spectrum, frequency, response)
    });
    *current = spectrum;
    Ok(changed)
}

fn pulse_response(spectrum: &[[f32; 16]; 2], frequency: [f32; 4], response: [f32; 4]) -> f32 {
    let min = frequency[1] as usize;
    let max = frequency[2] as usize;
    let mut sum = 0.;
    for band in min..=max {
        sum += match frequency[0] as u32 {
            1 => spectrum[0][band],
            2 => spectrum[1][band],
            _ => (spectrum[0][band] + spectrum[1][band]) * 0.5,
        };
    }
    let amplitude = sum / (max - min + 1) as f32;
    let t = ((amplitude - response[0]) / (response[1] - response[0])).clamp(0., 1.);
    (t * t * (3. - 2. * t)).powf(frequency[3]).clamp(0., 1.) * response[2]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalized_quad_point_uses_the_drawn_extent_and_keeps_outside_coordinates() {
        let placement = [40.0, 30.0, 20.0, 8.0];
        for (point, uv) in [
            ([40.0, 30.0], [0.5, 0.5]),
            ([30.0, 26.0], [0.0, 0.0]),
            ([30.0, 34.0], [0.0, 1.0]),
            ([50.0, 26.0], [1.0, 0.0]),
            ([50.0, 34.0], [1.0, 1.0]),
            ([60.0, 22.0], [1.5, -0.5]),
        ] {
            assert_eq!(normalized_quad_point(placement, 0.0, point), Some(uv));
        }
    }

    #[test]
    fn normalized_quad_point_undoes_rotation_and_signed_scale() {
        let angle = std::f32::consts::FRAC_PI_2;
        let uv = normalized_quad_point([40.0, 30.0, -20.0, 8.0], angle, [36.0, 20.0]).unwrap();
        assert!((uv[0] - 1.0).abs() < 1e-6);
        assert!((uv[1] - 1.0).abs() < 1e-6);
    }

    #[test]
    fn normalized_quad_point_rejects_degenerate_quads() {
        for [width, height] in [[0.0, 8.0], [20.0, 0.0], [0.0, 0.0]] {
            assert_eq!(
                normalized_quad_point([40.0, 30.0, width, height], 0.0, [40.0, 30.0]),
                None
            );
        }
    }

    #[test]
    fn cursor_hit_uses_composed_shake() {
        let image = |origin, perspective| SceneImage {
            pivot: [0.; 2],
            initially_visible: true,
            source: wlr_content::ImageSource::Texture(DecodedImage {
                width: 1,
                height: 1,
                rgba: vec![255; 4],
            }),
            origin,
            parallax_depth: [0.0; 2],
            perspective,
            size: [4.0; 2],
            scale: [1.0; 3],
            angles: [0.0; 3],
            color: [1.0; 4],
            blend_mode: BlendMode::Opaque,
            color_blend_mode: None,
            effects: vec![],
            puppet: None,
            mesh: None,
        };
        let scene = Scene {
            width: 64,
            height: 64,
            clear_color: [0.0; 4],
            images: vec![
                image([24.0, 24.0, 0.0], false),
                image([40.0, 24.0, 0.0], true),
            ],
            draw_order: None,
            parallax: None,
            camera_zoom: wlr_content::CameraZoom::ONE,
            shake: Some(wlr_content::CameraShake {
                amplitude: 8.0,
                roughness: 0.0,
                speed: 1.0,
            }),
            bloom: None,
            particles: vec![],
            particle_atlases: vec![],
            sounds: vec![],
            property_animations: vec![],
            property_modules: vec![],
        };
        let gpu = Gpu::new(Gpu::instance(), None).expect("GPU required for scene production");
        let mut renderer =
            SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm).unwrap();
        let unshaken = [24.0, 24.0];
        assert_eq!(renderer.image_quad_point(0, unshaken), Some([0.5; 2]));

        // At one second the X cycle wraps and the Y cycle is at its negative peak.
        renderer.produce(&gpu, Duration::from_secs(1)).unwrap();
        let hits = |image, point| {
            renderer
                .image_quad_point(image, point)
                .unwrap()
                .into_iter()
                .all(|coordinate| (0.0..=1.0).contains(&coordinate))
        };
        assert!(hits(0, [24.0, 16.0]), "shaken centre should hit");
        assert!(!hits(0, unshaken), "old centre should miss");
        assert!(hits(1, [40.0, 24.0]), "perspective centre should still hit");
    }

    #[test]
    fn hit_geometry_revision_follows_layer_camera_and_shake() {
        let scene = Scene {
            width: 64,
            height: 64,
            clear_color: [0.0; 4],
            images: vec![SceneImage {
                pivot: [24.; 2],
                initially_visible: true,
                source: wlr_content::ImageSource::Texture(DecodedImage {
                    width: 1,
                    height: 1,
                    rgba: vec![255; 4],
                }),
                origin: [24.0, 24.0, 0.0],
                parallax_depth: [1.0, 0.0],
                perspective: false,
                size: [4.0; 2],
                scale: [1.0; 3],
                angles: [0.0; 3],
                color: [1.0; 4],
                blend_mode: BlendMode::Opaque,
                color_blend_mode: None,
                effects: vec![],
                puppet: None,
                mesh: None,
            }],
            draw_order: None,
            parallax: Some(wlr_content::CameraParallax {
                amount: 1.0,
                delay: 0.0,
                mouse_influence: 1.0,
            }),
            camera_zoom: wlr_content::CameraZoom::ONE,
            shake: None,
            bloom: None,
            particles: vec![],
            particle_atlases: vec![],
            sounds: vec![],
            property_animations: vec![],
            property_modules: vec![],
        };
        let gpu = Gpu::new(Gpu::instance(), None).expect("GPU required for scene production");
        let mut renderer =
            SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm).unwrap();
        let initial = renderer.hit_geometry_revision();
        assert_eq!(renderer.hit_geometry_revision(), initial);
        renderer.produce(&gpu, Duration::ZERO).unwrap();
        assert_eq!(renderer.hit_geometry_revision(), initial);

        let mut state = wlr_content::ImageLayerState {
            pivot: [0.; 2],
            origin: [28.0, 24.0, 0.0],
            size: [4.0; 2],
            scale: [1.0; 3],
            angles: [0.0; 3],
            color: [1.0; 4],
            visible: true,
        };
        renderer.set_image_layer(&gpu, 0, &state).unwrap();
        let placed = renderer.hit_geometry_revision();
        assert_ne!(placed, initial);
        state.color = [0.5; 4];
        renderer.set_image_layer(&gpu, 0, &state).unwrap();
        assert_eq!(renderer.hit_geometry_revision(), placed);

        renderer.advance_camera(Duration::ZERO).unwrap();
        assert_eq!(renderer.hit_geometry_revision(), placed);
        renderer
            .set_camera_sample(Some([0.75, 0.5]), [64, 64])
            .unwrap();
        let time = Duration::from_secs(1);
        renderer.advance_camera(time).unwrap();
        let parallax = renderer.hit_geometry_revision();
        assert_ne!(parallax, placed);
        renderer.reset_camera(time).unwrap();
        let neutral = renderer.hit_geometry_revision();
        assert_ne!(neutral, parallax);

        let placement = Placement::new(Fit::Contain, Placement::CENTER).unwrap();
        renderer.set_placement(placement);
        let output = renderer.hit_geometry_revision();
        assert_ne!(output, neutral);
        renderer.set_placement(placement);
        assert_eq!(renderer.hit_geometry_revision(), output);

        renderer.produce(&gpu, time).unwrap();
        assert_eq!(renderer.hit_geometry_revision(), output);
        renderer.shake = Some(
            camera_shake::Shake::new(wlr_content::CameraShake {
                amplitude: 8.0,
                roughness: 0.0,
                speed: 1.0,
            })
            .unwrap(),
        );
        renderer.produce(&gpu, time).unwrap();
        let shaken = renderer.hit_geometry_revision();
        assert_ne!(shaken, output);
        renderer
            .produce(&gpu, time + Duration::from_secs(4))
            .unwrap();
        assert_eq!(renderer.hit_geometry_revision(), shaken);
    }

    #[test]
    fn only_zero_alpha_direct_blends_are_identity_composites() {
        use LiveSource::{AuthoredBase, ChainSource, Composite, FixedPlacement, Replaceable};

        let direct = 0.0;
        let cases = [
            ("alpha blend", 0.0, 1, None, direct, Composite, true),
            ("additive", 0.0, 2, None, direct, Composite, true),
            ("negative zero", -0.0, 1, None, direct, Composite, true),
            ("small alpha", 0.0001, 1, None, direct, Composite, false),
            ("NaN", f32::NAN, 2, None, direct, Composite, false),
            ("replacement", 0.0, 0, None, direct, Composite, false),
            ("multiply pipeline", 0.0, 3, None, direct, Composite, false),
            ("prefix read", 0.0, 1, Some(0), direct, Composite, false),
            (
                "color blend mode",
                0.0,
                1,
                None,
                Params::COLOR_BLEND_COMPOSITE,
                Composite,
                false,
            ),
            ("other shader mode", 0.0, 1, None, 1.0, Composite, false),
            ("authored base", 0.0, 1, None, direct, AuthoredBase, false),
            (
                "fixed placement",
                0.0,
                2,
                None,
                direct,
                FixedPlacement {
                    origin: [0.; 3],
                    extent: [1.; 2],
                    angle: 0.,
                },
                false,
            ),
            (
                "replaceable texture",
                0.0,
                1,
                None,
                direct,
                Replaceable { target: 0 },
                true,
            ),
            (
                "effect chain source",
                0.0,
                2,
                None,
                direct,
                ChainSource {
                    target: 0,
                    normalize: None,
                },
                true,
            ),
        ];
        for (name, alpha, blend, blend_prefix, mode, live, expected) in cases {
            let mut params = Params::default();
            params.v[0][0] = mode;
            params.v[9] = [1., 1., 1., alpha];
            assert_eq!(
                composite_is_identity(&params, blend, blend_prefix, &live),
                expected,
                "{name}"
            );
        }
    }

    #[test]
    fn device_loss_flag_blocks_gpu_operations() {
        let device_lost = AtomicBool::new(false);
        assert!(check_device_loss(&device_lost).is_ok());

        device_lost.store(true, Ordering::Relaxed);
        assert!(matches!(
            check_device_loss(&device_lost),
            Err(RenderError::Initialization(message)) if message.starts_with("GPU device lost:")
        ));
    }

    /// Linux keeps exactly the Vulkan-only instance it had before backends
    /// became per-OS; `Gpu::adapter_at_pci` enumerates the same set.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_renders_on_vulkan_only() {
        assert_eq!(Gpu::BACKENDS, wgpu::Backends::VULKAN);
    }

    #[test]
    fn layer_model_matrix_columns_carry_scale_rotation_and_origin() {
        let matrix = layer_model_matrix([10., 20., 3.], [2., 3., 4.], std::f32::consts::FRAC_PI_2);
        let column = |i: usize| &matrix[i * 4..i * 4 + 4];
        // The shader reads the layer scale as the lengths of columns 0 and 1.
        let length = |c: &[f32]| (c[0] * c[0] + c[1] * c[1]).sqrt();
        assert!((length(column(0)) - 2.).abs() < 1e-6);
        assert!((length(column(1)) - 3.).abs() < 1e-6);
        // Rz(90°): local X maps to scene Y, local Y to scene −X.
        assert!(column(0)[0].abs() < 1e-6 && (column(0)[1] - 2.).abs() < 1e-6);
        assert!((column(1)[0] + 3.).abs() < 1e-6 && column(1)[1].abs() < 1e-6);
        assert_eq!(column(2), [0., 0., 4., 0.]);
        assert_eq!(column(3), [10., 20., 3., 1.]);
        assert_eq!(
            layer_model_matrix([0.; 3], [1.; 3], 0.),
            [
                1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1.
            ]
        );
    }

    fn centred(depth: [f32; 2]) -> ParallaxLayer {
        ParallaxLayer {
            depth,
            from_centre: [0.; 2],
        }
    }

    #[test]
    fn camera_candidate_validates_all_layers_before_committing_time_or_origins() {
        let state = CameraState::new(CameraConfig::new(64., 0., 64.).unwrap());
        let state = state.advanced(Duration::ZERO, None).unwrap();
        let sample = Some(SceneUv::new([1., 1.]).unwrap());
        assert!(
            camera_candidate(
                &state,
                Duration::from_secs(1),
                sample,
                16_384,
                [
                    ([10., 20.], centred([0.; 2])),
                    ([10., 20.], centred([64.; 2]))
                ]
                .into_iter()
            )
            .is_err(),
            "a later layer must reject the entire proposal"
        );
        assert_eq!(state.offset().components(), [0.; 2]);
        let valid = camera_candidate(
            &state,
            Duration::from_secs(1),
            sample,
            200,
            std::iter::once(([10., 20.], centred([1., 0.]))),
        )
        .unwrap();
        assert_eq!(valid.offset().components(), [2048., -2048.]);
        assert_eq!(state.offset().components(), [0.; 2]);
        assert_eq!(
            camera_origin(valid.offset(), 200, [10., 20.], centred([0.; 2])).unwrap(),
            [10., 20.]
        );
        assert!(camera_origin(valid.offset(), 200, [1.0e8, 20.], centred([1., 0.])).is_err());
        let opposite_base = [-50_000_000., 0.];
        let cancellation_sample = Some(SceneUv::new([1., 0.5]).unwrap());
        let unbounded = state
            .advanced(Duration::from_secs(1), cancellation_sample)
            .unwrap();
        let delta = unbounded
            .offset()
            .origin_delta(16_384, [0.; 2], [4., 0.])
            .unwrap();
        assert_eq!(delta, [134_217_728., 0.]);
        assert!((f64::from(opposite_base[0]) + f64::from(delta[0])).abs() < 1.0e8);
        assert!(
            matches!(
                camera_candidate(&state, Duration::from_secs(1), cancellation_sample, 16_384,
                    std::iter::once((opposite_base, centred([4., 0.])))),
                Err(RenderError::Input(reason)) if reason == "camera origin delta outside finite scene range"
            ),
            "an opposite base must not hide an oversized independent camera delta"
        );
        assert_eq!(state.offset().components(), [0.; 2]);
    }

    #[test]
    fn committed_camera_origin_is_world_axis_translation_from_the_retained_base() {
        let state = CameraState::new(CameraConfig::new(0.2, std::f64::consts::LN_2, 0.5).unwrap());
        let sample = Some(map_surface_uv([0.75, 0.25], [2., 1.]).unwrap());
        let state = state.advanced(Duration::ZERO, sample).unwrap();
        let proposed = camera_candidate(
            &state,
            Duration::from_secs(1),
            sample,
            200,
            std::iter::once(([10., 20.], centred([1., 2.]))),
        )
        .unwrap();
        let translated =
            camera_origin(proposed.offset(), 200, [10., 20.], centred([1., 2.])).unwrap();
        assert!((translated[0] - 11.25).abs() < 1e-6);
        assert!((translated[1] - 25.).abs() < 1e-6);
        // Composite reads use the same immutable base, independent of layer angle
        // and how often a committed frame is rendered/captured.
        for _ in 0..3 {
            assert_eq!(
                camera_origin(proposed.offset(), 200, [10., 20.], centred([1., 2.])).unwrap(),
                translated
            );
        }
    }
    use wlr_content::{Godrays, SceneImage};
    fn property_scene(enabled: bool) -> Scene {
        let module = wlr_content::PropertyModule::tint_color(
            wlr_content::PropertyIdentity {
                object_index: 4,
                effect_index: 2,
                pass_index: 0,
            },
            Vec3Target::TintColor {
                image: 0,
                effect: 0,
            },
            "export function update(v) { return v; }".into(),
            [0.2, 0.4, 0.6],
        )
        .unwrap();
        let slot = module.slot;
        Scene {
            draw_order: None,
            parallax: None,
            camera_zoom: wlr_content::CameraZoom::ONE,
            shake: None,
            width: 1,
            height: 1,
            clear_color: [0.0; 4],
            particles: vec![],
            particle_atlases: Vec::new(),
            sounds: vec![],
            property_animations: Vec::new(),
            property_modules: vec![module],
            bloom: None,
            images: vec![SceneImage {
                pivot: [0.; 2],
                initially_visible: true,
                parallax_depth: [0.; 2],
                perspective: false,
                source: wlr_content::ImageSource::Texture(DecodedImage {
                    width: 1,
                    height: 1,
                    rgba: vec![255; 4],
                }),
                origin: [0.5, 0.5, 0.0],
                size: [1.0; 2],
                scale: [1.0; 3],
                angles: [0.0; 3],
                color: [1.0; 4],
                blend_mode: BlendMode::Opaque,
                color_blend_mode: None,
                effects: vec![ImageEffect::Tint(wlr_content::Tint {
                    mask: None,
                    alpha: 0.3,
                    color: [0.2, 0.4, 0.6],
                    slot: Some(slot),
                    enabled,
                    blend_mode: 0,
                })],
                puppet: None,
                mesh: None,
            }],
        }
    }
    #[test]
    fn scene_output_rejects_srgb_with_and_without_bloom() {
        let mut scene = property_scene(false);
        for bloom in [
            None,
            Some(wlr_content::BloomSettings {
                strength: 1.0,
                threshold: 0.5,
            }),
        ] {
            scene.bloom = bloom;
            for format in [
                wgpu::TextureFormat::Rgba8UnormSrgb,
                wgpu::TextureFormat::Bgra8UnormSrgb,
            ] {
                assert!(capture_is_bgra(format).is_err());
                assert!(bloom_reservation(&scene, format, false).is_err());
            }
            assert!(!capture_is_bgra(wgpu::TextureFormat::Rgba8Unorm).unwrap());
            assert!(capture_is_bgra(wgpu::TextureFormat::Bgra8Unorm).unwrap());
        }
    }

    #[test]
    fn bloom_composition_admission_reserves_completed_scene_and_keeps_disabled_path() {
        let mut scene = property_scene(false);
        scene.width = 16;
        scene.height = 8;
        assert_eq!(
            bloom_reservation(&scene, wgpu::TextureFormat::Bgra8Unorm, false).unwrap(),
            (wgpu::TextureFormat::Bgra8Unorm, 0)
        );
        scene.bloom = Some(wlr_content::BloomSettings {
            strength: 5.0,
            threshold: 0.88,
        });
        // Two16x8 full targets, one4x2 quarter target, two2x1 eighth targets,
        // plus two16-byte buffers: all resources, not just the downsample chain.
        assert_eq!(
            bloom_reservation(&scene, wgpu::TextureFormat::Bgra8Unorm, false).unwrap(),
            (wgpu::TextureFormat::Rgba8Unorm, 1104)
        );
        assert_eq!(
            bloom_reservation(&scene, wgpu::TextureFormat::Bgra8Unorm, true).unwrap(),
            (wgpu::TextureFormat::Rgba8Unorm, 592)
        );
        assert!(bloom_reservation(&scene, wgpu::TextureFormat::Rgba16Float, false).is_err());
        scene.bloom.as_mut().unwrap().strength = f32::NAN;
        assert!(bloom_reservation(&scene, wgpu::TextureFormat::Rgba8Unorm, false).is_err());
    }

    #[test]
    fn property_slots_validate_actual_targets_including_disabled_tint() {
        for enabled in [false, true] {
            let mut scene = property_scene(enabled);
            let slot = scene.property_modules[0].slot;
            let bindings = prepare_vec3_bindings(&scene).unwrap();
            assert_eq!(bindings[&slot].value, [0.2, 0.4, 0.6]);
            assert!(
                bindings[&slot].pass.is_none(),
                "pass assignment follows validation"
            );
            scene.images[0]
                .effects
                .push(ImageEffect::Tint(wlr_content::Tint {
                    mask: None,
                    alpha: 1.0,
                    color: [0.2, 0.4, 0.6],
                    slot: Some(slot),
                    enabled,
                    blend_mode: 0,
                }));
            assert!(
                prepare_vec3_bindings(&scene).is_err(),
                "one slot cannot alias another effect"
            );
        }
        let mut scene = property_scene(false);
        scene.property_modules[0].target = Vec3Target::TintColor {
            image: 1,
            effect: 0,
        };
        assert!(prepare_vec3_bindings(&scene).is_err());
        let mut scene = property_scene(true);
        scene.property_modules.clear();
        assert!(prepare_vec3_bindings(&scene).is_err(), "orphan tint slot");
        let mut scene = property_scene(true);
        scene.property_modules[0].initial_vec3 = [f32::NAN, 0.0, 0.0];
        assert!(prepare_vec3_bindings(&scene).is_err());
    }

    #[test]
    fn capture_rejects_wide_float_and_integer_formats() {
        for format in [
            wgpu::TextureFormat::Rgba16Float,
            wgpu::TextureFormat::Rgba32Float,
            wgpu::TextureFormat::Rgba8Uint,
            wgpu::TextureFormat::Rgb10a2Unorm,
        ] {
            assert!(
                capture_is_bgra(format).is_err(),
                "unsupported format {format:?}"
            );
        }
    }

    #[test]
    fn color_blend_reserves_one_prefix_only_when_a_layer_copies_it() {
        let mut scene = property_scene(false);
        let size = [3840, 2160];
        [scene.width, scene.height] = size;
        scene.clear_color[3] = 1.;
        let prefix_bytes = 33_177_600;
        let multiply = &mut scene.images[0];
        multiply.color_blend_mode = Some(2);
        let quad_path = color_blend_path(multiply);
        assert_eq!(quad_path, Some(ColorBlendPath::HardwareMultiply));
        assert_eq!(
            blend_prefix_reservation(size, &[quad_path]).unwrap(),
            0,
            "a quad Multiply must fit without a scene-sized copy"
        );

        multiply.mesh = Some(wlr_content::ImageMesh {
            local: vec![[-0.5, -0.5], [0.5, -0.5], [0., 0.5]],
            uv: vec![[0., 1.], [1., 1.], [0.5, 0.]],
            indices: vec![0, 1, 2],
        });
        let mesh_path = color_blend_path(multiply);
        assert_eq!(mesh_path, Some(ColorBlendPath::PrefixCopy(2)));
        assert_eq!(
            blend_prefix_reservation(size, &[mesh_path]).unwrap(),
            prefix_bytes
        );

        let mut overlay_scene = property_scene(false);
        let overlay = &mut overlay_scene.images[0];
        overlay.color_blend_mode = Some(11);
        let overlay_path = color_blend_path(overlay);
        assert_eq!(overlay_path, Some(ColorBlendPath::PrefixCopy(11)));
        for paths in [
            &[overlay_path][..],
            &[quad_path, overlay_path],
            &[mesh_path, overlay_path],
        ] {
            assert_eq!(blend_prefix_reservation(size, paths).unwrap(), prefix_bytes);
        }
    }

    #[test]
    #[ignore = "requires Vulkan hardware; compares both Multiply compositing paths"]
    fn multiply_quad_matches_a_copied_prefix_and_saves_its_target() {
        const MULTIPLY_WIDTH: u32 = 4;
        let gpu = Gpu::new(Gpu::instance(), None).expect("explicit Vulkan gate");
        let format = wgpu::TextureFormat::Rgba8Unorm;
        let mut scene = property_scene(false);
        let size = [8, 4];
        [scene.width, scene.height] = size;
        scene.clear_color = [0.25, 0.5, 0.75, 1.];
        scene.property_modules.clear();
        let multiply = &mut scene.images[0];
        multiply.effects.clear();
        multiply.color_blend_mode = Some(2);
        multiply.origin = [MULTIPLY_WIDTH as f32 * 0.5, 2., 0.];
        multiply.size = [MULTIPLY_WIDTH as f32, 4.];
        multiply.color = [0.7, 0.9, 0.4, 0.6];
        multiply.source = wlr_content::ImageSource::Texture(DecodedImage {
            width: 4,
            height: 1,
            rgba: vec![
                190, 10, 96, 0, 42, 211, 57, 127, 15, 93, 233, 223, 201, 81, 4, 64,
            ],
        });
        scene.images.insert(
            0,
            SceneImage {
                pivot: [0.; 2],
                initially_visible: true,
                source: wlr_content::ImageSource::Texture(DecodedImage {
                    width: 1,
                    height: 1,
                    rgba: vec![214, 60, 180, 255],
                }),
                origin: [4., 2., 0.],
                size: [4., 4.],
                scale: [1.; 3],
                angles: [0.; 3],
                color: [1.; 4],
                blend_mode: BlendMode::Opaque,
                color_blend_mode: None,
                effects: vec![],
                parallax_depth: [0.; 2],
                perspective: false,
                puppet: None,
                mesh: None,
            },
        );

        let mut hardware = SceneRenderer::new(&gpu, &scene, format).unwrap();
        let mut copied = preparation::checked(&gpu, "scene", || {
            SceneRenderer::prepare(&gpu, &scene, format, 0, true)
        })
        .unwrap();
        assert_eq!(
            copied.prepared_gpu_bytes(),
            hardware.prepared_gpu_bytes() + u64::from(size[0]) * u64::from(size[1]) * 4
        );

        let actual = hardware.capture(&gpu, size, Duration::ZERO, 0).unwrap();
        let expected = copied.capture(&gpu, size, Duration::ZERO, 0).unwrap();
        scene.images.truncate(1);
        let background = SceneRenderer::new(&gpu, &scene, format)
            .unwrap()
            .capture(&gpu, size, Duration::ZERO, 0)
            .unwrap();

        let expected_len = (size[0] * size[1] * 4) as usize;
        assert_eq!(actual.len(), expected_len);
        assert_eq!(expected.len(), expected_len);
        assert_eq!(background.len(), expected_len);
        for (pixel, ((actual, expected), background)) in actual
            .as_chunks::<4>()
            .0
            .iter()
            .zip(expected.as_chunks::<4>().0.iter())
            .zip(background.as_chunks::<4>().0.iter())
            .enumerate()
        {
            if pixel % size[0] as usize >= MULTIPLY_WIDTH as usize {
                assert_eq!(
                    actual, background,
                    "pixel {pixel} outside the Multiply quad"
                );
                continue;
            }
            for channel in 0..3 {
                assert!(
                    actual[channel].abs_diff(expected[channel]) <= 1,
                    "pixel {pixel}, channel {channel}: hardware {actual:?}, copied {expected:?}"
                );
            }
            assert_eq!(actual[3], expected[3], "pixel {pixel} alpha");
            assert_eq!(actual[3], 255, "pixel {pixel} preserves the opaque clear");
        }
        assert_eq!(hardware.production_statistics().unwrap().history_copies, 0);
        assert_eq!(copied.production_statistics().unwrap().history_copies, 1);
    }

    #[test]
    #[ignore = "requires Vulkan hardware; live color blend canvas gate"]
    fn growing_a_color_blended_canvas_keeps_its_scene_prefix() {
        let gpu = Gpu::new(Gpu::instance(), None).expect("explicit Vulkan gate");
        let format = wgpu::TextureFormat::Rgba8Unorm;
        for (mode, copies) in [(11, 1), (2, 0)] {
            let mut scene = property_scene(false);
            scene.clear_color = [0.25, 0.5, 0.75, 1.];
            scene.images[0].color_blend_mode = Some(mode);
            let mut renderer = SceneRenderer::new(&gpu, &scene, format).unwrap();

            let canvas = &mut scene.images[0];
            canvas.source = wlr_content::ImageSource::Texture(DecodedImage {
                width: 3,
                height: 1,
                rgba: [64, 128, 192, 255].repeat(3),
            });
            canvas.size = [3., 1.];
            let state = wlr_content::ImageLayerState {
                pivot: canvas.pivot,
                origin: canvas.origin,
                size: canvas.size,
                scale: canvas.scale,
                angles: canvas.angles,
                color: canvas.color,
                visible: true,
            };
            renderer.grow_text_canvas(&gpu, 0, canvas, &state).unwrap();

            let mut fresh = SceneRenderer::new(&gpu, &scene, format).unwrap();
            let expected = fresh.capture(&gpu, [1, 1], Duration::ZERO, 0).unwrap();
            assert_eq!(
                renderer.capture(&gpu, [1, 1], Duration::ZERO, 0).unwrap(),
                expected,
                "mode {mode}"
            );
            assert_eq!(
                renderer.production_statistics().unwrap().history_copies,
                copies,
                "mode {mode}"
            );
            assert_eq!(renderer.prepared_gpu_bytes(), fresh.prepared_gpu_bytes());
        }
    }

    #[test]
    #[ignore = "requires Vulkan hardware; same-format scene capture gate"]
    fn scene_capture_preserves_rgba_channels_and_alpha_for_bgra_pipeline() {
        let gpu = Gpu::new(Gpu::instance(), None).expect("explicit Vulkan gate");
        let expected = vec![17, 83, 201, 61, 231, 47, 109, 193];
        let scene = Scene {
            draw_order: None,
            parallax: None,
            camera_zoom: wlr_content::CameraZoom::ONE,
            shake: None,
            width: 2,
            height: 1,
            clear_color: [0.; 4],
            particles: vec![],
            particle_atlases: Vec::new(),
            sounds: vec![],
            property_animations: Vec::new(),
            property_modules: Vec::new(),
            bloom: None,
            images: vec![SceneImage {
                pivot: [0.; 2],
                initially_visible: true,
                parallax_depth: [0.; 2],
                perspective: false,
                source: wlr_content::ImageSource::Texture(DecodedImage {
                    width: 2,
                    height: 1,
                    rgba: expected.clone(),
                }),
                origin: [1., 0.5, 0.],
                size: [2., 1.],
                scale: [1.; 3],
                angles: [0.; 3],
                color: [1.; 4],
                blend_mode: BlendMode::Opaque,
                color_blend_mode: None,
                effects: vec![],
                puppet: None,
                mesh: None,
            }],
        };
        for format in [
            wgpu::TextureFormat::Rgba8Unorm,
            wgpu::TextureFormat::Bgra8Unorm,
        ] {
            let mut renderer = SceneRenderer::new(&gpu, &scene, format).expect("capture scene");
            let captured = renderer
                .capture(&gpu, [2, 1], Duration::ZERO, 0)
                .expect("same-format capture");
            assert_eq!(
                captured, expected,
                "channel and alpha preservation for {format:?}"
            );
        }
    }

    #[test]
    #[ignore = "requires Vulkan hardware; isolated image fidelity gate"]
    fn gaussian_impulse_matches_authored_fractional_kernel() {
        let gpu = Gpu::new(Gpu::instance(), None).expect("explicit Vulkan gate");
        // Independently evaluated bilinear convolution of the authored 13-tap
        // impulse: each table contains values at integer distances 0..6.
        // In UNORM, sub-LSB tails cannot be distinguished from zero.
        for (scale, response) in [
            (0.68, [69_u8, 47, 32, 11, 3, 0, 0]),
            (1.0, [44_u8, 40, 30, 19, 10, 4, 2]),
        ] {
            let scene = Scene {
                draw_order: None,
                parallax: None,
                camera_zoom: wlr_content::CameraZoom::ONE,
                shake: None,
                width: 26,
                height: 26,
                clear_color: [0.; 4],
                particles: vec![],
                particle_atlases: Vec::new(),
                sounds: vec![],
                property_animations: Vec::new(),
                property_modules: Vec::new(),
                bloom: None,
                images: vec![SceneImage {
                    pivot: [0.; 2],
                    initially_visible: true,
                    parallax_depth: [0.; 2],
                    perspective: false,
                    source: wlr_content::ImageSource::Texture(DecodedImage {
                        width: 26,
                        height: 26,
                        rgba: vec![0; 26 * 26 * 4],
                    }),
                    origin: [13., 13., 0.],
                    size: [26., 26.],
                    scale: [1.; 3],
                    angles: [0.; 3],
                    color: [1.; 4],
                    blend_mode: BlendMode::Opaque,
                    color_blend_mode: None,
                    effects: vec![ImageEffect::Godrays(Godrays {
                        mask: None,
                        direction: None,
                        noise: DecodedImage {
                            width: 1,
                            height: 1,
                            rgba: vec![255; 4],
                        }
                        .into(),
                        noise_amount: 0.,
                        noise_scale: 1.,
                        noise_smoothness: 0.1,
                        noise_speed: 0.,
                        threshold: 0.,
                        center: [0.5; 2],
                        color: [1.; 3],
                        intensity: 1.,
                        length: 0.5,
                        blur_scale: [scale; 2],
                        samples: 30,
                        kernel: 0,
                        blend_mode: 7,
                    })],
                    puppet: None,
                    mesh: None,
                }],
            };
            let renderer = SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm)
                .expect("impulse scene");
            // Run each blur independently on a 13x13 single-white-texel impulse.
            // The authored 13-tap sum gives center .171834 at scale1; at .68
            // the adjacent samples contribute 2 * .156756 * (1-.68).
            for pass_index in [2, 3] {
                let PreparedPass::Native(pass) = &renderer.images[0].passes[pass_index] else {
                    panic!("godrays blur must remain a native pass");
                };
                let input_index = if pass_index == 2 { 3 } else { 4 };
                let mut pixels = vec![0; 13 * 13 * 4];
                pixels[(6 * 13 + 6) * 4..(6 * 13 + 6) * 4 + 4].fill(255);
                gpu.queue.write_texture(
                    wgpu::TexelCopyTextureInfo {
                        texture: &renderer.targets[input_index].texture,
                        mip_level: 0,
                        origin: wgpu::Origin3d::ZERO,
                        aspect: wgpu::TextureAspect::All,
                    },
                    &pixels,
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(13 * 4),
                        rows_per_image: Some(13),
                    },
                    wgpu::Extent3d {
                        width: 13,
                        height: 13,
                        depth_or_array_layers: 1,
                    },
                );
                let mut encoder = gpu.device.create_command_encoder(&Default::default());
                {
                    let mut rp = begin_pass(
                        &mut encoder,
                        &renderer.targets[pass.output].view,
                        wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                    );
                    rp.set_pipeline(renderer.effect_pipeline.get());
                    rp.set_bind_group(0, &pass.bind, &[]);
                    rp.draw(0..6, 0..1);
                }
                gpu.queue.submit([encoder.finish()]);
                let rgba = readback(&gpu, &renderer.targets[pass.output], [13, 13])
                    .expect("impulse readback");
                assert_eq!(rgba.len(), 13 * 13 * 4);
                for y in 0_usize..13 {
                    for x in 0_usize..13 {
                        let (along, across) = if pass_index == 2 { (x, y) } else { (y, x) };
                        let expected = if across == 6 {
                            response[along.abs_diff(6)]
                        } else {
                            0
                        };
                        for channel in 0..4 {
                            let actual = rgba[(y * 13 + x) * 4 + channel];
                            assert!(
                                u8::abs_diff(actual, expected) <= 1,
                                "scale {scale}, pass {pass_index}, pixel({x},{y}) channel {channel}: {actual} expected {expected}"
                            );
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod audio_tests {
    use super::{pulse_response, replace_audio_spectrum};
    #[test]
    fn only_effective_audio_response_changes_are_visual_changes() {
        let frequency = [1., 0., 0., 1.];
        let response = [0.5, 1., 1., 0.];
        let mut held = [[0.; 16]; 2];
        let mut sample = held;
        sample[0][0] = 0.25;
        sample[1][0] = 10.;
        sample[0][15] = 10.;
        assert!(
            !replace_audio_spectrum(&mut held, sample, [(frequency, response)].into_iter())
                .unwrap()
        );
        sample[0][0] = 0.75;
        assert!(
            replace_audio_spectrum(&mut held, sample, [(frequency, response)].into_iter()).unwrap()
        );
        assert_eq!(pulse_response(&held, frequency, response), 0.5);
        assert!(
            !replace_audio_spectrum(&mut held, sample, [(frequency, response)].into_iter())
                .unwrap()
        );
        sample[0][0] = 1.;
        assert!(
            replace_audio_spectrum(&mut held, sample, [(frequency, response)].into_iter()).unwrap()
        );
        sample[0][0] = 2.;
        assert!(
            !replace_audio_spectrum(&mut held, sample, [(frequency, response)].into_iter())
                .unwrap()
        );
        // A second pass selects the otherwise unused right band.
        sample[1][1] = 0.75;
        assert!(
            replace_audio_spectrum(
                &mut held,
                sample,
                [(frequency, response), ([2., 1., 1., 1.], response)].into_iter()
            )
            .unwrap()
        );
    }

    #[test]
    fn audio_response_replacement_is_atomic_and_silence_keeps_zero_exponent_amount() {
        let frequency = [1., 0., 0., 0.];
        let response = [0.5, 1., 1.5, 0.];
        let mut held = [[0.; 16]; 2];
        assert_eq!(pulse_response(&held, frequency, response), 1.5);
        let mut sample = held;
        sample[0][0] = 0.75;
        assert!(
            !replace_audio_spectrum(&mut held, sample, [(frequency, response)].into_iter())
                .unwrap()
        );
        for invalid in [f32::NAN, f32::INFINITY, -0.1] {
            let before = held;
            sample[1][15] = invalid;
            assert!(
                replace_audio_spectrum(&mut held, sample, [(frequency, response)].into_iter())
                    .is_err()
            );
            assert_eq!(
                held, before,
                "invalid amplitudes never partially replace stereo"
            );
        }
    }

    #[test]
    fn authored_response_preserves_channels_band_range_bounds_and_exponent() {
        let mut spectrum = [[0.; 16]; 2];
        spectrum[0][0] = 1.;
        spectrum[1][1] = 1.;
        let response = [0., 1., 1.5, 9.];
        assert_eq!(pulse_response(&spectrum, [1., 0., 0., 1.], response), 1.5);
        assert_eq!(pulse_response(&spectrum, [2., 0., 0., 1.], response), 0.);
        assert_eq!(pulse_response(&spectrum, [3., 0., 1., 1.], response), 0.75);
        assert_eq!(pulse_response(&spectrum, [3., 0., 1., 2.], response), 0.375);
        assert_eq!(
            pulse_response(&spectrum, [3., 0., 1., 1.], [0.5, 1., 1., 9.]),
            0.
        );
        assert_eq!(pulse_response(&spectrum, [1., 2., 15., 1.], response), 0.);
    }
}

#[cfg(test)]
pub mod scene_snapshot_tests;

#[cfg(test)]
mod render_graph_tests;

#[cfg(test)]
mod motionblur_tests;

#[cfg(test)]
mod native_uniform_tests;
