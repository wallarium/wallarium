//! Output seam: where a presenter acquires and presents its frame textures.
//!
//! Production has exactly one sink, the native [`GpuSurface`] on the
//! platform's opaque `NativeTarget`. The `bench` feature adds an offscreen ring driven by a synthetic
//! vblank display so the offscreen bench runs the real presenters and lanes,
//! not copies. An enum (not a trait object) keeps production monomorphic: with
//! the feature off every match has a single arm.
use std::error::Error;
use std::sync::Arc;
#[cfg(feature = "bench")]
use std::sync::Mutex;
use std::task::{Context, Poll, Waker};

use wgpu::wgc::present::ConfigureSurfaceError;
use wlr_platform::PresentOutcome;
use wlr_render::{Gpu, GpuQueue, GpuSurface, RenderError};

/// The native or synthetic target handed to a presenter factory.
pub(crate) enum OutputTarget {
    Native(Arc<wlr_platform::NativeTarget>),
    #[cfg(feature = "bench")]
    Sim(wlr_platform::sim::SimTarget),
}

impl OutputTarget {
    /// Whether the platform confirms a visual withdrawal on this target; the
    /// synthetic bench output never does.
    pub(crate) fn confirms_visual_withdrawal(&self) -> bool {
        match self {
            Self::Native(target) => target.confirms_visual_withdrawal(),
            #[cfg(feature = "bench")]
            Self::Sim(_) => false,
        }
    }

    /// Why surface-local pointer input cannot reach a presenter on this target
    /// (X11: click-through); the bench output has no pointer policy to degrade.
    pub(crate) fn pointer_input_unavailable(&self) -> Option<&'static str> {
        match self {
            Self::Native(target) => target.pointer_input_unavailable(),
            #[cfg(feature = "bench")]
            Self::Sim(_) => None,
        }
    }
}

/// Whether a presenter on this surface may claim `VisualFence::Fenced`: the
/// platform must confirm withdrawal on the target (Wayland, not X11) and the
/// adapter must present through Vulkan WSI, whose Wayland path attaches and
/// commits inside `vkQueuePresentKHR` (the no-late-attach guarantee).
pub(crate) fn visual_fence_capable(target_confirms: bool, adapter: &wgpu::Adapter) -> bool {
    fence_capable(target_confirms, adapter.get_info().backend)
}

fn fence_capable(target_confirms: bool, backend: wgpu::Backend) -> bool {
    target_confirms && backend == wgpu::Backend::Vulkan
}

impl From<Arc<wlr_platform::NativeTarget>> for OutputTarget {
    fn from(target: Arc<wlr_platform::NativeTarget>) -> Self {
        Self::Native(target)
    }
}

/// Owns the acquired image until it is presented. A Vulkan swapchain takes an image back
/// only through a present (wgpu drops an unpresented one without returning it), so a frame
/// given up after `acquire` leaves its image here for the next one.
pub(crate) struct OutputSink {
    /// Declared before the images' owner: it goes first.
    acquired: Option<SinkFrame>,
    images: SinkImages,
}

enum SinkImages {
    Surface(GpuSurface),
    #[cfg(feature = "bench")]
    Offscreen(OffscreenRing),
}

enum SinkFrame {
    Surface(wgpu::SurfaceTexture),
    #[cfg(feature = "bench")]
    Offscreen(OffscreenFrame),
}

/// Acquisition result in `wgpu::CurrentSurfaceTexture` terms.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Acquisition {
    /// The sink holds an image to draw into: [`OutputSink::texture`].
    Ready,
    Timeout,
    Occluded,
    Lost,
    Outdated,
    Failed(String),
}

/// Configuration outcome and the state of an attached presenter's surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SurfaceState {
    Configured,
    Lost,
}

impl SurfaceState {
    /// A new presenter needs a usable surface before it can be attached.
    pub(crate) fn require_configured(self) -> Result<(), RenderError> {
        match self {
            Self::Configured => Ok(()),
            Self::Lost => Err(RenderError::Initialization(
                "surface configure: Invalid surface".into(),
            )),
        }
    }

    /// Remembers a surface loss until the presenter is replaced.
    pub(crate) fn reconfigure(
        &mut self,
        configure: impl FnOnce() -> Result<Self, RenderError>,
    ) -> Result<Self, RenderError> {
        if *self == Self::Configured {
            *self = configure()?;
        }
        Ok(*self)
    }

    pub(crate) fn loss_outcome(self) -> Option<PresentOutcome> {
        (self == Self::Lost).then_some(PresentOutcome::SurfaceLost)
    }
}

impl OutputSink {
    /// Creates the sink for `target`, presented by `gpu`.
    pub(crate) fn create(gpu: &Gpu, target: OutputTarget) -> Result<Self, RenderError> {
        let images = match target {
            OutputTarget::Native(target) => SinkImages::Surface(gpu.create_surface(target)?),
            #[cfg(feature = "bench")]
            OutputTarget::Sim(target) => SinkImages::Offscreen(OffscreenRing::new(target.0)),
        };
        Ok(Self {
            acquired: None,
            images,
        })
    }

    /// Surface capabilities; the offscreen ring offers the encoded UNORM formats
    /// with FIFO/opaque render-attachment support.
    pub(crate) fn capabilities(&self, adapter: &wgpu::Adapter) -> wgpu::SurfaceCapabilities {
        match &self.images {
            SinkImages::Surface(surface) => surface.capabilities(adapter),
            #[cfg(feature = "bench")]
            SinkImages::Offscreen(_) => wgpu::SurfaceCapabilities {
                formats: vec![
                    wgpu::TextureFormat::Bgra8Unorm,
                    wgpu::TextureFormat::Rgba8Unorm,
                ],
                format_capabilities: Vec::new(),
                present_modes: vec![wgpu::PresentMode::Fifo],
                alpha_modes: vec![wgpu::CompositeAlphaMode::Opaque],
                usages: wgpu::TextureUsages::RENDER_ATTACHMENT,
            },
        }
    }

    /// The frame this sink presented last; only the offscreen ring keeps it.
    #[cfg(all(test, feature = "bench"))]
    pub(crate) fn presented(&self) -> Option<wgpu::Texture> {
        match &self.images {
            SinkImages::Surface(_) => None,
            SinkImages::Offscreen(ring) => ring.presented(),
        }
    }

    /// Configures the sink with new images; the one acquired from the old ones goes.
    ///
    /// # Errors
    /// Returns device loss and configuration errors other than surface loss.
    pub(crate) fn configure(
        &mut self,
        gpu: &Gpu,
        config: &wgpu::SurfaceConfiguration,
    ) -> Result<SurfaceState, RenderError> {
        gpu.ensure_device_available()?;
        self.acquired = None;
        let state = match &self.images {
            SinkImages::Surface(surface) => {
                checked_surface_configure(surface.device(), || surface.configure(config))?
            }
            #[cfg(feature = "bench")]
            SinkImages::Offscreen(ring) => {
                ring.configure(&gpu.device, config);
                SurfaceState::Configured
            }
        };
        // wgpu reports device loss via its callback, outside the error scopes.
        gpu.ensure_device_available()?;
        Ok(state)
    }

    /// Blocks like `get_current_texture` until an image is available or fails. The image of
    /// a frame that was given up is available at once.
    pub(crate) fn acquire(&mut self, gpu: &Gpu) -> Result<Acquisition, RenderError> {
        gpu.ensure_device_available()?;
        if self.acquired.is_some() {
            return Ok(Acquisition::Ready);
        }
        let frame = match &self.images {
            SinkImages::Surface(surface) => match surface.acquire() {
                wgpu::CurrentSurfaceTexture::Success(frame)
                | wgpu::CurrentSurfaceTexture::Suboptimal(frame) => SinkFrame::Surface(frame),
                wgpu::CurrentSurfaceTexture::Timeout => return Ok(Acquisition::Timeout),
                wgpu::CurrentSurfaceTexture::Occluded => return Ok(Acquisition::Occluded),
                wgpu::CurrentSurfaceTexture::Lost => return Ok(Acquisition::Lost),
                wgpu::CurrentSurfaceTexture::Outdated => return Ok(Acquisition::Outdated),
                error => {
                    // The callback can fire inside get_current_texture.
                    gpu.ensure_device_available()?;
                    return Ok(Acquisition::Failed(format!("{error:?}")));
                }
            },
            #[cfg(feature = "bench")]
            SinkImages::Offscreen(ring) => match ring.acquire() {
                Ok(frame) => SinkFrame::Offscreen(frame),
                Err(refused) => return Ok(refused),
            },
        };
        self.acquired = Some(frame);
        Ok(Acquisition::Ready)
    }

    /// The acquired image.
    ///
    /// # Panics
    /// Without one: the caller draws only after [`Acquisition::Ready`].
    pub(crate) fn texture(&self) -> &wgpu::Texture {
        match self.acquired.as_ref().expect("no image was acquired") {
            SinkFrame::Surface(frame) => &frame.texture,
            #[cfg(feature = "bench")]
            SinkFrame::Offscreen(frame) => &frame.texture,
        }
    }

    /// Presents the acquired image, whose content was produced at `produced_at` (recorded
    /// by the synthetic display only).
    ///
    /// # Panics
    /// Without an acquired image.
    pub(crate) fn present(&mut self, queue: &GpuQueue, produced_at: std::time::Instant) {
        #[cfg(not(feature = "bench"))]
        let _ = produced_at;
        match self.acquired.take().expect("no image was acquired") {
            SinkFrame::Surface(frame) => queue.present(frame),
            #[cfg(feature = "bench")]
            SinkFrame::Offscreen(frame) => frame.present(produced_at),
        }
    }
}

fn checked_surface_configure(
    device: &wgpu::Device,
    configure: impl FnOnce(),
) -> Result<SurfaceState, RenderError> {
    let internal = device.push_error_scope(wgpu::ErrorFilter::Internal);
    let memory = device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
    let validation = device.push_error_scope(wgpu::ErrorFilter::Validation);
    configure();

    // Native wgpu 30.0.2 returns a ready future from pop(). Drain every
    // thread-local scope in reverse order before inspecting any result.
    let mut context = Context::from_waker(Waker::noop());
    let errors =
        [validation, memory, internal].map(|scope| std::pin::pin!(scope.pop()).poll(&mut context));
    let [
        Poll::Ready(validation_error),
        Poll::Ready(memory_error),
        Poll::Ready(internal_error),
    ] = errors
    else {
        return Err(RenderError::Initialization(
            "surface configure: native wgpu error scope did not resolve synchronously".into(),
        ));
    };

    match memory_error.or(internal_error).or(validation_error) {
        Some(error) => classify_surface_configure_error(&error),
        None => Ok(SurfaceState::Configured),
    }
}

fn classify_surface_configure_error(error: &wgpu::Error) -> Result<SurfaceState, RenderError> {
    if let wgpu::Error::Validation { source, .. } = error {
        // Native wgpu wraps the core error in a ContextError.
        let mut cause: &(dyn Error + 'static) = source.as_ref();
        loop {
            if let Some(ConfigureSurfaceError::InvalidSurface) = cause.downcast_ref() {
                return Ok(SurfaceState::Lost);
            }
            let Some(next) = cause.source() else { break };
            cause = next;
        }
    }
    Err(RenderError::Initialization(format!(
        "surface configure: {error}"
    )))
}

/// Offscreen render targets the synthetic vblank frees. As with a swapchain, only a present
/// or a new configuration gives an acquired one back.
#[cfg(feature = "bench")]
struct OffscreenRing {
    display: Arc<wlr_platform::sim::SimDisplay>,
    textures: Mutex<Vec<wgpu::Texture>>,
}

#[cfg(feature = "bench")]
impl OffscreenRing {
    fn new(display: Arc<wlr_platform::sim::SimDisplay>) -> Self {
        Self {
            display,
            textures: Mutex::new(Vec::new()),
        }
    }

    fn configure(&self, device: &wgpu::Device, config: &wgpu::SurfaceConfiguration) {
        let textures = (0..wlr_platform::sim::IMAGES)
            .map(|index| {
                device.create_texture(&wgpu::TextureDescriptor {
                    label: Some(&format!("offscreen-ring-{index}")),
                    size: wgpu::Extent3d {
                        width: config.width,
                        height: config.height,
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: config.format,
                    usage: config.usage | wgpu::TextureUsages::COPY_SRC,
                    view_formats: &[],
                })
            })
            .collect();
        *self.textures.lock().expect("offscreen ring poisoned") = textures;
        self.display.replace_images();
    }

    /// The image presented last (tests read the submitted frame back).
    #[cfg(test)]
    fn presented(&self) -> Option<wgpu::Texture> {
        let image = self.display.last_presented()?;
        self.textures
            .lock()
            .expect("offscreen ring poisoned")
            .get(image)
            .cloned()
    }

    fn acquire(&self) -> Result<OffscreenFrame, Acquisition> {
        let image = self.display.acquire().ok_or(Acquisition::Timeout)?;
        let texture = self
            .textures
            .lock()
            .expect("offscreen ring poisoned")
            .get(image)
            .cloned()
            .ok_or_else(|| {
                Acquisition::Failed("offscreen ring acquired before configure".into())
            })?;
        Ok(OffscreenFrame {
            texture,
            image,
            display: Arc::clone(&self.display),
        })
    }
}

#[cfg(feature = "bench")]
struct OffscreenFrame {
    texture: wgpu::Texture,
    image: usize,
    display: Arc<wlr_platform::sim::SimDisplay>,
}

#[cfg(feature = "bench")]
impl OffscreenFrame {
    fn present(self, produced_at: std::time::Instant) {
        self.display.present(self.image, Some(produced_at));
    }
}

/// Runs one Platform lifetime on the native or synthetic backend.
pub(crate) enum Backend {
    Native,
    #[cfg(feature = "bench")]
    Sim(Arc<wlr_platform::sim::SimDisplay>),
}

impl Backend {
    pub(crate) fn run<R, E>(
        &self,
        options: wlr_platform::RunOptions,
        mut factory: impl FnMut(
            OutputTarget,
            wlr_platform::SurfaceSize,
        ) -> Result<R, wlr_platform::FactoryError<E>>,
    ) -> Result<wlr_platform::RunReport, wlr_platform::PlatformError>
    where
        R: wlr_platform::Presenter,
        E: std::error::Error + Send + Sync + 'static,
    {
        match self {
            Self::Native => wlr_platform::run(options, |target, size| {
                factory(OutputTarget::Native(target), size)
            }),
            #[cfg(feature = "bench")]
            Self::Sim(display) => {
                wlr_platform::sim::run(options, Arc::clone(display), |target, size| {
                    factory(OutputTarget::Sim(target), size)
                })
            }
        }
    }
}

#[cfg(test)]
mod fence_tests {
    use super::fence_capable;

    #[test]
    fn fence_needs_a_confirming_target_and_vulkan_wsi() {
        // Wayland target (confirms) + Vulkan: the no-late-attach guarantee holds.
        assert!(fence_capable(true, wgpu::Backend::Vulkan));
        // Wayland target but GL: no Vulkan WSI guarantee.
        assert!(!fence_capable(true, wgpu::Backend::Gl));
        // X11 target (does not confirm) even with Vulkan.
        assert!(!fence_capable(false, wgpu::Backend::Vulkan));
        assert!(!fence_capable(false, wgpu::Backend::Gl));
    }
}

#[cfg(test)]
mod surface_state_tests {
    use super::*;

    fn validation_error(cause: ConfigureSurfaceError, description: &str) -> wgpu::Error {
        wgpu::Error::Validation {
            source: Box::new(wgpu::wgc::error::ContextError {
                fn_ident: "Surface::configure",
                source: Box::new(cause),
                label: String::new(),
            }),
            description: description.into(),
        }
    }

    #[test]
    fn classifies_invalid_surface_by_its_nested_cause() {
        let error = validation_error(ConfigureSurfaceError::InvalidSurface, "configure failed");

        assert_eq!(
            classify_surface_configure_error(&error).expect("surface loss is recoverable"),
            SurfaceState::Lost
        );
    }

    #[test]
    fn unrelated_validation_error_stays_fatal_even_with_matching_text() {
        let error = validation_error(ConfigureSurfaceError::ZeroArea, "Invalid surface");

        assert!(matches!(
            classify_surface_configure_error(&error),
            Err(RenderError::Initialization(message)) if message == "surface configure: Invalid surface"
        ));
    }

    #[test]
    fn resize_surface_loss_is_reported_on_next_present_and_stays_latched() {
        let mut state = SurfaceState::Configured;
        assert_eq!(state.loss_outcome(), None);

        state
            .reconfigure(|| Ok(SurfaceState::Lost))
            .expect("resize accepts surface loss");
        assert_eq!(state.loss_outcome(), Some(PresentOutcome::SurfaceLost));

        state
            .reconfigure(|| panic!("a lost surface must never be configured again"))
            .expect("repeated resize retains surface loss");
        assert_eq!(state.loss_outcome(), Some(PresentOutcome::SurfaceLost));
    }

    #[test]
    fn resize_propagates_other_configuration_errors() {
        let mut state = SurfaceState::Configured;
        let result = state.reconfigure(|| {
            Err(RenderError::Initialization(
                "surface configure: zero area".into(),
            ))
        });

        assert!(matches!(
            result,
            Err(RenderError::Initialization(message)) if message == "surface configure: zero area"
        ));
        assert_eq!(state.loss_outcome(), None);
    }

    #[test]
    fn initial_configuration_rejects_surface_loss() {
        assert!(matches!(
            SurfaceState::Lost.require_configured(),
            Err(RenderError::Initialization(message)) if message == "surface configure: Invalid surface"
        ));
    }
}

#[cfg(all(test, feature = "bench"))]
mod configure_tests {
    use super::{Context, Poll, Waker, checked_surface_configure};
    use wlr_render::Gpu;

    #[test]
    #[ignore = "needs a Vulkan GPU; run with --features bench -- --ignored"]
    fn surface_configure_scopes_return_validation_error_and_drain() {
        let gpu = Gpu::new(Gpu::instance(), None).expect("Vulkan GPU required");
        let outer = gpu.device.push_error_scope(wgpu::ErrorFilter::Internal);
        let error = checked_surface_configure(&gpu.device, || {
            drop(gpu.device.create_texture(&wgpu::TextureDescriptor {
                label: None,
                size: wgpu::Extent3d {
                    width: 1,
                    height: 1,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::empty(),
                view_formats: &[],
            }));
        })
        .expect_err("invalid texture usage must return a scoped error")
        .to_string();
        assert!(error.contains("surface configure"), "{error}");
        assert!(error.contains("Invalid usage flags"), "{error}");

        // wgpu rejects popping the outer scope if any inner scope remains.
        let mut context = Context::from_waker(Waker::noop());
        assert!(matches!(
            std::pin::pin!(outer.pop()).poll(&mut context),
            Poll::Ready(None)
        ));
    }
}
