//! Web wallpapers off Linux: the API of `web.rs` with no browser behind it.
//!
//! wlr-web has no browser runtime outside Linux (decision `platform/wlr-web-runtime-absent-non-linux`: no isolation,
//! no Web). [`validate_request`] refuses every Web command first; the session
//! types are uninhabited (`enum {}`), so the rest of the Web path type-checks
//! but can never run (decision `platform/macos-web-unsupported-module`). Keep the signatures in step with
//! `web.rs`; only the pure helpers ([`finish`], [`view`], [`retirement_confirmed`]) have bodies, the same
//! as there.
use anyhow::Result;
use std::{path::Path, sync::Arc, time::Duration};
use wlr_content::{AlphaMode, ColorSpace, CpuFrameView, PixelFormat};
use wlr_web::{CefLifetime, CefViewport, OwnedPaint, Viewport};

/// No value exists. Wrapped in a private field so that callers outside this
/// module type-check the Web path as ordinary code (no unreachable-code lint
/// in shared code); only this module can see that nothing is ever built.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Never {}

/// Browser configuration; never constructed here.
pub(crate) struct CefConfig(Never);

/// Frame-path state for the shared Web command entry point.
#[derive(Default)]
pub(crate) struct WebFramePath(());

/// Opened Web project assets; never constructed here.
pub(crate) struct WebAssets(Never);

/// A running browser session; never constructed here.
pub(crate) struct WebPlayback(Never);

/// An open page of a browser session; never constructed here.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct WebPageId(Never);

impl std::fmt::Display for WebPageId {
    fn fmt(&self, _: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {}
    }
}

/// A refused page close; the page goes back to the caller.
#[expect(
    dead_code,
    reason = "the Shared Web producer opens a page per output viewport (decision `web/views-follow-output-viewports`); off Linux nothing opens pages yet"
)]
#[derive(Debug)]
pub(crate) struct ClosePageError {
    pub(crate) page: WebPageId,
    pub(crate) error: anyhow::Error,
}

impl std::fmt::Display for ClosePageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} stays open", self.page)
    }
}

impl std::error::Error for ClosePageError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.error.as_ref())
    }
}

/// Diagnostics of a retired browser session; never constructed here.
#[derive(Debug)]
pub(crate) struct WebRetiredPacket(Never);

/// Startup audio policy of a Web session; borrows the audio options there.
pub(crate) struct WebAudioPolicy<'a>(std::marker::PhantomData<&'a ()>);

fn unsupported() -> anyhow::Error {
    anyhow::anyhow!(
        "Web wallpapers are not supported on {}: there is no isolated browser runtime \
         (Linux only)",
        std::env::consts::OS
    )
}

/// Refuses every Web command on this OS.
pub(crate) fn validate_request(
    command: &str,
    time: f64,
    duration: f64,
    forever: bool,
    helper: Option<&Path>,
    runtime: Option<&Path>,
    monitor: Option<&str>,
) -> Result<()> {
    let _ = (command, time, duration, forever, helper, runtime, monitor);
    Err(unsupported())
}

pub(crate) fn run_options(
    command: &str,
    size: [u32; 2],
    duration: f64,
    forever: bool,
    output: Option<String>,
    fps: u32,
) -> Result<wlr_platform::RunOptions> {
    let _ = (command, size, duration, forever, output, fps);
    Err(unsupported())
}

pub(crate) fn hardware_or_software(config: CefConfig) -> Result<CefConfig> {
    match config.0 {}
}

pub(crate) fn capture_settle(time: f64) -> Result<Duration> {
    let _ = time;
    Err(unsupported())
}

pub(crate) fn lifetime(command: &str, settle: Duration) -> CefLifetime {
    let _ = command;
    CefLifetime::Bounded(settle)
}

pub(crate) fn surface_viewport(size: wlr_platform::SurfaceSize) -> Result<CefViewport> {
    let _ = size;
    Err(unsupported())
}

pub(crate) fn report_scaled_viewport(size: wlr_platform::SurfaceSize, viewport: CefViewport) {
    let _ = (size, viewport);
}

pub(crate) fn default_timezone() -> String {
    "UTC".to_owned()
}

pub(crate) fn viewport(size: [u32; 2]) -> Result<Viewport> {
    let _ = size;
    Err(unsupported())
}

pub(crate) fn report_viewport(output: [u32; 2], viewport: Viewport) {
    let _ = (output, viewport);
}

/// `web_properties::configure` (that module is Linux-only).
pub(crate) fn configure(
    config: CefConfig,
    resolved: &wlr_content::ResolvedProject,
) -> Result<CefConfig> {
    let _ = resolved;
    match config.0 {}
}

impl CefConfig {
    pub(crate) fn new(helper: &Path, runtime: &Path) -> Result<Self> {
        let _ = (helper, runtime);
        Err(unsupported())
    }
    pub(crate) fn with_lifetime(self, lifetime: CefLifetime) -> Result<Self> {
        let _ = lifetime;
        match self.0 {}
    }
    pub(crate) fn with_frame_rate(self, fps: u32) -> Result<Self> {
        let _ = fps;
        match self.0 {}
    }
    pub(crate) fn with_timezone(self, timezone: &str) -> Result<Self> {
        let _ = timezone;
        match self.0 {}
    }
    pub(crate) fn with_contained_service(self) -> Self {
        match self.0 {}
    }
    pub(crate) fn with_contained_service_beneath(self, _parent: &str) -> Result<Self> {
        match self.0 {}
    }
    pub(crate) fn hardware_webgl(&self) -> Option<&str> {
        match self.0 {}
    }
}

impl WebAssets {
    pub(crate) fn open(project: &Path, file: &str) -> Result<Self> {
        let _ = (project, file);
        Err(unsupported())
    }
}

impl<'a> WebAudioPolicy<'a> {
    pub(crate) fn new(
        options: &'a crate::audio::AudioOptions,
        command: &str,
        effective_volume: u8,
    ) -> Self {
        let _ = (options, command, effective_volume);
        Self(std::marker::PhantomData)
    }
    pub(crate) fn configure(&self, config: CefConfig) -> CefConfig {
        match config.0 {}
    }
    pub(crate) fn attach(&self, playback: &mut WebPlayback) -> Result<()> {
        match playback.0 {}
    }
}

impl WebPlayback {
    pub(crate) fn launch_presented(
        config: &CefConfig,
        _frame_path: &WebFramePath,
        assets: WebAssets,
        viewport: CefViewport,
    ) -> Result<(Self, WebPageId)> {
        let _ = (assets, viewport);
        match config.0 {}
    }
    pub(crate) fn bind_gpu(&self, _gpu: &Arc<wlr_render::Gpu>) {}
}

#[expect(
    dead_code,
    reason = "the Shared Web producer opens a page per output viewport (decision `web/views-follow-output-viewports`); off Linux nothing opens pages yet"
)]
impl WebPlayback {
    pub(crate) fn page_ids(&self) -> std::iter::Empty<&WebPageId> {
        match self.0 {}
    }
    pub(crate) fn open_page(&mut self, viewport: CefViewport) -> Result<WebPageId> {
        let _ = viewport;
        match self.0 {}
    }
    pub(crate) fn close_page(&mut self, page: WebPageId) -> Result<(), ClosePageError> {
        let _ = page;
        match self.0 {}
    }
}

impl WebPlayback {
    pub(crate) fn surface_pointer(
        &mut self,
        page: &WebPageId,
        event: wlr_platform::SurfacePointerEvent,
    ) -> Result<()> {
        let _ = (page, event);
        match self.0 {}
    }
    pub(crate) fn cancel_surface_pointer(&mut self, page: &WebPageId) -> Result<()> {
        let _ = page;
        match self.0 {}
    }
    pub(crate) fn attach_group(&mut self, group: crate::audio::GroupClient) {
        let _ = group;
        match self.0 {}
    }
    pub(crate) fn report_analysis(&mut self, control: &crate::manager::WorkerControl) {
        let _ = control;
        match self.0 {}
    }
    pub(crate) fn update_interval(&self) -> Duration {
        match self.0 {}
    }
    pub(crate) fn update(&mut self) -> Result<()> {
        match self.0 {}
    }
    pub(crate) fn update_managed(
        &mut self,
        submitted: impl Fn(&WebPageId) -> Option<wlr_web::CefActivationReceipt>,
    ) -> Result<()> {
        let _ = submitted;
        match self.0 {}
    }
    pub(crate) fn update_user_properties(
        &mut self,
        snapshot: &wlr_content::PropertySnapshot,
    ) -> Result<()> {
        let _ = snapshot;
        match self.0 {}
    }
    pub(crate) fn set_desktop_paused(&mut self, paused: bool) -> Result<()> {
        let _ = paused;
        match self.0 {}
    }
    pub(crate) fn desktop_presentation_allowed(&self, page: &WebPageId) -> Result<bool> {
        let _ = page;
        match self.0 {}
    }
    pub(crate) fn upload_region(
        &mut self,
        page: &WebPageId,
        frame: &OwnedPaint,
    ) -> Result<Option<[u32; 4]>> {
        let _ = (page, frame);
        match self.0 {}
    }
    pub(crate) fn record_renderer_upload(
        &mut self,
        page: &WebPageId,
        frame: &mut OwnedPaint,
        bytes: u64,
        work: Duration,
    ) -> Result<()> {
        let _ = (page, frame, bytes, work);
        match self.0 {}
    }
    pub(crate) fn has_frame(&self, page: &WebPageId) -> Result<bool> {
        let _ = page;
        match self.0 {}
    }
    pub(crate) fn staged_receipt(
        &self,
        page: &WebPageId,
    ) -> Result<
        Option<(
            wlr_web::CefFrameIdentity,
            u64,
            Option<wlr_web::CefActivationReceipt>,
        )>,
    > {
        let _ = page;
        match self.0 {}
    }
    pub(crate) fn document_state(
        &self,
        page: &WebPageId,
    ) -> Result<Option<wlr_web::CefDocumentState>> {
        let _ = page;
        match self.0 {}
    }
    pub(crate) fn activation_state(
        &self,
        page: &WebPageId,
    ) -> Result<Option<wlr_web::CefActivationState>> {
        let _ = page;
        match self.0 {}
    }
    pub(crate) fn recycle_paint(&mut self, paint: OwnedPaint) -> Result<()> {
        let _ = paint;
        match self.0 {}
    }
    pub(crate) fn take_frame(&mut self, page: &WebPageId) -> Result<Option<OwnedPaint>> {
        let _ = page;
        match self.0 {}
    }
    pub(crate) fn resize_scaled(
        &mut self,
        page: &WebPageId,
        viewport: CefViewport,
    ) -> Result<bool> {
        let _ = (page, viewport);
        match self.0 {}
    }
    pub(crate) fn settled_frame(&mut self, settle: Duration) -> Result<OwnedPaint> {
        let _ = settle;
        match self.0 {}
    }
    pub(crate) fn sample_diagnostic_start(&mut self) {
        match self.0 {}
    }
    pub(crate) fn take_retired_packet(&mut self) -> Option<WebRetiredPacket> {
        match self.0 {}
    }
    pub(crate) fn stop(&mut self) -> Result<()> {
        match self.0 {}
    }
}

impl WebRetiredPacket {
    pub(crate) fn into_json(self) -> serde_json::Value {
        match self.0 {}
    }
}

/// The same retirement rule as in `web.rs`.
pub(crate) fn retirement_confirmed(result: &Result<()>) -> bool {
    match result {
        Ok(()) => true,
        Err(error) => matches!(
            error.downcast_ref::<wlr_web::WebError>(),
            Some(wlr_web::WebError::MemoryExhausted)
        ),
    }
}

/// The same CPU view of a paint as in `web.rs`.
pub(crate) fn view(frame: &OwnedPaint) -> Result<CpuFrameView<'_>, wlr_render::RenderError> {
    Ok(CpuFrameView {
        pixels: &frame.pixels,
        width: frame.width,
        height: frame.height,
        stride: frame.stride,
        timestamp: frame.timestamp,
        format: PixelFormat::Bgra8,
        alpha: AlphaMode::Opaque,
        color: ColorSpace::Srgb,
    })
}

#[derive(Debug)]
struct CleanupFailure {
    primary: anyhow::Error,
    cleanup: anyhow::Error,
}
impl std::fmt::Display for CleanupFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{:#}; additionally, cleanup: {:#}",
            self.primary, self.cleanup
        )
    }
}
impl std::error::Error for CleanupFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.primary.as_ref())
    }
}
/// The same primary-plus-cleanup result as in `web.rs`.
pub(crate) fn finish<T>(result: Result<T>, cleanup: Result<()>) -> Result<T> {
    match (result, cleanup) {
        (result, Ok(())) => result,
        (Ok(_), Err(cleanup)) => Err(cleanup),
        (Err(primary), Err(cleanup)) => Err(CleanupFailure { primary, cleanup }.into()),
    }
}
