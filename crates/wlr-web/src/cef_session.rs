use std::collections::VecDeque;
use std::fs::File;
use std::io::{ErrorKind, Read, Write};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[cfg(feature = "test-support")]
#[path = "cef_session_fixture.rs"]
mod fixture;
#[cfg(test)]
#[path = "cef_launch_command_tests.rs"]
mod launch_command_tests;
#[cfg(test)]
#[path = "cef_preset_host_tests.rs"]
mod preset_host_tests;
#[cfg(test)]
#[path = "cef_property_host_tests.rs"]
mod property_tests;
#[cfg(test)]
#[path = "cef_readiness_tests.rs"]
mod readiness_tests;
#[cfg(test)]
#[path = "cef_retirement_diagnostics_tests.rs"]
mod retirement_diagnostics_tests;
#[cfg(test)]
#[path = "cef_trace_backpressure_tests.rs"]
mod trace_backpressure_tests;
#[cfg(feature = "test-support")]
pub use fixture::CefHelperFixture;

use rustix::fs::OFlags;

use crate::cef_activity::PAGE_BUDGET;
use crate::cef_caps::{self, ResourceCounts};
use crate::cef_gpu::{Angle, BrowserProfile};
use crate::cef_gpu_frames::{self, CopyWorker, GpuFrameSink};
use crate::cef_ipc::{self, HEADER_BYTES, Header, Kind, OwnedPaint};
use crate::cef_scope_limits::{Budget, ScopeLimits, Usage, ViewCount};
use crate::sandbox;
use crate::{
    CEF_FIRST_PAINT_BUDGET, CEF_STARTUP_DEADLINE_ARG, CefLifetime, CefViewport, Viewport,
    WebAssets, WebError,
};

// For a first frame that was sent in time and is still in the channel.
const ACCELERATED_FIRST_PAINT_GRACE_NS: u64 = 200_000_000;

pub(crate) fn validate_frame_rate(rate: u32) -> Result<u32, WebError> {
    if !(1..=240).contains(&rate) {
        return Err(WebError::Limit("CEF frame rate must be1..=240"));
    }
    Ok(rate)
}

pub(crate) fn high_file(file: File) -> Result<File, WebError> {
    if file.as_raw_fd() >= 5 {
        return Ok(file);
    }
    let mut low = Vec::new();
    loop {
        let copy = file.as_fd().try_clone_to_owned()?;
        if copy.as_raw_fd() >= 5 {
            return Ok(copy.into());
        }
        low.push(copy);
    }
}

// Keep the pipe writer above shell-owned fd3/4 without changing any parent flags.
fn pcm_pipe() -> Result<(File, File), WebError> {
    let (reader, writer) = std::io::pipe()?;
    let mut low = Vec::new();
    let writer = loop {
        let copy = writer.as_fd().try_clone_to_owned()?;
        if copy.as_raw_fd() >= 5 {
            break copy;
        }
        low.push(copy);
    };
    Ok((File::from(OwnedFd::from(reader)), File::from(writer)))
}

/// Fits a physical output into the initial CEF1280x720 CPU profile without upscaling.
/// Integer rounding changes the aspect ratio by at most one source pixel.
/// This sets the logical CSS viewport; it does not apply device scaling or browser zoom.
/// Fixed-width layouts can therefore clip even when they fit the physical output.
///
/// # Errors
/// Rejects an empty output extent.
pub fn fit_cef_viewport(size: [u32; 2]) -> Result<Viewport, WebError> {
    let [width, height] = size;
    if width == 0 || height == 0 {
        return Err(WebError::Limit("CEF output extent must be nonzero"));
    }
    if width <= 1280 && height <= 720 {
        return Viewport::new(width, height);
    }
    if u64::from(width) * 720 > u64::from(height) * 1280 {
        Viewport::new(
            1280,
            (u64::from(height) * 1280 / u64::from(width)).max(1) as u32,
        )
    } else {
        Viewport::new(
            (u64::from(width) * 720 / u64::from(height)).max(1) as u32,
            720,
        )
    }
}

/// One immutable snapshot is shared by config/recovery and an active transfer.
#[derive(Clone, Debug)]
struct RetainedProperties {
    revision: u64,
    snapshot: std::sync::Arc<crate::cef_properties::UserProperties>,
}
impl RetainedProperties {
    fn updated(&self, snapshot: &wlr_content::PropertySnapshot) -> Result<Option<Self>, WebError> {
        let next = self.snapshot.updated(snapshot)?;
        self.snapshot.check_live_schema(&next)?;
        if self.snapshot.same_event(&next) {
            return Ok(None);
        }
        let revision = self
            .revision
            .checked_add(1)
            .ok_or(WebError::Limit("user property revision exhausted"))?;
        Ok(Some(Self {
            revision,
            snapshot: std::sync::Arc::new(next),
        }))
    }
}
#[derive(Clone, Default)]
struct GpuFrameConfig {
    /// `None` without a layout both the browser's and the host's GPU use support.
    modifiers: Option<cef_gpu_frames::FrameModifiers>,
    sink: Arc<Mutex<Option<Arc<dyn GpuFrameSink>>>>,
}
impl std::fmt::Debug for GpuFrameConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GpuFrameConfig")
            .field(
                "has_sink",
                &self
                    .sink
                    .lock()
                    .expect("GPU sink config mutex poisoned")
                    .is_some(),
            )
            .finish()
    }
}
impl GpuFrameConfig {
    fn sink(&self, hardware: bool) -> Option<Arc<dyn GpuFrameSink>> {
        if hardware && self.modifiers.is_some() {
            self.sink
                .lock()
                .expect("GPU sink config mutex poisoned")
                .as_ref()
                .map(Arc::clone)
        } else {
            None
        }
    }

    fn fall_back(&self, reason: &str) {
        let retired = self
            .sink
            .lock()
            .expect("GPU sink config mutex poisoned")
            .take();
        if retired.is_some() {
            let reason: String = reason
                .chars()
                .take(480)
                .map(|ch| if ch.is_control() { ' ' } else { ch })
                .collect();
            eprintln!(
                "web: DMA-BUF frame path unavailable ({reason}); future launches will use CPU frames"
            );
        }
    }
}

/// What fontconfig reads outside `/usr`: its configuration and the system cache
/// of the fonts the sandbox already sees there. Without the cache every browser
/// start scans every installed font again.
const FONT_DIRECTORIES: [&str; 2] = ["/etc/fonts", "/var/cache/fontconfig"];

/// Explicit trusted helper/runtime configuration; hardware WebGL requires opt-in authority.
#[derive(Clone, Debug)]
pub struct CefConfig {
    helper: PathBuf,
    runtime: PathBuf,
    lifetime: CefLifetime,
    timezone: String,
    local_audio: bool,
    contained_service: bool,
    contained_parent: Option<String>,
    frame_rate: u32,
    properties: Option<RetainedProperties>,
    hardware: Option<std::sync::Arc<crate::cef_gpu::Hardware>>,
    gpu_frames: GpuFrameConfig,
    tools: crate::cef_tools::CefTools,
    #[cfg(test)]
    injected_fault: Option<&'static str>,
}
impl CefConfig {
    /// Validates helper and required matching CEF resource files without loading CEF,
    /// and resolves the trusted sandbox and resource-scope tools once.
    ///
    /// # Errors
    /// Rejects missing executables, symlink runtime files, incomplete runtime resources,
    /// or an unavailable/untrusted system tool (bubblewrap, systemd, `timeout`, `sh`).
    pub fn new(helper: &Path, runtime: &Path) -> Result<Self, WebError> {
        let helper = helper.canonicalize()?;
        let runtime = runtime.canonicalize()?;
        if !helper.is_file() || !runtime.is_dir() {
            return Err(WebError::IsolationUnavailable(
                "CEF helper/runtime missing".into(),
            ));
        }
        for name in [
            "libcef.so",
            "icudtl.dat",
            "resources.pak",
            "chrome_100_percent.pak",
            "chrome_200_percent.pak",
            "v8_context_snapshot.bin",
            "locales/en-US.pak",
        ] {
            let metadata = std::fs::symlink_metadata(runtime.join(name))?;
            if !metadata.is_file() || metadata.file_type().is_symlink() {
                return Err(WebError::IsolationUnavailable(format!(
                    "CEF resource not a regular file: {name}"
                )));
            }
        }
        Ok(Self {
            helper,
            runtime,
            lifetime: CefLifetime::Bounded(CEF_FIRST_PAINT_BUDGET + Duration::from_secs(3)),
            timezone: "UTC".into(),
            local_audio: false,
            contained_service: false,
            contained_parent: None,
            frame_rate: 30,
            properties: None,
            hardware: None,
            gpu_frames: GpuFrameConfig::default(),
            tools: crate::cef_tools::CefTools::resolve()?,
            #[cfg(test)]
            injected_fault: None,
        })
    }

    /// Requires browser resource scopes beneath the current delegated service.
    /// Every launch and internal recreation refuses unavailable containment;
    /// standalone systemd scopes are never used as a fallback.
    pub fn with_contained_service(mut self) -> Self {
        self.contained_service = true;
        self
    }

    /// Requires every browser scope to be a child of the named group in the
    /// current delegated service, including when a browser is recreated.
    ///
    /// # Errors
    /// [`WebError::IsolationUnavailable`] if the parent is not a valid cgroup name.
    pub fn with_contained_service_beneath(mut self, parent: &str) -> Result<Self, WebError> {
        wlr_process::cgroup::Group::validate_name(parent).map_err(|error| {
            WebError::IsolationUnavailable(format!("browser scope parent: {error}"))
        })?;
        self.contained_service = true;
        self.contained_parent = Some(parent.to_owned());
        Ok(self)
    }

    /// Selects hardware WebGL by discovery: the explicit render node of `selection`,
    /// otherwise render nodes by ascending minor; the first display-class PCI GPU
    /// admitted by the optional allow/deny lists whose vendor has a trusted system
    /// Vulkan ICD (catalogs `/etc/vulkan/icd.d`, `/usr/local/share/vulkan/icd.d`,
    /// `/usr/share/vulkan/icd.d`; driver and loader beneath `/usr`) is chosen.
    ///
    /// Inspects bounded DRM/sysfs metadata and manifests; no GPU ioctl is issued
    /// here. This method itself never falls back: the caller decides whether an
    /// error means the software renderer. Config/recovery retain the exact
    /// validated file authorities.
    ///
    /// # Errors
    /// No qualifying render node (the message names each node's refusal), or an
    /// unsafe ICD, driver or loader. This does not execute or qualify the GPU.
    pub fn with_system_hardware_webgl(
        mut self,
        selection: &crate::GpuSelection,
    ) -> Result<Self, WebError> {
        self.hardware = Some(std::sync::Arc::new(crate::cef_gpu::Hardware::open_system(
            selection,
        )?));
        Ok(self)
    }

    /// The selected hardware WebGL authority (node, PCI id, ICD, driver, loader),
    /// for diagnostics; `None` for the software renderer.
    pub fn hardware_webgl(&self) -> Option<&str> {
        self.hardware
            .as_deref()
            .map(crate::cef_gpu::Hardware::description)
    }

    /// Names the GPU the host copies frames on and the DRM modifiers of the BGRA
    /// buffers it can both render into and copy from. A browser on another GPU
    /// keeps no modifiers: layouts are private to a device.
    ///
    /// # Errors
    /// [`WebError::Limit`] for more modifiers than the frame path accepts.
    pub fn with_frame_modifiers(
        mut self,
        render_node: &Path,
        modifiers: Vec<u64>,
    ) -> Result<Self, WebError> {
        let same_gpu = self
            .hardware
            .as_deref()
            .is_some_and(|hardware| hardware.render_node() == render_node);
        self.gpu_frames.modifiers = (same_gpu && !modifiers.is_empty())
            .then(|| cef_gpu_frames::FrameModifiers::new(modifiers))
            .transpose()?;
        Ok(self)
    }

    /// Whether the hardware renderer can deliver frames on the DMA-BUF path. False
    /// without hardware WebGL and without a buffer layout both sides support
    /// ([`Self::with_frame_modifiers`]): such a session keeps WebGL on the GPU and
    /// hands frames over through shared memory instead.
    #[must_use]
    pub fn dmabuf_frames_supported(&self) -> bool {
        self.hardware.is_some() && self.gpu_frames.modifiers.is_some()
    }

    /// Authorizes hardware ANGLE/Vulkan using one render node and one system ICD.
    /// The CPU default is unchanged. Config/recovery share retained inode handles;
    /// no card node, display socket, software fallback or sandbox bypass is enabled.
    /// Render must be an explicit /dev/dri/renderD node; ICD a regular .json entry
    /// directly in a root-owned system Vulkan catalog whose driver library is a
    /// trusted object beneath /usr for this architecture.
    ///
    /// # Errors
    /// Rejects mismatched DRM/sysfs identity, unsafe paths, untrusted/oversized ICDs,
    /// or unavailable metadata. Runtime GPU capability still requires qualification.
    pub fn with_hardware_webgl(
        mut self,
        render_node: &Path,
        vulkan_icd: &Path,
    ) -> Result<Self, WebError> {
        self.hardware = Some(std::sync::Arc::new(crate::cef_gpu::Hardware::open(
            render_node,
            vulkan_icd,
        )?));
        Ok(self)
    }

    /// Enables the accelerated frame path with a hardware WebGL profile.
    ///
    /// The sink owns the destination slots for this session. Give concurrently
    /// live sessions distinct slots. Config clones share the CPU fallback decision.
    #[must_use]
    pub fn with_gpu_frames(mut self, sink: Arc<dyn GpuFrameSink>) -> Self {
        self.gpu_frames.sink = Arc::new(Mutex::new(Some(sink)));
        self
    }

    fn launch_frame_path<T>(
        &self,
        hardware: bool,
        mut launch: impl FnMut(Option<Arc<dyn GpuFrameSink>>) -> Result<T, WebError>,
    ) -> Result<T, WebError> {
        if let Some(sink) = self.gpu_frames.sink(hardware) {
            match launch(Some(sink)) {
                Ok(session) => return Ok(session),
                Err(error) => match cef_gpu_frames::failure_reason(&error) {
                    Some(reason) => self.gpu_frames.fall_back(reason),
                    None => return Err(error),
                },
            }
        }
        launch(None)
    }

    #[cfg(test)]
    fn check_launch_fault(&self, accelerated: bool) -> Result<(), WebError> {
        if accelerated && self.injected_fault == Some("--wlr-fail-gpu-before-launch") {
            return Err(cef_gpu_frames::failure(
                "injected pre-execution GPU launch failure",
            ));
        }
        if self.injected_fault == Some("--wlr-fail-before-launch") {
            return Err(WebError::IsolationUnavailable(
                "injected pre-execution launch failure".to_owned(),
            ));
        }
        Ok(())
    }

    /// Declares explicit user-property delivery before first readiness capture.
    /// Absent configuration preserves revision0 and invokes no user callback.
    /// The snapshot owns only bounded data; no authored JS source is generated.
    ///
    /// # Errors
    /// Rejects unsupported file/directory delivery or exceeded property limits.
    pub fn with_user_properties(
        mut self,
        snapshot: &wlr_content::PropertySnapshot,
    ) -> Result<Self, WebError> {
        self.properties = Some(RetainedProperties {
            revision: 1,
            snapshot: std::sync::Arc::new(crate::cef_properties::UserProperties::from_snapshot(
                snapshot,
            )?),
        });
        Ok(self)
    }
    /// Delivers effective user properties with individually authorized preset PNGs.
    /// Nonempty file values become opaque same-origin root-relative URLs; authors
    /// must use them as URLs, not prepend file:///. Null/empty values stay unchanged.
    /// Config/recovery retain only selected files, never a preset directory mount.
    ///
    /// # Errors
    /// Rejects unsupported directories/formats, missing origins/files, unsafe paths
    /// and imports outside32 files/4MiB each/32MiB retained total.
    pub fn with_resolved_user_properties(
        mut self,
        project: &wlr_content::ResolvedProject,
    ) -> Result<Self, WebError> {
        self.properties = Some(RetainedProperties {
            revision: 1,
            snapshot: std::sync::Arc::new(crate::cef_properties::UserProperties::from_resolved(
                project,
            )?),
        });
        Ok(self)
    }
    /// Enables bounded local browser audio capture. Without it the browser is muted;
    /// media of the page plays either way. The host must drain poll_audio and owns playback.
    pub fn with_local_audio(mut self) -> Self {
        self.local_audio = true;
        self
    }

    /// Sets the configured frame rate, default 30: the page is told it, and the browser
    /// paints at most this often until [`CefInstance::set_paint_rate`]. Actual delivery
    /// may be lower.
    ///
    /// # Errors
    /// Rejects rates outside 1..=240.
    pub fn with_frame_rate(mut self, frame_rate: u32) -> Result<Self, WebError> {
        self.frame_rate = validate_frame_rate(frame_rate)?;
        Ok(self)
    }
    fn property_argument(&self) -> Option<String> {
        self.properties
            .as_ref()
            .map(|properties| format!("--wlr-properties={}", properties.revision))
    }
    fn frame_rate_argument(&self) -> String {
        format!("--wlr-fps={}", self.frame_rate)
    }

    /// Selects explicit IANA timezone behavior for browser Date; the default is UTC.
    ///
    /// # Errors
    /// Rejects what [`crate::validate_timezone`] rejects: a malformed name or a zone
    /// absent from the system zoneinfo directories.
    pub fn with_timezone(mut self, timezone: &str) -> Result<Self, WebError> {
        crate::validate_timezone(timezone)?;
        self.timezone = timezone.to_owned();
        Ok(self)
    }

    /// Sets an independent sandbox lifetime between one and thirty seconds.
    ///
    /// # Errors
    /// Rejects timeouts outside the supported bounded range.
    pub fn with_timeout(mut self, timeout: Duration) -> Result<Self, WebError> {
        if timeout < Duration::from_secs(1) || timeout > Duration::from_secs(30) {
            return Err(WebError::Limit(
                "CEF session timeout must be 1..=30 seconds",
            ));
        }
        self.lifetime = CefLifetime::Bounded(timeout);
        Ok(self)
    }
    /// Selects continuous production or a bounded trial lifetime.
    ///
    /// # Errors
    /// Rejects bounded trials outside one second to one day.
    pub fn with_lifetime(mut self, lifetime: CefLifetime) -> Result<Self, WebError> {
        if let CefLifetime::Bounded(duration) = lifetime
            && (duration < Duration::from_secs(1) || duration > Duration::from_secs(86400))
        {
            return Err(WebError::Limit("CEF bounded lifetime must be1second..1day"));
        }
        self.lifetime = lifetime;
        Ok(self)
    }
}

/// A nonblocking result from the continuously painted CEF frame transport.
#[derive(Debug)]
pub enum CefPoll {
    /// No complete frame is available; the render loop can continue immediately.
    Pending,
    /// One immutable leased paint is ready for presentation.
    Frame(OwnedPaint),
    /// The session was explicitly stopped.
    Stopped,
}

#[derive(Debug)]
struct PcmPacket {
    header: Header,
    samples: Vec<f32>,
    offset: usize,
}

/// Known operational native failures eligible for supervised recreation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CefRecoveryReason {
    ProcessExited,
    HeartbeatTimeout,
    TransportDisconnected,
    /// An attested accelerated session exceeded its budget without delivering a frame.
    AcceleratedStartupTimeout,
    /// The renderer process of one of the views ended, or its page did not finish a
    /// pause or a resume; the helper reported it and stopped cleanly. The whole instance is recreated.
    RendererTerminated,
}

/// An owned CEF process tree and bounded, versioned BGRA paint stream.
///
/// Project launches require aggregate resource caps and securely rooted asset ingress.
/// Fixture launches embed only the repository's trusted HTML/CSS/JS. Both use a private
/// profile and isolation from host home/network. See the crate README for profile limits.
/// Process-wide operations are methods of this type. It holds one or more
/// browser pages of the same wallpaper, its views, each reached by number
/// through [`CefInstance::view`] and [`CefInstance::view_mut`]; the launch opens
/// [`crate::CefViewId::FIRST`], [`CefInstance::create_view`] and
/// [`CefInstance::close_view`] add and remove the others.
#[derive(Debug)]
pub struct CefInstance {
    instance: Instance,
    views: Views,
}

/// Observed state of one browser page of a [`CefInstance`]; performs no I/O.
#[derive(Clone, Copy, Debug)]
pub struct CefView<'a> {
    instance: &'a Instance,
    view: &'a View,
}

/// Actions on one browser page of a [`CefInstance`]. Servicing the page also
/// services the instance, which files statuses and frames for every view.
#[derive(Debug)]
pub struct CefViewMut<'a> {
    instance: &'a mut Instance,
    views: &'a mut Views,
    /// Position of this page among the open views; no view closes while the
    /// handle borrows them.
    at: usize,
}

/// The helper process tree and everything it owns once per process: scope,
/// channels, liveness supervision, GPU copy, PCM, diagnostics and the
/// wallpaper's retained spectrum and property state.
#[derive(Debug)]
struct Instance {
    id: crate::CefInstanceId,
    child: Option<Child>,
    input: Option<File>,
    output: File,
    pcm_output: Option<File>,
    pcm_header_bytes: Vec<u8>,
    pcm_header: Option<Header>,
    pcm_payload: Vec<u8>,
    errors: File,
    header_bytes: Vec<u8>,
    deadline: Option<Instant>,
    startup_deadline_ns: u64,
    startup_paused_since_ns: Option<u64>,
    first_paint: Option<Instant>,
    started: Instant,
    heartbeat: Option<Instant>,
    heartbeat_sent: Instant,
    /// Since when the browser goes: it said so, or closed one of its channels. Nothing is
    /// written to it any more; the supervisor tells how it ended.
    leaving_since: Option<Instant>,
    /// The frame channel every view's records arrive on; gone once stopped.
    frames: Option<crate::cef_frames::FrameChannel>,
    frame_transport_closed: bool,
    supervisor: cef_caps::supervisor::Observed,
    gpu_worker: Option<CopyWorker>,
    gpu_fallback_selected: bool,
    gpu_fault: Option<String>,
    /// GPU processes the browser has started so far, and when one last took the place of
    /// another: the old one is gone, and what it held for the pages with it.
    gpu_launches: u64,
    gpu_replaced_at: Option<Instant>,
    /// The host asked for the next end of the GPU process.
    gpu_restart_asked: bool,
    wear: crate::cef_wear::Wear,
    /// The view whose renderer ended, as the helper reported it.
    renderer_terminated: Option<(crate::CefViewId, cef_ipc::RendererTermination)>,
    /// What the pages had trouble with since the host last asked.
    page_problems: Vec<crate::CefPageProblem>,
    epoch: u64,
    terminal: Option<String>,
    recovery_reason: Option<CefRecoveryReason>,
    cleanup_failure: Option<String>,
    rooted: Option<Rooted>,
    diagnostics: Vec<u8>,
    stop_diagnostics: cef_caps::StopDiagnostics,
    helper_snapshots: crate::cef_metrics::HelperSnapshots,
    retired_host_snapshot: String,
    stderr_eof: bool,
    diagnostic_tail_discarded: u64,
    error_bytes: usize,
    error_rate: Option<crate::cef_rate::FixedWindow>,
    /// The scope the instance owns, until `stop` confirmed it gone.
    owned_scope: Option<sandbox::OwnedScope>,
    /// The limits applied to the scope and the pending lower after a view closed.
    scope_budget: Budget,
    caps_verified: bool,
    oom_events: Option<File>,
    pids_events: Option<File>,
    known_host_counts: ResourceCounts,
    spectrum_generation: u64,
    spectrum_state: crate::AudioState,
    spectrum_sent: Option<Instant>,
    pcm: VecDeque<PcmPacket>,
    pcm_frames: usize,
    pcm_generation: u64,
    pcm_packet_sequence: u64,
    pcm_chunk_sequence: u64,
    pcm_received_frames: u64,
    pcm_emitted_frames: u64,
    local_audio: bool,
    properties: Option<RetainedProperties>,
    /// The latest media snapshot, which a view created later starts from.
    media: crate::CefMediaSnapshot,
    priority: crate::cef_control::Priority,
}

/// One browser page: its viewport generation, frame stream, activity, pointer
/// and the property and media transfers bound to its document.
#[derive(Debug)]
struct View {
    /// Number the helper knows this page by.
    id: crate::CefViewId,
    /// First-paint deadline on `CLOCK_MONOTONIC` the host sent in this view's
    /// `WLVC`; `None` for the view the launch opened, whose startup budget is
    /// the instance's.
    created_deadline_ns: Option<u64>,
    generation: u64,
    viewport: CefViewport,
    frames: Option<crate::cef_frames::FrameReceiver>,
    pending_paint: Option<OwnedPaint>,
    property_transfer: Option<crate::cef_property_wire::Transfer>,
    property_observed: Option<(u64, u64, bool)>,
    media: crate::cef_media_wire::Sender,
    activity: crate::cef_activity::Host,
    /// Instant from which activity deadlines (the applied-ACK budget) run:
    /// the first observed Ready, the first activity ACK, or the end of the
    /// startup budget, whichever comes first.
    activity_clock_from: Option<Instant>,
    pointer: crate::cef_pointer::Queue,
    graphics: crate::cef_graphics_loss::PageGraphics,
}

/// The views of one instance: the registry of their numbers, kept the way the
/// helper keeps it, and the host state of each open view in creation order.
/// At least one view is open. Opening and closing a view change both parts
/// together; a closing view, whose place is not free yet, lives only in `ids`.
#[derive(Debug)]
struct Views {
    ids: cef_ipc::ViewIds,
    open: Vec<View>,
    sound: Sound,
}

/// Which view of the instance is heard (decision `web/sound-moves-between-views`).
/// Only `WLSV` changes it, and only with local audio; without it the first view's
/// activity keeps the PCM epoch as the helper's does.
#[derive(Debug)]
struct Sound {
    /// Views of the `WLSV`s sent and not confirmed yet, oldest first: the helper
    /// confirms them in this order.
    moving: VecDeque<crate::CefViewId>,
    /// The view the helper last reported sounding: the PCM gate, the PCM queue's
    /// pause clearing and the activity reply's epoch follow it.
    confirmed: crate::CefViewId,
}
impl Sound {
    fn launched() -> Self {
        Self {
            moving: VecDeque::with_capacity(cef_ipc::MAX_VIEWS),
            confirmed: crate::CefViewId::FIRST,
        }
    }
    /// The view of the last `WLSV` sent, else the confirmed one; always open while
    /// the instance has local audio, since closing it first moves the sound away.
    fn selected(&self) -> crate::CefViewId {
        self.moving.back().copied().unwrap_or(self.confirmed)
    }
    /// A `WLSV` of `view` is queued.
    fn select(&mut self, view: crate::CefViewId) {
        self.moving.push_back(view);
    }
    /// The helper reports `view` sounding: it answers the oldest unconfirmed `WLSV`.
    fn confirm(&mut self, view: crate::CefViewId) -> Result<(), WebError> {
        if self.moving.front() != Some(&view) {
            return Err(WebError::Limit(
                "CEF sound moved to a view the host did not select",
            ));
        }
        self.moving.pop_front();
        self.confirmed = view;
        Ok(())
    }
}

impl Views {
    /// The views of a launched instance: `first` alone, and heard.
    fn launched(first: View) -> Self {
        let mut open = Vec::with_capacity(cef_ipc::MAX_VIEWS);
        open.push(first);
        Self {
            ids: cef_ipc::ViewIds::launched(),
            open,
            sound: Sound::launched(),
        }
    }
    fn position(&self, id: crate::CefViewId) -> Option<usize> {
        self.open.iter().position(|view| view.id == id)
    }
    /// How many views are open.
    fn count(&self) -> Result<ViewCount, WebError> {
        ViewCount::new(self.open.len()).ok_or(WebError::Limit("CEF instance view count"))
    }
    /// The earliest open view: the one a recreated instance continues.
    fn first(&self) -> &View {
        &self.open[0]
    }
    fn first_mut(&mut self) -> &mut View {
        &mut self.open[0]
    }
    /// The view whose page is heard: the one the helper confirmed sounding, while
    /// it is open.
    fn audible(&self) -> Option<&View> {
        self.open
            .iter()
            .find(|view| view.id == self.sound.confirmed)
    }
    fn iter(&self) -> std::slice::Iter<'_, View> {
        self.open.iter()
    }
    fn iter_mut(&mut self) -> std::slice::IterMut<'_, View> {
        self.open.iter_mut()
    }
    fn receivers(&mut self) -> impl Iterator<Item = &mut crate::cef_frames::FrameReceiver> {
        self.open.iter_mut().filter_map(|view| view.frames.as_mut())
    }
    /// Adds the view numbered next; the registry refuses a full instance.
    fn create(&mut self, view: View) -> Result<(), WebError> {
        self.ids.create(view.id)?;
        self.open.push(view);
        Ok(())
    }
    /// Starts closing the open view `id` and returns its host state.
    fn close(&mut self, id: crate::CefViewId) -> Result<View, WebError> {
        let at = self
            .position(id)
            .ok_or(WebError::Limit("CEF close of a view that is not open"))?;
        self.ids.close(id)?;
        Ok(self.open.remove(at))
    }
    /// A spectrum captured at `captured_at` reaches every open view, so it is
    /// sent only while some view is active and no active view refuses it.
    fn accepts_spectrum_capture(&self, captured_at: Instant) -> bool {
        let mut active = self.iter().filter(|view| view.activity.active()).peekable();
        active.peek().is_some()
            && active.all(|view| view.activity.accepts_spectrum_capture(captured_at))
    }
}
/// A launch command and the owned resource scope it will run in.
struct LaunchCommand {
    command: Command,
    scope: Option<String>,
    owned_scope: sandbox::OwnedScope,
    scope_profile: sandbox::ScopeProfile,
}
struct LaunchWriters {
    frame: File,
    pcm: Option<File>,
    gpu: Option<File>,
}
/// The launch recipe of a rooted session and the systemd scope it runs in,
/// held as one field so a scope never exists without the recipe whose tools
/// stop it.
#[derive(Debug)]
struct Rooted {
    recipe: LaunchRecipe,
    /// Cleared once `stop` confirmed the scope gone; the recipe stays.
    scope: Option<String>,
}
#[derive(Clone, Debug)]
struct LaunchRecipe {
    instance: crate::CefInstanceId,
    config: CefConfig,
    root: std::sync::Arc<File>,
    entry: String,
    pointer_ordinal: u64,
}
impl LaunchRecipe {
    fn launch(&self, viewport: CefViewport, epoch: u64) -> Result<CefInstance, WebError> {
        let mut session = CefInstance::launch_mount(
            &self.config,
            (self.root.try_clone()?, self.entry.clone()),
            viewport,
            epoch,
            self.instance,
        )?;
        session
            .views
            .first_mut()
            .pointer
            .restore_ordinal(self.pointer_ordinal);
        if let Some(recipe) = session.instance.recipe_mut() {
            recipe.pointer_ordinal = self.pointer_ordinal;
        }
        Ok(session)
    }
}

fn error_context(
    trace: bool,
    full: impl FnOnce() -> String,
    compact: impl FnOnce() -> String,
) -> String {
    if trace { compact() } else { full() }
}

/// Problems kept for a host that does not ask; the helper sends few.
const MAX_PAGE_PROBLEMS: usize = 64;

/// How many ends of its GPU process one browser may report in the journal.
const REPORTED_GPU_EXITS: u64 = 8;

/// The last thing Chromium said about its GPU process.
fn last_gpu_process_line(raw: &[u8]) -> String {
    let text = String::from_utf8_lossy(raw);
    let line = text.lines().rfind(|line| line.contains("GPU process"));
    let message = line.map(|line| line.split_once("] ").map_or(line, |(_, message)| message));
    message.unwrap_or("no message").chars().take(200).collect()
}

/// Why the helper gave the page up, to stand before everything else the browser said.
fn given_up(raw: &[u8]) -> String {
    let text = String::from_utf8_lossy(raw);
    text.lines()
        .rev()
        .find_map(|line| line.strip_prefix(cef_ipc::GIVEN_UP))
        .map_or_else(String::new, |reason| {
            reason.chars().take(200).chain("; ".chars()).collect()
        })
}

fn first_paint_stderr_tail(raw: &[u8]) -> String {
    // Leave room for the presenter and renderer prefixes in the manager's
    // 1024-byte rejection message, including any expansion from escaping.
    const MAX_ESCAPED_BYTES: usize = 480;
    let mut start = raw.len();
    let mut escaped_bytes = 0;
    for &byte in raw.iter().rev() {
        let len = std::ascii::escape_default(byte).len();
        if escaped_bytes + len > MAX_ESCAPED_BYTES {
            break;
        }
        escaped_bytes += len;
        start -= 1;
    }
    // Align a truncated suffix to the next UTF-8 boundary when one exists.
    if start > 0
        && let Some(boundary) = raw[start..].iter().position(|byte| byte & 0xc0 != 0x80)
    {
        start += boundary;
    }
    raw[start..]
        .iter()
        .flat_map(|&byte| std::ascii::escape_default(byte))
        .map(char::from)
        .collect()
}

// Product errors need a small context, not a second copy of the full retained
// diagnostic snapshot. Raw retirement/public diagnostics keep every retained byte.
fn compact_trace_error_context(
    raw: &[u8],
    caps_text: &str,
    caps: bool,
    initialized: bool,
    eof: bool,
    discarded: u64,
) -> String {
    fn selected(line: Option<&[u8]>, budget: usize) -> (String, usize, bool) {
        let Some(line) = line else {
            return (String::new(), 0, false);
        };
        let input = &line[..line.len().min(512)];
        let mut output = String::new();
        let mut consumed = 0;
        for byte in input {
            let escaped = std::ascii::escape_default(*byte);
            if output.len() + escaped.len() > budget {
                return (output, consumed, true);
            }
            output.extend(escaped.map(char::from));
            consumed += 1;
        }
        (output, consumed, consumed < line.len())
    }
    let mut ticket = None;
    let mut fatal = None;
    for line in raw.split(|byte| *byte == b'\n') {
        if line.starts_with(b"CEF audio-ticket timeout ") {
            ticket = Some(line);
        }
        if line.starts_with(b"CEF helper: ") {
            fatal = Some(line);
        }
    }
    let observed = ticket.is_some() || fatal.is_some();
    let (ticket, ticket_bytes, ticket_cut) = selected(ticket, 512);
    let (fatal, fatal_bytes, fatal_cut) = selected(fatal, 256);
    let first = caps_text
        .lines()
        .find(|line| line.starts_with("unverified_caps_stop_first="));
    let final_report = caps_text
        .lines()
        .find(|line| line.starts_with("unverified_caps_stop_final="));
    let (caps_first, first_bytes, first_cut) = selected(first.map(str::as_bytes), 256);
    let (caps_final, final_bytes, final_cut) = selected(final_report.map(str::as_bytes), 256);
    let caps_omitted = caps_text.len().saturating_sub(first_bytes + final_bytes);
    let omitted = raw.len().saturating_sub(ticket_bytes + fatal_bytes);
    let result = format!(
        "CEF trace-error-context caps_verified={caps} initialized={initialized} stderr_complete_observed={eof} retained_raw_bytes={} omitted_raw_bytes={omitted} tail_discarded_bytes={discarded} positive_fault={} selected_text_truncated={} ticket_truncated={ticket_cut} fatal_truncated={fatal_cut} ticket=\"{ticket}\" fatal=\"{fatal}\" caps_first=\"{caps_first}\" caps_final=\"{caps_final}\" caps_omitted_bytes={caps_omitted} caps_selected_truncated={} caps_first_truncated={first_cut} caps_final_truncated={final_cut} full_retained_raw=retirement/public_diagnostics missing_fault_is_unknown=true",
        raw.len(),
        observed,
        ticket_cut || fatal_cut,
        first_cut || final_cut
    );
    debug_assert!(result.len() <= 2048);
    result
}

impl CefInstance {
    /// Consumes a securely opened project root and launches only inside enforced caps.
    ///
    /// Its exact descriptor is mounted read-only without reopening the original path.
    /// A rooted HTTP origin exists only inside the isolated network namespace.
    ///
    /// # Errors
    /// Refuses unavailable aggregate resource enforcement, root handoff or sandbox.
    pub fn launch_project(
        config: &CefConfig,
        assets: WebAssets,
        viewport: Viewport,
    ) -> Result<Self, WebError> {
        Self::launch_inner(config, assets, viewport.into())
    }

    /// Starts a requested logical DIP viewport with explicit compositor device scale.
    /// See CefViewport::dom_inner_size for pinned Blink integer DOM quantization.
    ///
    /// # Errors
    /// Rejects unavailable resource isolation, invalid extents or launch failure.
    pub fn launch_project_scaled(
        config: &CefConfig,
        assets: WebAssets,
        viewport: CefViewport,
    ) -> Result<Self, WebError> {
        Self::launch_inner(config, assets, viewport)
    }

    fn launch_inner(
        config: &CefConfig,
        assets: WebAssets,
        viewport: CefViewport,
    ) -> Result<Self, WebError> {
        Self::launch_mount(
            config,
            assets.into_mount(),
            viewport,
            0,
            crate::CefInstanceId::fresh()?,
        )
    }
    fn launch_mount(
        config: &CefConfig,
        mount: (File, String),
        viewport: CefViewport,
        epoch: u64,
        instance: crate::CefInstanceId,
    ) -> Result<Self, WebError> {
        config.launch_frame_path(config.hardware.is_some(), |sink| {
            Self::launch_attempt(
                config,
                (mount.0.try_clone()?, mount.1.clone()),
                viewport,
                epoch,
                instance,
                sink,
            )
        })
    }

    fn launch_attempt(
        config: &CefConfig,
        mount: (File, String),
        viewport: CefViewport,
        epoch: u64,
        instance: crate::CefInstanceId,
        sink: Option<Arc<dyn GpuFrameSink>>,
    ) -> Result<Self, WebError> {
        #[cfg(test)]
        config.check_launch_fault(sink.is_some())?;
        if epoch > u64::from(u32::MAX) {
            return Err(WebError::Limit("CEF session epoch exhausted"));
        }
        let mut first = View::opened(
            crate::CefViewId::FIRST,
            (instance, epoch),
            viewport,
            None,
            config.properties.as_ref(),
            &crate::CefMediaSnapshot::default(),
        )?;
        let mut recipe_config = config.clone();
        if sink.is_none() {
            recipe_config.gpu_frames = GpuFrameConfig::default();
        }
        let recipe = LaunchRecipe {
            instance,
            config: recipe_config,
            root: std::sync::Arc::new(mount.0.try_clone()?),
            entry: mount.1.clone(),
            pointer_ordinal: 0,
        };
        let timeout = match config.lifetime {
            CefLifetime::Bounded(duration) => Some(duration),
            CefLifetime::Continuous => None,
        };
        let (host, helper) = crate::cef_frames::pair()?;
        let channel = crate::cef_frames::FrameChannel::new(host);
        let (gpu_worker, gpu_writer) = if let Some(sink) = sink {
            let slots = Arc::new(Mutex::new(cef_gpu_frames::ViewSlotTables::launched(
                first.generation,
                viewport.physical_size(),
            )));
            if let Some(receiver) = first.frames.as_mut() {
                receiver.allow_gpu(Arc::clone(&slots));
            }
            let (host, helper) = crate::cef_frames::pair().map_err(cef_gpu_frames::failure)?;
            (
                Some(CopyWorker::start(host, sink, slots).map_err(cef_gpu_frames::failure)?),
                Some(high_file(helper).map_err(cef_gpu_frames::failure)?),
            )
        } else {
            (None, None)
        };
        let frame_writer = high_file(helper)?;
        cef_ipc::frame_bytes(viewport.physical_size()[0], viewport.physical_size()[1])?;
        let (pcm_output, pcm_writer) = if config.local_audio {
            let (reader, writer) = pcm_pipe()?;
            (Some(reader), Some(writer))
        } else {
            (None, None)
        };
        let LaunchCommand {
            mut command,
            scope,
            owned_scope,
            scope_profile,
        } = Self::launch_command(
            config,
            mount,
            viewport,
            timeout,
            epoch,
            LaunchWriters {
                frame: frame_writer,
                pcm: pcm_writer,
                gpu: gpu_writer,
            },
        )?;
        // Every fallible pipe/nonblocking setup precedes native execution. A failed
        // launch therefore cannot discard an unretired native owner on an Err path.
        let (child_input, input) = std::io::pipe()?;
        let (output, child_output) = std::io::pipe()?;
        let (errors, child_errors) = std::io::pipe()?;
        let input = File::from(OwnedFd::from(input));
        let output = File::from(OwnedFd::from(output));
        let errors = File::from(OwnedFd::from(errors));
        for fd in [&input, &output, &errors]
            .into_iter()
            .chain(pcm_output.iter())
        {
            let flags = rustix::fs::fcntl_getfl(fd).map_err(std::io::Error::from)?;
            rustix::fs::fcntl_setfl(fd, flags | OFlags::NONBLOCK).map_err(std::io::Error::from)?;
        }
        command
            .stdin(Stdio::from(child_input))
            .stdout(Stdio::from(child_output))
            .stderr(Stdio::from(child_errors));
        // The sandbox shares CLOCK_MONOTONIC with the host. Give the helper
        // the same deadline, including time spent launching and loading CEF.
        let startup_deadline_ns =
            crate::audio::monotonic_nanos() + CEF_FIRST_PAINT_BUDGET.as_nanos() as u64;
        command.arg(format!("{CEF_STARTUP_DEADLINE_ARG}{startup_deadline_ns}"));
        let child = command.spawn().map_err(|error| {
            WebError::IsolationUnavailable(format!("CEF isolated launch: {error}"))
        })?;
        let started = Instant::now();
        let mut session = Self {
            instance: Instance {
                id: instance,
                child: Some(child),
                input: Some(input),
                output,
                pcm_output,
                pcm_header_bytes: Vec::with_capacity(HEADER_BYTES),
                pcm_header: None,
                pcm_payload: Vec::new(),
                errors,
                header_bytes: Vec::with_capacity(HEADER_BYTES),
                deadline: timeout.map(|duration| Instant::now() + duration),
                startup_deadline_ns,
                startup_paused_since_ns: None,
                first_paint: None,
                started,
                heartbeat: None,
                heartbeat_sent: started,
                leaving_since: None,
                frames: Some(channel),
                frame_transport_closed: false,
                supervisor: cef_caps::supervisor::Observed::default(),
                gpu_worker,
                gpu_fallback_selected: false,
                gpu_fault: None,
                gpu_launches: 0,
                gpu_replaced_at: None,
                gpu_restart_asked: false,
                page_problems: Vec::new(),
                wear: crate::cef_wear::Wear::default(),
                renderer_terminated: None,
                epoch,
                terminal: None,
                recovery_reason: None,
                cleanup_failure: None,
                rooted: Some(Rooted { recipe, scope }),
                diagnostics: Vec::new(),
                stop_diagnostics: cef_caps::StopDiagnostics::default(),
                helper_snapshots: crate::cef_metrics::HelperSnapshots::default(),
                retired_host_snapshot: String::new(),
                stderr_eof: false,
                diagnostic_tail_discarded: 0,
                error_bytes: 0,
                error_rate: if timeout.is_none() {
                    Some(crate::cef_rate::FixedWindow::new(
                        1024 * 1024,
                        Duration::from_secs(60),
                    ))
                } else {
                    None
                },
                owned_scope: Some(owned_scope),
                scope_budget: Budget::new(scope_profile),
                caps_verified: false,
                oom_events: None,
                pids_events: None,
                known_host_counts: ResourceCounts::default(),
                spectrum_generation: 0,
                spectrum_state: crate::AudioState::Paused,
                spectrum_sent: None,
                pcm: VecDeque::with_capacity(16),
                pcm_frames: 0,
                pcm_generation: epoch << 32,
                pcm_packet_sequence: 0,
                pcm_chunk_sequence: 0,
                pcm_received_frames: 0,
                pcm_emitted_frames: 0,
                local_audio: config.local_audio,
                properties: config.properties.clone(),
                media: crate::CefMediaSnapshot::default(),
                priority: crate::cef_control::Priority::default(),
            },
            views: Views::launched(first),
        };
        session.instance.open_systemd_events();
        Ok(session)
    }

    /// The complete launch command before its stdio pipes, with the owned scope
    /// it runs in. Building it executes nothing.
    fn launch_command(
        config: &CefConfig,
        mount: (File, String),
        viewport: CefViewport,
        timeout: Option<Duration>,
        epoch: u64,
        writers: LaunchWriters,
    ) -> Result<LaunchCommand, WebError> {
        let accelerated = writers.gpu.is_some();
        let profile = BrowserProfile::select(
            accelerated.then(|| {
                let hardware = config.hardware.as_deref();
                hardware.map_or(Angle::Vulkan, |hardware| hardware.angle())
            }),
            config.hardware.is_some(),
        );
        let scope_profile = profile.scope();
        // --disable-dev-shm-usage puts Chromium shared memory in /tmp. tmpfs pages
        // are charged to the scope's memory.max, which grows with the open views
        // while a mounted tmpfs cannot; a tmpfs below the limit would fail a
        // renderer before the scope reaches it, so /tmp is sized for the most views.
        // See decision `web/browser-scope-limits-follow-views`.
        let mut command = sandbox::bwrap(&config.tools.sandbox.bwrap, scope_profile.tmp_bytes());
        let runtime_files = if let Some(hardware) = &config.hardware {
            hardware.mount_runtime(&mut command, &config.runtime)?
        } else {
            config
                .tools
                .software
                .as_ref()
                .ok_or_else(|| {
                    WebError::IsolationUnavailable("software renderer not resolved".into())
                })?
                .mount(&mut command, &config.runtime)?
        };
        command
            .args(["--dir", "/app", "--ro-bind"])
            .arg(&config.helper)
            .arg("/app/wlr-cef-helper");
        for name in ["libvk_swiftshader.so", "vk_swiftshader_icd.json"] {
            command
                .arg("--symlink")
                .arg(format!("/runtime/{name}"))
                .arg(format!("/app/{name}"));
        }
        let gpu_files = config
            .hardware
            .as_ref()
            .map(|hardware| hardware.mount(&mut command))
            .transpose()?
            .unwrap_or_default();
        for directory in FONT_DIRECTORIES {
            if Path::new(directory).is_dir() {
                command.args(["--ro-bind", directory, directory]);
            }
        }
        command
            .arg("--ro-bind-fd")
            .arg(mount.0.as_raw_fd().to_string())
            .arg("/assets");
        // Individually inherited read-only files, outside the base /assets tree.
        // Each clone is an owned descriptor for the existing child-only handoff.
        let mut import_files = Vec::new();
        if let Some(imports) = config
            .properties
            .as_ref()
            .and_then(|properties| properties.snapshot.imports())
        {
            if let Some(spec) = imports.specification() {
                // Private sandbox-only environment survives CEF renderer exec.
                // Never mutate this host process's environment/global FD flags.
                command.args(["--setenv", crate::cef_imports::ENV, &spec]);
                command.args(["--dir", "/wlr-imports"]);
            }
            for (slot, file) in imports.files().iter().enumerate() {
                let file = high_file(file.try_clone()?)?;
                command
                    .arg("--ro-bind-fd")
                    .arg(file.as_raw_fd().to_string())
                    .arg(crate::cef_imports::mount_path(slot));
                import_files.push(file);
            }
        }
        if accelerated {
            command.args([
                "--setenv",
                "WAYLAND_DISPLAY",
                cef_gpu_frames::WAYLAND_SOCKET,
                "--setenv",
                "XDG_RUNTIME_DIR",
                cef_gpu_frames::WAYLAND_DIR,
            ]);
        }
        sandbox::seal(
            &mut command,
            &[
                sandbox::HOME,
                ("TZ", &config.timezone),
                sandbox::PATH,
                ("LD_LIBRARY_PATH", "/runtime"),
            ],
        );
        if let Some(timeout) = timeout {
            sandbox::deadline(
                &mut command,
                &config.tools.sandbox.timeout,
                timeout.as_secs_f64() + 2.0,
            );
        }
        // Only fixed trusted switch arrays vary; no authored input enters shell text.
        let gpu_flags = profile.flags();
        let launch = format!(
            "ulimit -c 0 && exec /app/wlr-cef-helper {} --no-first-run --no-default-browser-check --disable-background-networking --disable-component-update --disable-extensions --disable-component-extensions-with-background-pages --disable-dev-shm-usage --lang=en-US \"$@\" 3<&0 4>&1 0</dev/null 1>/dev/null",
            gpu_flags.join(" ")
        );
        command
            .arg(&config.tools.sandbox.sh)
            .args(["-c", &launch, "wlr-cef"])
            .arg(format!("--wlr-width={}", viewport.css_size()[0]))
            .arg(format!("--wlr-height={}", viewport.css_size()[1]))
            .arg(format!("--wlr-scale120={}", viewport.scale120()))
            .arg(format!(
                "--wlr-session-ms={}",
                timeout.map_or(0, |duration| duration.as_millis())
            ))
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command.arg(config.frame_rate_argument());
        if let Some(argument) = config.property_argument() {
            command.arg(argument);
        }
        if let Some(argument) = config
            .properties
            .as_ref()
            .and_then(|properties| properties.snapshot.imports())
            .and_then(crate::cef_imports::RetainedImports::argument)
        {
            command.arg(argument);
        }
        if crate::cef_metrics::enabled() {
            command.arg("--wlr-transfer-trace");
        }
        // Nobody clicks on a page that starts its media by itself, muted or not.
        command.arg("--autoplay-policy=no-user-gesture-required");
        command.arg(if config.local_audio {
            "--wlr-local-audio"
        } else {
            "--mute-audio"
        });
        let (root, entry) = mount;
        command.arg(format!("--wlr-entry={entry}"));
        let confined = sandbox::confine(
            &config.tools,
            &config.helper,
            command,
            root,
            timeout,
            if config.contained_service {
                sandbox::ScopeLocation::Contained(config.contained_parent.as_deref())
            } else {
                sandbox::ScopeLocation::Systemd
            },
            scope_profile,
        )?;
        let mut command = confined.command;
        let owned_scope = confined.owner;
        let scope = Some(confined.unit);
        for file in import_files {
            sandbox::inherit_file(&mut command, file)?;
        }
        // confine() reconstructs Command. Register owned FD handoff only on the
        // FINAL wrapper command, just like frame/PCM/import descriptor handoffs.
        for file in gpu_files {
            sandbox::inherit_file(&mut command, file)?;
        }
        for file in runtime_files {
            sandbox::inherit_file(&mut command, file)?;
        }
        command.arg(format!("--wlr-frame-fd={}", writers.frame.as_raw_fd()));
        sandbox::inherit_file(&mut command, writers.frame)?;
        if let Some(writer) = writers.gpu {
            command.arg(cef_gpu_frames::PATH_ARG);
            let modifiers = config.gpu_frames.modifiers.as_ref();
            command.arg(
                modifiers
                    .expect("a GPU frame writer is made only for a sink, which needs modifiers")
                    .argument(),
            );
            command.arg(format!(
                "{}{fd}",
                cef_gpu_frames::FD_ARG,
                fd = writer.as_raw_fd()
            ));
            sandbox::inherit_file(&mut command, writer).map_err(cef_gpu_frames::failure)?;
        }
        if let Some(writer) = writers.pcm {
            command.arg(format!("--wlr-pcm-fd={}", writer.as_raw_fd()));
            sandbox::inherit_file(&mut command, writer)?;
        }
        command.arg(format!("--wlr-epoch={epoch}"));
        #[cfg(test)]
        if let Some(argument) = config
            .injected_fault
            .filter(|arg| *arg != "--wlr-fail-gpu-before-launch")
        {
            command.arg(argument);
        }
        Ok(LaunchCommand {
            command,
            scope,
            owned_scope,
            scope_profile,
        })
    }

    /// Borrows the observed state of the open view `view`; `None` for a view
    /// that is closed or was never created.
    pub fn view(&self, view: crate::CefViewId) -> Option<CefView<'_>> {
        let at = self.views.position(view)?;
        Some(CefView {
            instance: &self.instance,
            view: &self.views.open[at],
        })
    }

    /// Borrows the open view `view` for actions; `None` for a view that is
    /// closed or was never created.
    pub fn view_mut(&mut self, view: crate::CefViewId) -> Option<CefViewMut<'_>> {
        let at = self.views.position(view)?;
        Some(CefViewMut {
            instance: &mut self.instance,
            views: &mut self.views,
            at,
        })
    }

    /// The numbers of the open views, in the order they were opened.
    pub fn view_ids(&self) -> impl Iterator<Item = crate::CefViewId> + '_ {
        self.views.iter().map(|view| view.id)
    }

    /// Opens another browser page of the same wallpaper at `viewport`. It loads
    /// the project like the launch view, receives the current user properties
    /// and media snapshot, and starts active; the returned number is not reused
    /// within this instance. Its first paint has the startup budget of a launch.
    ///
    /// # Errors
    /// Without touching the helper: `Stopped` for a stopped or failed instance,
    /// `Limit` while the most views an instance holds take every place (a
    /// closed view's place is free once its browser is gone) or for a viewport
    /// beyond the paint budget; the error of writing
    /// the browser scope's limits raised for one more view, which happens
    /// before the helper learns of it. A failed control write stops the
    /// instance.
    pub fn create_view(&mut self, viewport: CefViewport) -> Result<crate::CefViewId, WebError> {
        let Self { instance, views } = self;
        if instance.child.is_none() || instance.terminal.is_some() || instance.input.is_none() {
            return Err(WebError::Stopped);
        }
        if views.ids.full() {
            return Err(WebError::Limit("browser view limit reached"));
        }
        cef_ipc::frame_bytes(viewport.physical_size()[0], viewport.physical_size()[1])?;
        let raised = instance.scope_budget.raise(views.open.len() + 1)?;
        let id = views.ids.last().next()?;
        let deadline_ns =
            crate::audio::monotonic_nanos() + CEF_FIRST_PAINT_BUDGET.as_nanos() as u64;
        let mut view = View::opened(
            id,
            (instance.id, instance.epoch),
            viewport,
            Some(deadline_ns),
            instance.properties.as_ref(),
            &instance.media,
        )?;
        let create = cef_ipc::CreateView {
            view: id,
            viewport,
            generation: view.generation,
            properties: instance
                .properties
                .as_ref()
                .map_or(0, |properties| properties.revision),
            startup_deadline: Duration::from_nanos(deadline_ns),
        };
        if let Some(limits) = raised {
            // Nothing is written before the scope exists, so a scope whose start
            // does not finish leaves the applied limits as they were.
            instance.scope_started()?;
            // A failed write may still have changed some limit in the kernel (one
            // file written, or systemctl killed after the manager applied it), so
            // the raise counts as applied either way: the pending lower rewrites
            // both limits to the open views' target.
            let written = instance.apply_scope_limits(limits);
            instance.scope_budget.applied(limits);
            written?;
        }
        if let Some(worker) = &instance.gpu_worker {
            // The table exists before `WLVC` is written, so no copy of the view
            // can arrive first.
            worker.create_view(id, view.generation, viewport.physical_size())?;
            if let Some(frames) = &mut view.frames {
                frames.allow_gpu(Arc::clone(worker.tables()));
            }
        }
        views.create(view)?;
        instance.priority.create(create.encode())?;
        instance.flush_priority(views)?;
        Ok(id)
    }

    /// Closes the open view `view`; the instance and its other views go on. Its
    /// unsent controls are dropped and its late frames and statuses discarded.
    /// The place it held is free for [`CefInstance::create_view`] once the
    /// helper reports its browser gone. The browser scope's limits drop to
    /// those of the remaining views once its usage is under them.
    ///
    /// # Errors
    /// Without changing anything: `Stopped` for a stopped or failed instance,
    /// `Limit` for a view that is not open, for the last open view (it closes
    /// with the instance) and for a view whose paint the caller still holds. A
    /// failed control write stops the instance.
    pub fn close_view(&mut self, view: crate::CefViewId) -> Result<(), WebError> {
        let Self { instance, views } = self;
        if instance.child.is_none() || instance.terminal.is_some() || instance.input.is_none() {
            return Err(WebError::Stopped);
        }
        let Some(at) = views.position(view) else {
            return Err(WebError::Limit("unknown CEF view"));
        };
        if views.open.len() == 1 {
            return Err(WebError::Limit("the last view closes with its instance"));
        }
        if views.open[at]
            .frames
            .as_ref()
            .is_some_and(crate::cef_frames::FrameReceiver::lends_paint)
        {
            return Err(WebError::Limit("return the view's paint before closing it"));
        }
        // The heard view hands the sound to the open view numbered lowest first.
        let sound = (instance.local_audio && views.sound.selected() == view)
            .then(|| {
                views
                    .open
                    .iter()
                    .map(|open| open.id)
                    .filter(|id| *id != view)
                    .min()
            })
            .flatten();
        instance.priority.close(
            view,
            sound.map(cef_ipc::sound_view),
            cef_ipc::close_view(view),
        )?;
        // Copies of the view are skipped from before its `WLVX` is written.
        if let Some(worker) = &instance.gpu_worker {
            worker.close_view(view)?;
        }
        if let Some(next) = sound {
            views.sound.select(next);
        }
        // Dropping the view closes its frame queue and the memfds in it.
        drop(views.close(view)?);
        instance.flush_priority(views)?;
        Ok(())
    }

    /// Polls bounded browser PCM, preserving paints for poll_frame. Returned chunks
    /// contain at most480 stereo frames at48kHz. Stream generations and sample-count
    /// timestamps are independent of the monitor and viewport. Drain regularly:
    /// sound that falls 200 ms behind is dropped and goes on live, in the browser
    /// as a new generation and here as a jump of the timestamp.
    ///
    /// # Errors
    /// Stops on malformed/truncated IPC or a sample/sequence discontinuity of it.
    pub fn poll_audio(&mut self) -> Result<Option<crate::OwnedPcm>, WebError> {
        let Self { instance, views } = self;
        if instance.child.is_none() {
            return Err(WebError::Stopped);
        }
        let result = instance
            .health(views)
            .and_then(|()| instance.drain_pcm(views));
        if let Err(error) = instance
            .check_gpu_copy_protocol()
            .and(result)
            .map_err(|error| instance.classify_terminal_error(error))
        {
            instance.note_frame_path_failure(views, &error);
            instance.mark_terminal(views);
            return Err(error);
        }
        if !views.audible().is_some_and(|view| view.activity.active()) {
            instance.pcm.clear();
            instance.pcm_frames = 0;
            return Ok(None);
        }
        let Some(packet) = instance.pcm.front_mut() else {
            return Ok(None);
        };
        let frames = (packet.samples.len() / 2 - packet.offset).min(crate::PCM_CHUNK_FRAMES);
        let samples = packet.samples[packet.offset * 2..(packet.offset + frames) * 2].to_vec();
        let timestamp = crate::audio::pcm_timestamp(instance.pcm_emitted_frames);
        instance.pcm_emitted_frames = instance
            .pcm_emitted_frames
            .checked_add(frames as u64)
            .ok_or(WebError::Limit("PCM emitted frame overflow"))?;
        packet.offset += frames;
        instance.pcm_frames -= frames;
        let generation = packet.header.generation;
        if packet.offset == packet.samples.len() / 2 {
            instance.pcm.pop_front();
        }
        instance.pcm_chunk_sequence = instance
            .pcm_chunk_sequence
            .checked_add(1)
            .ok_or(WebError::Limit("PCM chunk sequence exhausted"))?;
        Ok(Some(crate::OwnedPcm {
            samples,
            timestamp,
            sequence: instance.pcm_chunk_sequence,
            generation,
        }))
    }

    /// Accepts a latest desired user-property snapshot; the returned token is not
    /// an applied/painted guarantee. Coalesced intermediate revisions may not paint.
    /// A new context receives full replay; subsequent calls deliver changed entries.
    /// Definition keyset/authored schema must match the initial project exactly.
    /// Some→None omits value; it is not an invented standard clearing event.
    ///
    /// # Errors
    /// Rejects unconfigured/closed sessions, structural schema changes and bounds
    /// before mutating desired state or its recovery recipe.
    pub fn update_user_properties(
        &mut self,
        snapshot: &wlr_content::PropertySnapshot,
    ) -> Result<crate::PropertyRevision, WebError> {
        if self.instance.child.is_none() || self.instance.terminal.is_some() {
            return Err(WebError::Stopped);
        }
        let previous = self
            .instance
            .properties
            .as_ref()
            .ok_or(WebError::Unsupported(
                "user properties must be declared in launch configuration",
            ))?;
        let Some(desired) = previous.updated(snapshot)? else {
            return Ok(crate::PropertyRevision::accepted(previous.revision));
        };
        let revision = desired.revision;
        for view in self.views.iter_mut() {
            if view.property_transfer.is_none() {
                view.property_transfer = Some(crate::cef_property_wire::Transfer::new(
                    revision,
                    std::sync::Arc::clone(&desired.snapshot),
                ));
            }
        }
        if let Some(recipe) = self.instance.recipe_mut() {
            recipe.config.properties = Some(desired.clone());
        }
        self.instance.properties = Some(desired);
        Ok(crate::PropertyRevision::accepted(revision))
    }

    /// Bounds how often every view paints from now on, in frames per second. The
    /// page keeps the configured rate it was told at launch.
    ///
    /// # Errors
    /// Rejects rates outside 1..=240, a stopped session or failed control writes.
    /// Kernel backpressure retains the latest rate.
    pub fn set_paint_rate(&mut self, rate: u32) -> Result<(), WebError> {
        let rate = validate_frame_rate(rate)?;
        if self.instance.child.is_none()
            || self.instance.terminal.is_some()
            || self.instance.input.is_none()
        {
            return Err(WebError::Stopped);
        }
        self.instance.priority.frame_rate(cef_ipc::frame_rate(rate));
        self.instance.flush_priority(&mut self.views)?; // false means retained, not lost.
        Ok(())
    }

    /// Replaces the latest unsent media snapshot of every view. Delivery is
    /// best effort.
    ///
    /// # Errors
    /// Rejects a stopped session or a snapshot outside the media bounds.
    pub fn update_media_snapshot(
        &mut self,
        snapshot: crate::CefMediaSnapshot,
    ) -> Result<(), WebError> {
        if self.instance.child.is_none() || self.instance.terminal.is_some() {
            return Err(WebError::Stopped);
        }
        // Every view's sender encodes the same snapshot: the first refusal
        // comes before any view took it.
        for view in self.views.iter_mut() {
            view.media.offer(snapshot.clone())?;
        }
        self.instance.media = snapshot;
        Ok(())
    }

    /// True while a paint, frame-copy/ACK work or supervisor reconciliation needs service.
    /// Service at1ms while true; otherwise use the independent audio/monitor cadence.
    pub fn needs_frame_service(&self) -> bool {
        (self.instance.leaving_since.is_some()
            && self.instance.terminal.is_none()
            && self.instance.child.is_some())
            || self.instance.priority.pending()
            || self.views.iter().any(|view| {
                view.pending_paint.is_some()
                    || view.pointer.pending()
                    || view.property_transfer.is_some()
                    || (view.activity.active() && view.media.pending())
                    || view
                        .frames
                        .as_ref()
                        .is_some_and(crate::cef_frames::FrameReceiver::needs_service)
            })
            // Records the channel has not read yet belong to no view until the
            // next service reads them; that service is due now.
            || self
                .instance
                .frames
                .as_ref()
                .is_some_and(crate::cef_frames::FrameChannel::unread)
    }
    /// Whether this session still owns its GPU copy worker and slot leases.
    /// Once false, the presenter may drop its GPU slots and DMA-BUF import cache.
    #[must_use]
    pub fn gpu_frames_active(&self) -> bool {
        self.instance.gpu_worker.is_some()
    }
    /// Reports whether a later launch should use CPU frames even if GPU transport is still live.
    #[must_use]
    pub fn cpu_frames_on_next_launch(&self) -> bool {
        self.instance.gpu_worker.is_none() || self.instance.gpu_fallback_selected
    }

    /// Operational cause eligible for supervised recreation. Losing the accelerated
    /// frame path also updates the recipe so recreation starts with CPU frames.
    pub fn recovery_reason(&self) -> Option<CefRecoveryReason> {
        self.instance.recovery_reason()
    }
    /// Watches what the browser gathers over hours: Chromium keeps a little memory and
    /// a few descriptors with the frames it paints, and at the limit the kernel would
    /// kill it. A browser that grew into most of its room is told to start another GPU
    /// process, sooner while `hidden`. True when that did not help and only a new
    /// browser gives the growth back.
    ///
    /// # Errors
    /// A failed control write.
    pub fn relieve(&mut self, hidden: bool, now: Instant) -> Result<bool, WebError> {
        use crate::cef_wear::Relief;
        if self.instance.child.is_none()
            || self.instance.terminal.is_some()
            || !self.instance.wear.due(self.views.open.len(), now)
        {
            return Ok(false);
        }
        // A browser that is just ending takes its scope along: its own end is reported
        // elsewhere, here there is only nothing to measure this minute.
        let level = match self.instance.scope_level() {
            Ok(level) => level,
            Err(error) => {
                self.instance
                    .retain_diagnostic(&format!("host: browser growth not measured: {error}\n"));
                return Ok(false);
            }
        };
        let gpu_replaced_at = self.instance.gpu_replaced_at;
        match self
            .instance
            .wear
            .observe(level, hidden, gpu_replaced_at, now)
        {
            None => Ok(false),
            Some(Relief::NewBrowser) => Ok(true),
            Some(Relief::RestartGpu) => {
                eprintln!(
                    "web: the browser grew over a long run (memory {} ‰, open files {} ‰ of the limits); restarting its GPU process",
                    level.memory, level.files
                );
                self.instance.gpu_restart_asked = true;
                self.instance.priority.restart_gpu();
                self.instance.flush_priority(&mut self.views)?; // false means retained, not lost.
                Ok(false)
            }
        }
    }
    /// The end of the GPU process took the page's WebGL context, and the page does not
    /// restore it: the browser lives, the wallpaper does not. Only a new browser draws
    /// it again.
    pub fn page_graphics_lost(&self) -> bool {
        self.instance.gpu_replaced_at.is_some_and(|replaced| {
            self.views
                .open
                .iter()
                .any(|view| view.graphics.broken_by(replaced))
        })
    }
    /// Moves out what the pages had trouble with since the last call. None of it ends
    /// the browser. The views show one project, so no view is named.
    pub fn take_page_problems(&mut self) -> Vec<crate::CefPageProblem> {
        std::mem::take(&mut self.instance.page_problems)
    }
    /// Native helper epoch, advanced only after confirmed retirement and recreation.
    pub fn epoch(&self) -> u64 {
        self.instance.epoch
    }

    /// Returns bounded diagnostics and unverified cumulative trace snapshots.
    /// This performs no I/O. Trace-enabled sessions retain first/latest OnPaint,
    /// pwrite and pread summaries; overwritten/missing/partial records are explicit.
    /// For measurements record separate start/end snapshots and collection times;
    /// this getter does not manufacture a requested sampling window.
    pub fn diagnostics(&self) -> String {
        self.instance.diagnostics(&self.views)
    }

    /// Selects the independent monitor generation/state and invalidates old spectrum.
    /// This does not pause browser PCM or change the viewport generation. Resuming
    /// requires a fresh submission. A queued renderer call can finish before this
    /// control reaches it; absolute deadlines limit stale delivery to 250 ms.
    ///
    /// # Errors
    /// Rejects old generations, stopped sessions, or closed/partial control writes.
    /// Kernel backpressure retains one latest requested state, not a delivery ACK.
    pub fn set_spectrum_state(
        &mut self,
        state: crate::AudioState,
        generation: u64,
    ) -> Result<(), WebError> {
        if generation < self.instance.spectrum_generation {
            return Err(WebError::Limit("old spectrum generation"));
        }
        if self.instance.child.is_none()
            || self.instance.terminal.is_some()
            || self.instance.input.is_none()
        {
            return Err(WebError::Stopped);
        }
        let bytes =
            crate::audio::spectrum_control(&[0.0; 128], generation, Duration::ZERO, state, false);
        self.instance.priority.spectrum(bytes);
        self.instance.flush_priority(&mut self.views)?; // false means retained accepted request, not lost state.
        self.instance.spectrum_state = state;
        self.instance.spectrum_generation = generation;
        self.instance.spectrum_sent = None;
        Ok(())
    }

    /// Submits 64 left low-to-high bins followed by 64 right low-to-high bins.
    /// Returns false for paused, old-generation, expired, rate-limited or saturated
    /// delivery. Finite nonnegative levels, including occasional values above one,
    /// are preserved. Host FFT normalization is not part of this browser adapter.
    ///
    /// # Errors
    /// Rejects future capture times, nonfinite/negative values and partial/other
    /// failed writes. BrokenPipe returns false while status is reconciled.
    pub fn submit_spectrum(
        &mut self,
        values: &[f32; 128],
        generation: u64,
        captured_at: Instant,
    ) -> Result<bool, WebError> {
        if !self.views.accepts_spectrum_capture(captured_at) {
            return Ok(false);
        }
        if self.instance.child.is_none() {
            return Err(WebError::Stopped);
        }
        // The kernel anchor MUST precede the Instant age sample. Preemption can
        // then only shorten validity, never refresh a sample across clock reads.
        let kernel_anchor = crate::audio::monotonic_nanos();
        let now = Instant::now();
        let Some(deadline) =
            crate::audio::spectrum_deadline(values, captured_at, kernel_anchor, now)?
        else {
            return Ok(false);
        };
        if self.instance.spectrum_state != crate::AudioState::Running
            || generation != self.instance.spectrum_generation
            || self
                .instance
                .spectrum_sent
                .is_some_and(|last| now.duration_since(last) < Duration::from_millis(34))
        {
            return Ok(false);
        }
        let deadline = Duration::from_nanos(deadline);
        let bytes = crate::audio::spectrum_control(
            values,
            generation,
            deadline,
            self.instance.spectrum_state,
            true,
        );
        if !self.instance.flush_priority(&mut self.views)? {
            return Ok(false);
        }
        let accepted = self.instance.write_spectrum(&mut self.views, &bytes)?;
        if accepted {
            self.instance.spectrum_sent = Some(now);
        }
        Ok(accepted)
    }

    /// Kills the browser with its whole sandbox and returns once the kernel tells that
    /// nothing of it is left. It has nothing to save, so whatever it was doing, or that it
    /// had already ended, is no error. Repeated stop succeeds.
    ///
    /// # Errors
    /// Reports `MemoryExhausted` after the owned process and scope are gone.
    /// A retirement failure takes precedence and retains any confirmed `MemoryExhausted` cause.
    pub fn stop(&mut self) -> Result<(), WebError> {
        let Self { instance, views } = self;
        for view in views.iter_mut() {
            view.pointer.stop();
        }
        instance.open_systemd_events();
        let has_owner = instance.child.is_some() || instance.scope().is_some();
        // A browser that ended by itself has left its outcome in the pipe.
        if instance.child.is_some() {
            instance.drain_retiring_status(views);
            let _ = instance.drain_errors();
        }
        let before = if has_owner {
            instance.terminal_counts()
        } else {
            ResourceCounts::default()
        };
        instance.input.take();
        if let Err(error) = instance.end_browser() {
            instance
                .cleanup_failure
                .get_or_insert_with(|| error.to_string());
            return Err(if before.memory_exhausted() {
                WebError::RetirementFailed {
                    failure: Box::new(error),
                    cause: Box::new(WebError::MemoryExhausted),
                }
            } else {
                error
            });
        }
        let _ = instance.drain_errors();
        let counts = if has_owner {
            instance.terminal_counts().max(before)
        } else {
            before
        };
        if counts.memory_exhausted() || counts.task_limit_reached() {
            instance.recovery_reason = None;
        }
        instance.owned_scope.take();
        if let Some(rooted) = instance.rooted.as_mut() {
            rooted.scope.take();
        }
        instance.cleanup_failure = None;
        instance.gpu_worker.take();
        instance.frames.take();
        if crate::cef_metrics::enabled() && views.iter().any(|view| view.frames.is_some()) {
            instance.retired_host_snapshot.clear();
        }
        for view in views.iter_mut() {
            if let Some(frames) = view.frames.take()
                && crate::cef_metrics::enabled()
            {
                frames.append_trace_snapshot(&mut instance.retired_host_snapshot);
            }
            view.pending_paint.take();
            view.property_transfer = None;
            view.media = crate::cef_media_wire::Sender::default();
        }
        instance.header_bytes.clear();
        instance.pcm_output.take();
        instance.pcm_header.take();
        instance.pcm_header_bytes.clear();
        instance.pcm_payload.clear();
        instance.pcm.clear();
        instance.pcm_frames = 0;
        instance.priority = crate::cef_control::Priority::default();
        if counts.memory_exhausted() {
            return Err(WebError::MemoryExhausted);
        }
        Ok(())
    }
}

impl CefView<'_> {
    /// An ordered paint/control packet is queued or a paint is being copied.
    /// A caller holding a staged canvas returns it before polling to observe queued
    /// document changes. The one exception is the only paint it can show: that one stays
    /// until it is drawn, and the changes wait behind it. The limit: a page that changes
    /// its document or settings again meanwhile has no room for the paint it then owes,
    /// and is given up after `PAGE_BUDGET`.
    pub fn paint_update_waiting(&self) -> bool {
        self.view.paint_update_waiting()
    }

    /// Last asynchronous applied activity. Pipe writes/DevTools submission alone
    /// never publish Paused. Continue ordinary service for the transition to finish.
    /// # Errors
    /// Stopped/failed sessions cannot report an applied state.
    pub fn browser_activity(&self) -> Result<crate::CefBrowserActivityStatus, WebError> {
        if self.instance.child.is_none() || self.instance.terminal.is_some() {
            return Err(WebError::Stopped);
        }
        Ok(self.view.activity.status())
    }

    /// Observed helper document publication state, ordered with project paint.
    /// A local resize/stop immediately invalidates readiness. Remote navigation is
    /// known only after its ordered Pending record arrives; this is not an
    /// omniscient cross-process begin-navigation fence. This getter performs no IO:
    /// while holding a canvas, return it on `paint_update_waiting()` and service
    /// `poll_frame()` before prepare/activation. A held lease preserves the last
    /// observed state, even when a newer Pending record is queued.
    pub fn document_state(&self) -> crate::CefDocumentState {
        self.instance.document_state(self.view)
    }

    /// Cached once-Ready logical view/document target. Property-only Pending keeps
    /// it valid; navigation/resize/recovery/closed cancels it. No I/O, no global input.
    /// Return held paints on paint_update_waiting and poll before using observed state.
    pub fn pointer_target(&self) -> Option<crate::CefPointerTarget> {
        if !self.view.activity.active() {
            return None;
        }
        if self.instance.terminal.is_some()
            || self.instance.child.is_none()
            || self.instance.input.is_none()
        {
            return None;
        }
        let state = self.document_state();
        if state.identity().document_revision().get() == 0 {
            return None;
        }
        let projected = crate::CefPointerTarget::from_frame(state.identity());
        if matches!(state, crate::CefDocumentState::Ready { .. })
            || self.view.pointer.target() == Some(projected)
        {
            Some(projected)
        } else {
            None
        }
    }

    /// Last observed activation capture or settled absence. No I/O or consumption;
    /// return held canvases on paint_update_waiting and service the ordered channel
    /// before admission. Captured names only its exact FULL, never later Draws.
    pub fn activation_state(&self) -> crate::CefActivationState {
        self.view.activation_state(&self.document_state())
    }

    /// Returns the currently requested viewport generation, including pending resize.
    pub fn generation(&self) -> u64 {
        self.view.generation
    }

    /// This page's cached last-observed callback ACK; performs no IO.
    /// Independent status channel observations never open paint Ready or alter
    /// a canvas lease. Applied is synchronous invocation only, not
    /// painted/Promise completion.
    pub fn user_property_state(&self) -> crate::CefUserPropertyState {
        use crate::CefUserPropertyState as State;
        let Some(desired) = &self.instance.properties else {
            return State::Unconfigured;
        };
        let pending = State::Pending {
            desired: crate::PropertyRevision::accepted(desired.revision),
        };
        if self.instance.child.is_none() || self.instance.terminal.is_some() {
            return pending;
        }
        State::observed(
            desired.revision,
            self.document_state().identity().document_revision().get(),
            self.view.property_observed,
        )
    }
}

impl CefViewMut<'_> {
    /// Reads the observed state of this page.
    pub fn view(&self) -> CefView<'_> {
        CefView {
            instance: self.instance,
            view: &self.views.open[self.at],
        }
    }

    fn page(&mut self) -> &mut View {
        &mut self.views.open[self.at]
    }

    /// Polls a bounded amount of pipe data without waiting for JS.
    ///
    /// A partial payload survives the next poll. The caller owns each delivered buffer.
    /// Holding a canvas lease blocks ordered project-frame/control observation. Return
    /// it when `paint_update_waiting()` is true, then poll before using observed Ready
    /// for prepare/activation. Polling alone cannot advance past a held canvas.
    /// Old generations are drained after resize. GPU publications require a
    /// matching completed copy before the slot can be displayed or returned.
    /// Fatal errors close commands and retain native ownership for explicit stop or
    /// nonblocking CefRecovery retirement. A DMA-BUF fallback joins the copy
    /// worker before returning its error.
    ///
    /// # Errors
    /// Stops the owned tree for malformed/truncated IPC, process failure, or deadline.
    pub fn poll_frame(&mut self) -> Result<CefPoll, WebError> {
        let Self {
            instance,
            views,
            at,
        } = self;
        let at = *at;
        let result = match instance.poll_inner(views, at) {
            Ok(CefPoll::Frame(frame)) => {
                let view = &mut views.open[at];
                instance.record_paint_progress(view, &frame);
                if view.accepts_paint(&frame) {
                    Ok(CefPoll::Frame(frame))
                } else {
                    instance.recycle_paint(view, frame)?;
                    Ok(CefPoll::Pending)
                }
            }
            other => other,
        };
        let result = result.and_then(|poll| {
            if instance.child.is_some() {
                instance.drain_pcm(views)?;
            }
            Ok(poll)
        });
        let result = instance
            .check_gpu_copy_protocol()
            .and(result)
            .map_err(|error| instance.classify_terminal_error(error));
        if let Err(error) = &result {
            instance.note_frame_path_failure(views, error);
            instance.mark_terminal(views);
        } else {
            instance.refresh_pointer(views, at)?;
        }
        result
    }

    /// Returns an immutable canvas lease after upload or deliberate discard.
    /// GPU consumers must finish using the slot before returning the paint.
    /// The private token establishes identity. Dropping a leased paint makes
    /// later polling fail explicitly.
    ///
    /// # Errors
    /// Rejects unleased, foreign or already retired canvas ownership.
    pub fn recycle_paint(&mut self, paint: OwnedPaint) -> Result<(), WebError> {
        let view = &mut self.views.open[self.at];
        self.instance.recycle_paint(view, paint)
    }

    /// Requests one browser's native activity transition. This is acceptance,
    /// not synchronous application; keep servicing poll_frame/poll_audio while
    /// pending or paused. Opposite pending requests coalesce to the latest state.
    /// Output is gated immediately; native failure/timeouts remain terminal.
    /// Date/performance elapsed clocks are not rewritten or frozen.
    /// # Errors
    /// Rejects stopped sessions.
    pub fn request_browser_activity(
        &mut self,
        activity: crate::CefBrowserActivity,
    ) -> Result<(), WebError> {
        if self.instance.child.is_none()
            || self.instance.terminal.is_some()
            || self.instance.input.is_none()
        {
            return Err(WebError::Stopped);
        }
        if activity == crate::CefBrowserActivity::Paused
            && self.page().activity.active()
            && let Err(error) = self.cancel_pointer()
        {
            self.instance.mark_terminal(self.views);
            return Err(error);
        }
        let Self {
            instance,
            views,
            at,
        } = self;
        let heard = views.sound.confirmed;
        let view = &mut views.open[*at];
        view.activity.request(activity);
        instance.spectrum_sent = None;
        if !view.activity.active() {
            if let Some(frame) = view.pending_paint.take()
                && let Err(error) = instance.recycle_paint(view, frame)
            {
                instance.mark_terminal(views);
                return Err(error);
            }
            // Only the heard page's pause silences the instance's PCM.
            if view.id == heard {
                instance.pcm.clear();
                instance.pcm_frames = 0;
            }
        }
        let result = instance
            .service_activity(&mut views.open[*at], Instant::now())
            .and_then(|()| instance.flush_priority(views).map(|_| ()));
        if result.is_err() {
            instance.mark_terminal(views);
        }
        result
    }

    /// Queues explicit local logical DIP input, not native/DOM/paint completion.
    /// Only the last unsent Move may coalesce. Full returns Backpressured without
    /// consuming an ordinal/edge; outside Move/Up while pressed explicitly cancels.
    /// # Errors
    /// Rejects stale/unready targets, invalid coordinates/edges and ordinal overflow.
    pub fn inject_pointer(
        &mut self,
        target: crate::CefPointerTarget,
        event: crate::CefPointerEvent,
    ) -> Result<crate::CefPointerAdmission, WebError> {
        self.instance.refresh_pointer(self.views, self.at)?;
        if self.view().pointer_target() != Some(target) {
            return Err(WebError::Limit("stale or unready pointer target"));
        }
        let view = &mut self.views.open[self.at];
        let admitted = view
            .pointer
            .inject(target, event, view.viewport.css_size())?;
        self.instance.retain_pointer_ordinal(view);
        Ok(admitted)
    }

    /// Discards all unsent ordinary input and reserves one capture-cancel barrier,
    /// even if the current document is Pending or all32 ordinary slots were full.
    /// Some is its ordinal; None means no target was ever observed in this session.
    /// No synthetic mouseup/click or release is replayed into a new document.
    /// # Errors
    /// Fails on closed transport or exhausted checked ordinal; caller must retire.
    pub fn cancel_pointer(&mut self) -> Result<Option<u64>, WebError> {
        if self.instance.terminal.is_some()
            || self.instance.child.is_none()
            || self.instance.input.is_none()
        {
            return Err(WebError::Stopped);
        }
        let ordinal = match self.page().pointer.cancel() {
            Ok(ordinal) => ordinal,
            Err(error) => {
                self.instance.mark_terminal(self.views);
                return Err(error);
            }
        };
        self.instance
            .retain_pointer_ordinal(&self.views.open[self.at]);
        Ok(ordinal)
    }

    /// Requests a new viewport generation while preserving the continuous browser session.
    ///
    /// # Errors
    /// Rejects excessive extents without changing the session. Partial/other failed
    /// writes stop it; BrokenPipe retains the request for bounded status reconciliation.
    /// Backpressure retains the latest requested viewport.
    pub fn resize(&mut self, viewport: Viewport) -> Result<(), WebError> {
        self.resize_viewport(viewport.into())
    }

    /// Requests a new CSS/device-scale generation, discarding old physical frames.
    ///
    /// # Errors
    /// Rejects excessive paint budgets or partial/other failed control writes.
    /// BrokenPipe retains the request pending bounded status reconciliation.
    /// Success accepts the requested generation, not helper delivery/paint. Latest
    /// unsent resizes may coalesce; old frames keep their own immutable generation.
    pub fn resize_viewport(&mut self, viewport: CefViewport) -> Result<(), WebError> {
        cef_ipc::frame_bytes(viewport.physical_size()[0], viewport.physical_size()[1])?;
        if self.page().generation as u32 == u32::MAX {
            return Err(WebError::Limit("CEF viewport generation exhausted"));
        }
        if self.instance.child.is_none()
            || self.instance.terminal.is_some()
            || self.instance.input.is_none()
        {
            return Err(WebError::Stopped);
        }
        let view = &mut self.views.open[self.at];
        let generation = view
            .generation
            .checked_add(1)
            .ok_or(WebError::Limit("CEF generation overflow"))?;
        // Publish the authorization before the helper can read the new viewport.
        if let Some(frames) = &mut view.frames {
            frames.resize_gpu(generation, viewport.physical_size());
        }
        self.instance.priority.viewport(
            view.id,
            cef_ipc::viewport_control(view.id, viewport, generation),
        )?;
        self.instance.flush_priority(self.views)?;
        let view = &mut self.views.open[self.at];
        view.generation = generation;
        view.viewport = viewport;
        self.instance.refresh_pointer(self.views, self.at)?;
        Ok(())
    }
}
impl Instance {
    fn receive_frame(&mut self, view: &mut View) -> Result<Option<OwnedPaint>, WebError> {
        let channel = self.frames.as_ref().ok_or(WebError::Stopped)?;
        match view.receive_frame(channel) {
            Err(WebError::Io(error)) if crate::cef_frames::transport_disconnected(&error) => {
                self.observe_frame_disconnect(Instant::now());
                Ok(None)
            }
            other => other,
        }
    }
    fn recycle_paint(&mut self, view: &mut View, paint: OwnedPaint) -> Result<(), WebError> {
        let Some(channel) = self.frames.as_ref() else {
            return Ok(());
        };
        match view.recycle_paint(channel, paint) {
            Err(WebError::Io(error)) if crate::cef_frames::transport_disconnected(&error) => {
                // Recycling released the local lease. Reconcile this disconnect
                // with the helper's typed copy fault and the supervisor in poll.
                self.observe_frame_disconnect(Instant::now());
                Ok(())
            }
            other => other,
        }
    }
    fn recovery_reason(&self) -> Option<CefRecoveryReason> {
        if self.cleanup_failure.is_some() {
            None
        } else {
            self.recovery_reason
        }
    }
    fn document_state(&self, view: &View) -> crate::CefDocumentState {
        let state = view.frames.as_ref().map_or_else(
            || {
                crate::CefDocumentState::Pending(crate::CefFrameIdentity::new(
                    self.id,
                    view.id,
                    self.epoch,
                    view.generation,
                    0,
                    0,
                ))
            },
            crate::cef_frames::FrameReceiver::document_state,
        );
        if self.terminal.is_some()
            || self.child.is_none()
            || self.supervisor.final_reason().is_some()
            || state.identity().viewport_generation() != view.generation
        {
            crate::CefDocumentState::Pending(state.identity().with_generation(view.generation))
        } else {
            state
        }
    }
    fn diagnostics(&self, views: &Views) -> String {
        let mut output = String::new();
        self.stop_diagnostics.append_unverified(&mut output);
        if crate::cef_metrics::enabled() {
            use std::fmt::Write as _;
            let _ = writeln!(
                output,
                "CEF-trace-collected elapsed_ns={}",
                self.started.elapsed().as_nanos()
            );
            self.helper_snapshots.append(&mut output);
            let mut receivers = views
                .iter()
                .filter_map(|view| view.frames.as_ref())
                .peekable();
            if receivers.peek().is_some() {
                for frames in receivers {
                    frames.append_trace_snapshot(&mut output);
                }
            } else if !self.retired_host_snapshot.is_empty() {
                output.push_str(&self.retired_host_snapshot);
            } else {
                output.push_str(
                    "CEF-trace-snapshot source=host side=pread missing=true receiver_absent=true\n",
                );
            }
        }
        output.push_str(&String::from_utf8_lossy(&self.diagnostics));
        output
    }
    /// Ends the browser at once and waits for the kernel to tell that it is gone. It has
    /// nothing to keep: its files are its own temporary file system, and nobody needs its
    /// next frame or sound. So an ended browser is no failure, whatever it was doing.
    fn end_browser(&mut self) -> Result<(), WebError> {
        if let Some(status) = self.child.as_mut().and_then(|child| child.try_wait().ok()?) {
            self.retain_diagnostic(&format!("CEF helper exited {status} before the stop\n"));
        }
        let unit = self.scope().map(str::to_owned);
        let contained = match &mut self.owned_scope {
            Some(sandbox::OwnedScope::Contained(scope)) if unit.is_some() => {
                scope.stop()?;
                true
            }
            _ => false,
        };
        if let (false, Some(child), Some(unit)) = (contained, &self.child, &unit) {
            crate::cef_contained::end_systemd_scope(child.id(), unit)?;
        }
        if let Some(mut child) = self.child.take() {
            // The scope took it along; a launcher still outside of one goes here.
            child.kill()?;
            child.wait()?;
        }
        if let (false, Some(rooted), Some(unit)) = (contained, &self.rooted, &unit) {
            sandbox::stop_scope(&rooted.recipe.config.tools.systemctl, unit)?;
        }
        Ok(())
    }
    /// The recovery recipe of a rooted launch, for in-place updates.
    fn recipe_mut(&mut self) -> Option<&mut LaunchRecipe> {
        self.rooted.as_mut().map(|rooted| &mut rooted.recipe)
    }
    /// The owned systemd scope until `stop` confirmed it gone.
    fn scope(&self) -> Option<&str> {
        self.rooted
            .as_ref()
            .and_then(|rooted| rooted.scope.as_deref())
    }
    /// The contained group of a contained launch.
    fn contained_scope(&self) -> Option<&crate::cef_contained::Scope> {
        match &self.owned_scope {
            Some(sandbox::OwnedScope::Contained(scope)) => Some(scope),
            _ => None,
        }
    }
    /// Returns once the owned scope can take limits: a systemd scope once
    /// `systemd-run` is done starting it, which may be after `launch` returned
    /// (decision `web/systemd-scope-limits-written-after-its-start`).
    fn scope_started(&mut self) -> Result<(), WebError> {
        match &mut self.owned_scope {
            Some(sandbox::OwnedScope::Systemd(start)) => start.finished(),
            _ => Ok(()),
        }
    }
    /// Writes `limits` to the owned scope: the contained group directly, a
    /// systemd scope through its user manager once it was started.
    fn apply_scope_limits(&mut self, limits: ScopeLimits) -> Result<(), WebError> {
        self.scope_started()?;
        if let Some(scope) = self.contained_scope() {
            return scope.apply(limits);
        }
        match (&self.rooted, self.scope()) {
            (Some(rooted), Some(unit)) => {
                sandbox::set_scope_limits(&rooted.recipe.config.tools.systemctl, unit, limits)
            }
            _ => Err(WebError::IsolationUnavailable(
                "no owned browser scope to limit".into(),
            )),
        }
    }
    /// The owned scope's current memory and task counts.
    fn scope_usage(&self) -> Result<Usage, WebError> {
        if let Some(scope) = self.contained_scope() {
            return scope.usage();
        }
        match (&self.child, self.scope()) {
            (Some(child), Some(unit)) => {
                crate::cef_contained::systemd_scope_usage(child.id(), unit)
            }
            _ => Err(WebError::IsolationUnavailable(
                "no owned browser scope to read".into(),
            )),
        }
    }
    /// What the owned scope holds of its limits.
    fn scope_level(&self) -> Result<crate::cef_wear::Level, WebError> {
        let memory_max = self.scope_budget.memory_max();
        if let Some(scope) = self.contained_scope() {
            return scope.level(memory_max);
        }
        match (&self.child, self.scope()) {
            (Some(child), Some(unit)) => {
                crate::cef_contained::systemd_scope_level(child.id(), unit, memory_max)
            }
            _ => Err(WebError::IsolationUnavailable(
                "no owned browser scope to read".into(),
            )),
        }
    }
    /// Writes a pending lower of the scope's limits, at most once a second,
    /// each limit once its usage is under the open views' target. The scope
    /// is the instance's isolation: failing to read or write it is terminal.
    fn lower_scope_limits(&mut self, views: &Views, now: Instant) -> Result<(), WebError> {
        let open = views.count()?;
        if !self.scope_budget.due_lower(open, now) {
            return Ok(());
        }
        let lowered = self.scope_usage().and_then(|usage| {
            let Some(limits) = self.scope_budget.lower(open, usage) else {
                return Ok(None);
            };
            self.apply_scope_limits(limits).map(|()| Some(limits))
        });
        match lowered {
            Ok(Some(limits)) => {
                self.scope_budget.applied(limits);
                Ok(())
            }
            Ok(None) => Ok(()),
            Err(error @ WebError::IsolationUnavailable(_)) => Err(error),
            Err(error) => Err(WebError::IsolationUnavailable(format!(
                "browser scope limits: {error}"
            ))),
        }
    }
    /// Appends one host-side line under the same 64 KiB bound as helper stderr.
    fn retain_diagnostic(&mut self, line: &str) {
        self.diagnostics.extend_from_slice(line.as_bytes());
        if self.diagnostics.len() > 65536 {
            let discarded = self.diagnostics.len() - 65536;
            self.diagnostic_tail_discarded = self
                .diagnostic_tail_discarded
                .saturating_add(discarded as u64);
            self.diagnostics.drain(..discarded);
        }
    }
    fn initialized(&self) -> bool {
        self.heartbeat.is_some() || self.first_paint.is_some()
    }
    fn last_ui_progress(&self) -> Option<Instant> {
        // The first paint starts the steady-state watchdog. Only an actual
        // heartbeat can keep it alive after that.
        self.first_paint
            .map(|first| self.heartbeat.map_or(first, |beat| beat.max(first)))
    }
    fn select_cpu_for_next_launch(&mut self, reason: &str) {
        self.gpu_fallback_selected = true;
        if let Some(rooted) = &self.rooted {
            rooted.recipe.config.gpu_frames.fall_back(reason);
        }
    }
    fn check_gpu_copy_protocol(&mut self) -> Result<(), WebError> {
        if let Some(error) = self
            .gpu_worker
            .as_ref()
            .and_then(CopyWorker::protocol_violation)
        {
            self.gpu_fault = None;
            self.recovery_reason = None;
            return Err(error);
        }
        Ok(())
    }
    /// Reads every ready frame channel record into the inbox of its view, so
    /// each view's waiting state is current whichever view is polled next.
    fn drain_frames(&mut self, views: &mut Views) -> Result<(), WebError> {
        if let Some(channel) = &mut self.frames {
            let issued = views.ids.last();
            channel.drain(views.receivers(), issued)?;
        }
        Ok(())
    }
    fn observe_frame_disconnect(&mut self, now: Instant) {
        self.frame_transport_closed = true;
        self.leaving_since.get_or_insert(now);
    }
    fn open_systemd_events(&mut self) {
        // systemd-run --scope execs the supervisor in the same owned process.
        if !self.caps_verified
            && self.contained_scope().is_none()
            && self.oom_events.is_none()
            && let (Some(child), Some(unit)) = (&self.child, self.scope())
            && let Ok((memory, pids)) = crate::cef_contained::verify_systemd_scope(child.id(), unit)
        {
            self.oom_events = Some(memory);
            self.pids_events = Some(pids);
        }
    }
    fn capture_terminal_counts(&mut self) -> ResourceCounts {
        // The group is still owned here, but systemd may already have removed it.
        let (memory, pids) = self.contained_scope().map_or(
            (self.oom_events.as_ref(), self.pids_events.as_ref()),
            |scope| {
                let (memory, pids) = scope.events();
                (Some(memory), Some(pids))
            },
        );
        let current = ResourceCounts::read(memory, pids);
        // Host counters are monotonic for the lifetime of the owned scope.
        self.known_host_counts = self.known_host_counts.max(current);
        current
    }
    fn terminal_counts(&mut self) -> ResourceCounts {
        let current = self.capture_terminal_counts();
        if current.complete() {
            current
        } else {
            self.known_host_counts
                .max(self.supervisor.final_counts().unwrap_or_default())
        }
    }
    fn host_within_limits(&mut self) -> bool {
        self.capture_terminal_counts().within_limits()
    }
    fn classify_terminal_error(&mut self, error: WebError) -> WebError {
        let counts = self.terminal_counts();
        self.classify_resource_error(counts, error)
    }
    fn classify_resource_error(&mut self, counts: ResourceCounts, error: WebError) -> WebError {
        if counts.memory_exhausted() {
            self.recovery_reason = None;
            WebError::MemoryExhausted
        } else if counts.task_limit_reached() {
            self.recovery_reason = None;
            let message = match error {
                WebError::Browser(message) => message,
                error => error.to_string(),
            };
            WebError::Browser(format!("{message}; browser task limit reached"))
        } else {
            error
        }
    }
    fn accept_scope_ready(&mut self, header: Header) -> Result<(), WebError> {
        let pid = u32::try_from(header.sequence)
            .map_err(|_| WebError::Limit("invalid supervisor PID"))?;
        if self.child.as_ref().map(Child::id) != Some(pid) {
            return Err(WebError::Limit("supervisor differs from owned Child"));
        }
        let verified = if let Some(scope) = self.contained_scope() {
            scope.verify(pid)
        } else if self.oom_events.is_some() {
            Ok(())
        } else {
            self.scope()
                .ok_or(WebError::Limit("missing owned scope"))
                .and_then(|unit| crate::cef_contained::verify_systemd_scope(pid, unit))
                .map(|(memory, pids)| {
                    self.oom_events = Some(memory);
                    self.pids_events = Some(pids);
                })
        };
        if let Err(error) = verified {
            // Buffered Ready can outlive the supervisor and its transient group.
            if self
                .child
                .as_mut()
                .ok_or(WebError::Stopped)?
                .try_wait()?
                .is_some()
            {
                self.capture_terminal_counts();
                return Ok(());
            }
            return Err(error);
        }
        self.stop_diagnostics.bind_verified_pid(pid);
        self.supervisor.bind(pid);
        self.caps_verified = true;
        Ok(())
    }
    fn observe_pcm_epoch(&mut self, epoch: u64) {
        if epoch > self.pcm_generation {
            self.pcm.clear();
            self.pcm_frames = 0;
            self.pcm_packet_sequence = 0;
            self.pcm_received_frames = 0;
            self.pcm_emitted_frames = 0;
            self.pcm_generation = epoch;
        }
    }
    /// Whether the browser ended because of the DMA-BUF path. A crash before the
    /// first paint counts: Chromium ends itself when no GPU process starts, as with a
    /// driver whose GL is broken, and shared memory with Vulkan may still work.
    fn frame_path_failed(&self) -> bool {
        self.gpu_worker.is_some()
            && (self.supervisor.frame_path_failed() || self.crashed_before_paint())
    }
    /// The first GPU process did not last, then the browser crashed itself. A crash with
    /// one GPU process is not about the frame path, and the same browser is started again.
    fn crashed_before_paint(&self) -> bool {
        self.first_paint.is_none() && self.gpu_launches > 1 && self.supervisor.crashed()
    }
    fn gpu_exit_error(&self) -> WebError {
        match &self.gpu_fault {
            Some(fault) => cef_gpu_frames::failure(fault),
            None if self.crashed_before_paint() => cef_gpu_frames::failure(format_args!(
                "the browser crashed before its first paint: {}",
                last_gpu_process_line(&self.diagnostics)
            )),
            None => cef_gpu_frames::exit_failure(),
        }
    }
    fn drain_errors(&mut self) -> Result<(), WebError> {
        self.drain_errors_observing(|_| {})
    }
    // Narrow injection point for the old blocking forward in the owned-pipe test.
    // Production supplies no writer; this method only reads already-NONBLOCK input.
    fn drain_errors_observing(&mut self, mut observe: impl FnMut(&[u8])) -> Result<(), WebError> {
        for _ in 0..16 {
            let mut bytes = [0; 4096];
            match self.errors.read(&mut bytes) {
                Ok(0) => {
                    self.stderr_eof = true;
                    break;
                }
                Ok(count) => {
                    // Capture diagnostic-only stop reports before budgets, synchronous trace
                    // forwarding or rolling-tail truncation; never alter recovery eligibility.
                    self.stop_diagnostics.feed(&bytes[..count]);
                    if let Some(rate) = self.error_rate.as_mut() {
                        rate.charge(Instant::now(), count as u64)?;
                    } else {
                        self.error_bytes = self
                            .error_bytes
                            .checked_add(count)
                            .ok_or(WebError::Limit("CEF stderr count overflow"))?;
                        if self.error_bytes > 1024 * 1024 {
                            return Err(WebError::Limit("CEF stderr byte budget"));
                        }
                    }
                    if crate::cef_metrics::enabled() {
                        self.helper_snapshots.feed(&bytes[..count]);
                    }
                    observe(&bytes[..count]);
                    self.diagnostics.extend_from_slice(&bytes[..count]);
                    if self.diagnostics.len() > 65536 {
                        let discarded = self.diagnostics.len() - 65536;
                        self.diagnostic_tail_discarded = self
                            .diagnostic_tail_discarded
                            .saturating_add(discarded as u64);
                        self.diagnostics.drain(..discarded);
                    }
                }
                Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }
    fn mark_terminal(&mut self, views: &mut Views) {
        for view in views.iter_mut() {
            view.pointer.stop();
        }
        self.terminal
            .get_or_insert_with(|| "CEF session failed; retirement required".to_owned());
        self.input.take();
    }
    fn flush_priority(&mut self, views: &mut Views) -> Result<bool, WebError> {
        if self.leaving_since.is_some() {
            return Ok(false); // Retain accepted controls; only status may authorize retirement.
        }
        if !self.priority.pending() {
            return Ok(true);
        }
        let result = self
            .priority
            .flush(self.input.as_mut().ok_or(WebError::Stopped)?);
        match result {
            Err(WebError::Io(error)) if error.kind() == ErrorKind::BrokenPipe => {
                self.leaving_since.get_or_insert_with(Instant::now);
                Ok(false)
            }
            Err(error) => {
                self.mark_terminal(views);
                Err(error)
            }
            result => result,
        }
    }
    fn write_spectrum(
        &mut self,
        views: &mut Views,
        bytes: &[u8; crate::audio::SPECTRUM_CONTROL_BYTES],
    ) -> Result<bool, WebError> {
        // The owned Linux pipe is nonblocking and this fixed message is below
        // PIPE_BUF, so write is all-or-WouldBlock, never a fragmented command.
        match self.input.as_mut().ok_or(WebError::Stopped)?.write(bytes) {
            Ok(count) if count == bytes.len() => Ok(true),
            Err(error) if error.kind() == ErrorKind::WouldBlock => Ok(false),
            Err(error) if error.kind() == ErrorKind::BrokenPipe => {
                self.leaving_since.get_or_insert_with(Instant::now);
                Ok(false)
            }
            Err(error) => {
                self.mark_terminal(views);
                Err(error.into())
            }
            _ => {
                self.mark_terminal(views);
                Err(WebError::Limit("partial atomic spectrum command"))
            }
        }
    }
    fn service_activity(&mut self, view: &mut View, now: Instant) -> Result<(), WebError> {
        // Startup readiness owns the wait before the first Ready, but only
        // while the startup budget runs. The ACK budget measures elapsed time
        // from Ready, the first ACK or the end of that budget.
        let elapsed = view
            .activity_clock_from
            .map_or(Duration::ZERO, |ready| now.saturating_duration_since(ready));
        let control = view
            .activity
            .pending_control(view.id, self.started + elapsed)
            .inspect_err(|_| {
                // The helper lives and gives no verdict: it is stuck like one
                // without heartbeats.
                if self.caps_verified && self.host_within_limits() {
                    self.recovery_reason = Some(CefRecoveryReason::HeartbeatTimeout);
                }
            })?;
        if let Some(control) = control {
            self.priority.activity(view.id, control)?;
        }
        Ok(())
    }
    fn service_properties(&mut self, views: &mut Views) -> Result<(), WebError> {
        for at in 0..views.open.len() {
            self.refresh_pointer(views, at)?;
        }
        if !self.flush_priority(views)? {
            return Ok(());
        }
        for at in 0..views.open.len() {
            let view = &mut views.open[at];
            if let Err(error) = view
                .pointer
                .flush(view.id, self.input.as_mut().ok_or(WebError::Stopped)?)
            {
                if matches!(&error, WebError::Io(io) if io.kind() == ErrorKind::BrokenPipe) {
                    self.leaving_since.get_or_insert_with(Instant::now);
                    return Ok(());
                }
                self.mark_terminal(views);
                return Err(error);
            }
        }
        // Four atomic packets per turn for all views, at most16KiB copied, never
        // write_all. A partial snapshot stays one transfer; latest desired replaces
        // only the not-yet-started successor so command framing cannot interleave
        // chunks.
        let mut packet = [0; crate::cef_property_wire::PACKET];
        for _ in 0..4 {
            let Some((id, slot)) = views.iter_mut().find_map(|view| {
                view.property_transfer
                    .is_some()
                    .then_some((view.id, &mut view.property_transfer))
            }) else {
                break;
            };
            let Some(transfer) = slot.as_mut() else {
                break;
            };
            let size = transfer.packet(id, &mut packet);
            match self
                .input
                .as_mut()
                .ok_or(WebError::Stopped)?
                .write(&packet[..size])
            {
                Ok(count) if count == size => {
                    if transfer.sent(size) {
                        let completed = transfer.revision();
                        *slot = self
                            .properties
                            .as_ref()
                            .filter(|desired| desired.revision > completed)
                            .map(|desired| {
                                crate::cef_property_wire::Transfer::new(
                                    desired.revision,
                                    std::sync::Arc::clone(&desired.snapshot),
                                )
                            });
                    }
                }
                Err(error)
                    if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) =>
                {
                    break;
                }
                Err(error) if error.kind() == ErrorKind::BrokenPipe => {
                    self.leaving_since.get_or_insert_with(Instant::now);
                    break;
                }
                Err(error) => return Err(error.into()),
                _ => return Err(WebError::Limit("partial atomic property control")),
            }
        }
        Ok(())
    }
    fn service_media(&mut self, views: &mut Views, now: Instant) -> Result<(), WebError> {
        if self.priority.pending() {
            return Ok(());
        }
        // Send at most one small packet into an empty pipe, for all views. This
        // reserves space for the next urgent control even on a one-page Linux pipe.
        let Some(view) = views.iter_mut().find(|view| {
            view.activity.active()
                && !view.pointer.pending()
                && view.property_transfer.is_none()
                && view.media.pending()
        }) else {
            return Ok(());
        };
        let input = self.input.as_mut().ok_or(WebError::Stopped)?;
        let idle = rustix::io::ioctl_fionread(&*input).is_ok_and(|bytes| bytes == 0);
        match view.media.try_write(view.id, now, idle, input) {
            Err(WebError::Io(error)) if error.kind() == ErrorKind::BrokenPipe => {
                self.leaving_since.get_or_insert(now);
                Ok(())
            }
            result => result,
        }
    }
    /// Observes the document of the view at `at` for its pointer queue.
    fn refresh_pointer(&mut self, views: &mut Views, at: usize) -> Result<(), WebError> {
        let view = &mut views.open[at];
        if self.terminal.is_some() || self.child.is_none() || self.input.is_none() {
            view.pointer.stop();
            return Ok(());
        }
        let state = self.document_state(view);
        if let Err(error) = view.pointer.observe(state) {
            self.mark_terminal(views);
            return Err(error);
        }
        self.retain_pointer_ordinal(&views.open[at]);
        Ok(())
    }
    /// Keeps the highest pointer ordinal any view issued for the recreated
    /// instance, whose view continues past it.
    fn retain_pointer_ordinal(&mut self, view: &View) {
        if let Some(recipe) = self.recipe_mut() {
            recipe.pointer_ordinal = recipe.pointer_ordinal.max(view.pointer.ordinal());
        }
    }
    fn note_frame_path_failure(&mut self, views: &mut Views, error: &WebError) {
        let fallback_authorized = match self.recovery_reason {
            Some(CefRecoveryReason::AcceleratedStartupTimeout) => true,
            Some(CefRecoveryReason::TransportDisconnected | CefRecoveryReason::ProcessExited) => {
                self.frame_path_failed()
            }
            _ => false,
        };
        if !fallback_authorized || self.gpu_worker.is_none() || self.terminal.is_some() {
            return;
        }
        let Some(reason) = cef_gpu_frames::failure_reason(error) else {
            return;
        };
        self.select_cpu_for_next_launch(reason);
        // Shutdown wakes the worker even if a wrapper still owns the peer.
        // Drop joins the worker so the presenter can release its GPU resources.
        self.gpu_worker.take();
        for view in views.iter_mut() {
            if let Some(frames) = &mut view.frames {
                frames.disable_gpu();
            }
            view.pending_paint.take();
        }
    }
    fn drain_retiring_status(&mut self, views: &mut Views) {
        if self.supervisor.final_reason().is_some() {
            return;
        }
        // Free space for Final even while the wrapper is still running.
        let queued = rustix::io::ioctl_fionread(&self.output).unwrap_or(0) as usize;
        if queued > 0 {
            let now = Instant::now();
            let clock = || (now, crate::audio::monotonic_nanos());
            let limit = (queued + self.header_bytes.len()).div_ceil(HEADER_BYTES);
            let _ = self.drain_status(views, now, clock, limit, false, true);
        }
    }
    fn health(&mut self, views: &mut Views) -> Result<(), WebError> {
        self.health_with_clock(views, || {
            let kernel = crate::audio::monotonic_nanos();
            (Instant::now(), kernel)
        })
    }
    fn drain_status(
        &mut self,
        views: &mut Views,
        now: Instant,
        mut clock: impl FnMut() -> (Instant, u64),
        limit: usize,
        mut reaped: bool,
        retiring: bool,
    ) -> Result<bool, WebError> {
        let mut status_drained = false;
        for _ in 0..limit {
            let needed = cef_ipc::status_length(&self.header_bytes)? - self.header_bytes.len();
            let mut bytes = [0; cef_ipc::MAX_STATUS_BYTES];
            match self.output.read(&mut bytes[..needed]) {
                Ok(0) => {
                    self.capture_terminal_counts();
                    if !self.header_bytes.is_empty() {
                        return Err(WebError::Limit("truncated CEF status header"));
                    }
                    self.leaving_since.get_or_insert(now);
                    status_drained = true;
                    break;
                }
                Ok(n) => self.header_bytes.extend_from_slice(&bytes[..n]),
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    status_drained = true;
                    break;
                }
                Err(e) => return Err(e.into()),
            }
            if self.header_bytes.len() != cef_ipc::status_length(&self.header_bytes)? {
                continue;
            }
            let (record, text) = self
                .header_bytes
                .split_first_chunk::<HEADER_BYTES>()
                .expect("a complete status begins with its header");
            let header = Header::decode(record)?;
            let text = String::from_utf8_lossy(text).into_owned();
            self.header_bytes.clear();
            // Retirement reads only what decides it; a view closed by `WLVX`
            // whose browser went during the stop reports it here unread.
            if retiring && !matches!(header.kind, Kind::ScopeReady | Kind::Supervisor) {
                continue;
            }
            // A view status for an issued view that is no longer open was sent
            // before the helper learned of the closing; only the report that
            // the closing finished concerns it.
            let open = match header.kind.view().map(|id| (id, views.ids.state(id))) {
                None => None,
                Some((_, cef_ipc::ViewState::Unissued)) => {
                    return Err(WebError::Limit("CEF status for an unknown view"));
                }
                // A closed view's renderer may have ended before its browser closed.
                // A sound move answers the `WLSV` the host sent, whichever view
                // has closed since.
                Some(_)
                    if matches!(
                        header.kind,
                        Kind::ViewClosed(_) | Kind::RendererTerminated(..) | Kind::SoundMoved(_)
                    ) =>
                {
                    None
                }
                Some((id, cef_ipc::ViewState::Open)) => views.position(id),
                Some((_, cef_ipc::ViewState::Closing | cef_ipc::ViewState::Closed)) => continue,
            };
            let addressed = open.ok_or(WebError::Limit("CEF view status without an open view"));
            match header.kind {
                Kind::ScopeReady if !self.caps_verified => {
                    self.accept_scope_ready(header)?;
                    reaped |= !self.caps_verified;
                }
                Kind::PageProblem(kind) => {
                    if self.page_problems.len() < MAX_PAGE_PROBLEMS {
                        self.page_problems
                            .push(cef_ipc::page_problem(kind, header, &text));
                    }
                }
                Kind::GpuLaunched => {
                    if header.sequence <= self.gpu_launches {
                        return Err(WebError::Limit("stale CEF GPU launch status"));
                    }
                    self.gpu_launches = header.sequence;
                    if header.sequence > 1 {
                        self.gpu_replaced_at = Some(now);
                        let ends = header.sequence - 1;
                        if !std::mem::take(&mut self.gpu_restart_asked)
                            && ends <= REPORTED_GPU_EXITS
                        {
                            eprintln!(
                                "web: the GPU process of the browser ended unexpectedly (time {ends} of this browser)"
                            );
                        }
                    }
                }
                Kind::Heartbeat
                | Kind::Properties(_)
                | Kind::Activity(_)
                | Kind::ViewClosed(_)
                | Kind::SoundMoved(_)
                | Kind::GraphicsLost(_)
                | Kind::GpuFault
                    if !self.caps_verified && reaped => {}
                Kind::Heartbeat if self.caps_verified => self.heartbeat = Some(now),
                Kind::GpuFault if self.caps_verified && self.gpu_worker.is_some() => {
                    let fault = cef_gpu_frames::CopyFault::decode(header.sequence)
                        .ok_or(WebError::Limit("invalid GPU frame fault"))?;
                    if self.gpu_fault.is_some() || self.supervisor.final_reason().is_some() {
                        return Err(WebError::Limit("unexpected GPU frame fault"));
                    }
                    let detail = (fault == cef_gpu_frames::CopyFault::Refused)
                        .then(|| self.gpu_worker.as_ref().and_then(CopyWorker::take_refusal))
                        .flatten();
                    self.gpu_fault = Some(detail.unwrap_or_else(|| fault.to_string()));
                    // The helper ends right after this. The supervisor still has to
                    // attest the outcome and resource counters.
                    self.leaving_since.get_or_insert(now);
                }
                Kind::Activity(id) if self.caps_verified => {
                    let heard = views.sound.confirmed == id;
                    let view = &mut views.open[addressed?];
                    view.graphics.activity(header.height == 1, now);
                    self.accept_activity(
                        view,
                        heard,
                        crate::cef_activity::Reply {
                            serial: header.sequence,
                            paused: header.height == 1,
                            paint_floor: header.nanos,
                            pcm_epoch: header.generation,
                        },
                    )?;
                }
                Kind::Properties(_) if self.caps_verified => {
                    let view = &mut views.open[addressed?];
                    let desired = self
                        .properties
                        .as_ref()
                        .ok_or(WebError::Limit("unexpected user property status"))?
                        .revision;
                    if header.sequence > desired
                        || view
                            .property_observed
                            .is_some_and(|(doc, revision, applied)| {
                                header.generation < doc
                                    || (header.generation == doc
                                        && (header.sequence < revision
                                            || (header.sequence == revision
                                                && applied
                                                && header.nanos == 2)))
                            })
                    {
                        return Err(WebError::Limit("stale user property status"));
                    }
                    view.property_observed =
                        Some((header.generation, header.sequence, header.nanos == 1));
                }
                Kind::ViewClosed(view) if self.caps_verified => {
                    views.ids.released(view)?;
                    if let Some(worker) = &self.gpu_worker {
                        worker.release_view(view)?;
                    }
                }
                Kind::SoundMoved(view) if self.caps_verified => {
                    if !self.local_audio {
                        return Err(WebError::Limit("CEF sound moved without local audio"));
                    }
                    views.sound.confirm(view)?;
                    // Status and PCM use independent pipes: never rewind an epoch
                    // already consumed.
                    self.observe_pcm_epoch(header.generation);
                }
                Kind::GraphicsLost(_) if self.caps_verified => {
                    views.open[addressed?].graphics.lost(now);
                }
                Kind::RendererTerminated(view, termination) if self.caps_verified => {
                    if self.renderer_terminated.is_some()
                        || self.supervisor.final_reason().is_some()
                    {
                        return Err(WebError::Limit("unexpected CEF renderer termination"));
                    }
                    // The helper is stopping on its own; its Final decides recovery.
                    self.renderer_terminated = Some((view, termination));
                }
                Kind::Supervisor if self.caps_verified || reaped || retiring => {
                    if !self.caps_verified {
                        // A retiring or reaped launcher can still report counts in Final.
                        // Only verified Ready permits recovery.
                        self.supervisor
                            .bind(self.child.as_ref().ok_or(WebError::Stopped)?.id());
                    }
                    let (received, _) = clock();
                    if !retiring && self.deadline.is_some_and(|deadline| received >= deadline) {
                        return Err(WebError::Limit("CEF session deadline exceeded"));
                    }
                    self.leaving_since.get_or_insert(received);
                    self.supervisor.accept(header)?;
                    if self.supervisor.final_reason().is_some() {
                        self.capture_terminal_counts();
                    }
                }
                _ => return Err(WebError::Limit("invalid CEF status channel")),
            }
        }
        Ok(status_drained)
    }
    fn health_with_clock(
        &mut self,
        views: &mut Views,
        mut clock: impl FnMut() -> (Instant, u64),
    ) -> Result<(), WebError> {
        if let Some(error) = &self.terminal {
            return Err(WebError::Browser(error.clone()));
        }
        self.check_gpu_copy_protocol()?;
        self.drain_frames(views)?;
        self.drain_errors()?;
        self.open_systemd_events();
        let exited = self
            .child
            .as_mut()
            .map(Child::try_wait)
            .transpose()?
            .flatten();
        let (now, _) = clock();
        if self.deadline.is_some_and(|deadline| now >= deadline) {
            return Err(WebError::Limit("CEF session deadline exceeded"));
        }
        if exited.is_some() {
            self.capture_terminal_counts();
            self.leaving_since.get_or_insert(now);
        }
        let mut status_drained =
            self.drain_status(views, now, &mut clock, 4, exited.is_some(), false)?;
        let (now, kernel_now) = clock();
        if self.deadline.is_some_and(|deadline| now >= deadline) {
            return Err(WebError::Limit("CEF session deadline exceeded"));
        }
        if self.first_paint.is_none()
            && views
                .iter()
                .all(|view| view.activity.status() == crate::CefBrowserActivityStatus::Paused)
        {
            self.startup_paused_since_ns.get_or_insert(kernel_now);
        } else if let Some(since) = self.startup_paused_since_ns.take() {
            self.startup_deadline_ns = self
                .startup_deadline_ns
                .saturating_add(kernel_now.saturating_sub(since));
        }
        let startup_expired =
            self.startup_paused_since_ns.is_none() && kernel_now >= self.startup_deadline_ns;
        for view in views.iter_mut() {
            let expired = view
                .created_deadline_ns
                .map_or(startup_expired, |deadline| kernel_now >= deadline);
            if expired {
                // Readiness no longer bounds a pause sent before Ready: a paint
                // can precede Ready, which the host may then never observe.
                view.activity_clock_from.get_or_insert(now);
            }
        }
        let accelerated_startup_expired = startup_expired
            && self.gpu_worker.is_some()
            && self.first_paint.is_none()
            && !self.gpu_fallback_selected;
        let first_paint_expired = startup_expired && self.first_paint.is_none();
        let heartbeat_expired = self
            .last_ui_progress()
            .is_some_and(|last| now.duration_since(last) > PAGE_BUDGET);
        let timeout_pending = first_paint_expired || heartbeat_expired;
        let final_reason = self.supervisor.final_reason();
        if !status_drained
            && (final_reason.is_some() || timeout_pending || self.leaving_since.is_some())
        {
            // The last read can consume the entire queue. A writer can also
            // close while leaving more statuses than one poll reads.
            use rustix::event::{PollFd, PollFlags, Timespec, poll};
            let mut status = [PollFd::new(&self.output, PollFlags::IN | PollFlags::RDHUP)];
            poll(&mut status, Some(&Timespec::default())).map_err(std::io::Error::from)?;
            let events = status[0].revents();
            let hung_up = events.intersects(PollFlags::HUP | PollFlags::RDHUP);
            // A socket can be readable on EOF even with no bytes queued.
            status_drained = !events.contains(PollFlags::IN)
                || hung_up
                    && rustix::io::ioctl_fionread(&self.output).map_err(std::io::Error::from)? == 0;
            if hung_up {
                self.capture_terminal_counts();
                self.leaving_since.get_or_insert(now);
            }
        }
        if status_drained
            && !self.header_bytes.is_empty()
            && (final_reason.is_some() || exited.is_some())
        {
            return Err(WebError::Limit("partial CEF status at terminal outcome"));
        }
        if let Some(reason) = final_reason {
            // Producer reports child reaped, not whole-scope retirement. Only the
            // existing recovery worker may prove cleanup before launching again.
            let within_limits = self.host_within_limits();
            let (observed, _) = clock();
            if self.deadline.is_some_and(|deadline| observed >= deadline) {
                return Err(WebError::Limit("CEF session deadline exceeded"));
            }
            // The process is gone, so its stderr is complete: read why it ended.
            let _ = self.drain_errors();
            let gpu_exit = self.frame_path_failed();
            let reason = if self.renderer_terminated.is_some() && self.supervisor.exited_cleanly() {
                Some(CefRecoveryReason::RendererTerminated)
            } else {
                reason.or(gpu_exit.then_some(CefRecoveryReason::TransportDisconnected))
            };
            let Some(reason) = reason.filter(|_| self.caps_verified && within_limits) else {
                return Err(self.closed_error(views));
            };
            if !status_drained {
                return self.still_leaving(views, observed);
            }
            // A buffered Final cannot hide already queued PCM truncation. Keep
            // the original bounded parser work; an unfinished non-EOF packet is
            // pending, not automatically malformed or eligible for recreation.
            let drained = self.drain_pcm(views)?;
            let (observed, _) = clock();
            if self.deadline.is_some_and(|deadline| observed >= deadline) {
                return Err(WebError::Limit("CEF session deadline exceeded"));
            }
            if !drained || self.pcm_header.is_some() || !self.pcm_header_bytes.is_empty() {
                return self.still_leaving(views, observed);
            }
            self.recovery_reason = Some(reason);
            if gpu_exit {
                return Err(self.gpu_exit_error());
            }
            return Err(self.closed_error(views));
        }
        if let Some(status) = exited {
            // What it wrote before its end is still in the pipe. Nobody writes any more.
            if !status_drained {
                return self.still_leaving(views, now);
            }
            use std::os::unix::process::ExitStatusExt;
            if self.gpu_worker.is_some()
                && status.code() == Some(i32::from(cef_gpu_frames::FAILURE_EXIT_CODE))
            {
                // Only an accepted Final can authorize recovery from a GPU exit.
                self.drain_pcm(views)?;
                return Err(self.gpu_exit_error());
            }
            let mut reason = None;
            if self.caps_verified && self.host_within_limits() {
                if status
                    .code()
                    .is_some_and(|code| matches!(code, 134 | 137 | 139))
                    || status
                        .signal()
                        .is_some_and(|signal| matches!(signal, 6 | 9 | 11))
                {
                    reason = Some(CefRecoveryReason::ProcessExited);
                } else if status.success() {
                    reason = Some(CefRecoveryReason::TransportDisconnected);
                }
            }
            if let Some(reason) = reason
                && self.drain_pcm(views)?
                && self.pcm_header.is_none()
                && self.pcm_header_bytes.is_empty()
            {
                self.recovery_reason = Some(reason);
            }
            return Err(self.closed_error(views));
        }
        if self.leaving_since.is_some() {
            return self.still_leaving(views, now);
        }
        if timeout_pending
            && let Some(channel) = &self.frames
            && views
                .iter()
                .filter_map(|view| view.frames.as_ref())
                .all(|frames| frames.transport_eof(channel))
        {
            // poll_frame may be holding a canvas or about to hit a watchdog
            // before its receiver gets to read the closed peer.
            self.observe_frame_disconnect(now);
            return Ok(());
        }
        // Classify buffered supervisor facts before any outgoing command can
        // encounter a closed reader.
        let serviced = Instant::now();
        for view in views.iter_mut() {
            self.service_activity(view, serviced)?;
        }
        self.service_properties(views)?;
        if self.leaving_since.is_some() {
            return Ok(());
        }
        if exited.is_none() && now.duration_since(self.heartbeat_sent) >= Duration::from_millis(500)
        {
            let message = cef_ipc::heartbeat();
            match self
                .input
                .as_mut()
                .ok_or(WebError::Stopped)?
                .write(&message)
            {
                Ok(24) => self.heartbeat_sent = now,
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                Err(e) if e.kind() == ErrorKind::BrokenPipe => {
                    self.leaving_since.get_or_insert(now);
                }
                Err(e) => return Err(e.into()),
                _ => return Err(WebError::Limit("partial heartbeat control")),
            }
        }
        if self.leaving_since.is_some() {
            return Ok(());
        }
        self.lower_scope_limits(views, now)?;
        self.service_media(views, now)?;
        if self.leaving_since.is_some() {
            return Ok(());
        }
        let mut clean_accelerated_ipc = false;
        if accelerated_startup_expired && self.caps_verified {
            let pcm_drained = self.drain_pcm(views)?;
            if self.leaving_since.is_some() {
                // A clean EOF starts supervisor reconciliation, even when
                // the PCM parser has no partial record left to check.
                return Ok(());
            }
            let grace_deadline_ns = self
                .startup_deadline_ns
                .saturating_add(ACCELERATED_FIRST_PAINT_GRACE_NS);
            // The accelerated frame path holds exactly the launch view.
            let view = views.first_mut();
            if view.frames.is_some() && clock().1 < grace_deadline_ns {
                // A queued publication may resolve the deadline or prove a
                // protocol failure.
                // A staged paint holds the receiver's only canvas lease.
                if view.pending_paint.is_none()
                    && let Some(frame) = self.receive_frame(view)?
                {
                    self.record_paint_progress(view, &frame);
                    if view.accepts_paint(&frame) {
                        view.pending_paint = Some(frame);
                    } else {
                        self.recycle_paint(view, frame)?;
                    }
                    return Ok(());
                }
                if self.frame_transport_closed || view.paint_update_waiting() {
                    // The bounded receiver may need another poll to finish.
                    return Ok(());
                }
            }
            clean_accelerated_ipc = status_drained
                && self.header_bytes.is_empty()
                && pcm_drained
                && self.pcm_header.is_none()
                && self.pcm_header_bytes.is_empty();
        }
        if first_paint_expired {
            let accelerated = clean_accelerated_ipc && self.host_within_limits();
            return Err(self.first_paint_timeout_error(views, accelerated, clock));
        }
        if heartbeat_expired {
            if self.header_bytes.is_empty() && self.host_within_limits() {
                self.recovery_reason = Some(CefRecoveryReason::HeartbeatTimeout);
            }
            return Err(WebError::Browser(format!(
                "CEF UI heartbeat timeout (caps={}, initialized={}): {}",
                self.caps_verified,
                self.initialized(),
                self.product_error_context(views)
            )));
        }
        Ok(())
    }
    fn poll_inner(&mut self, views: &mut Views, at: usize) -> Result<CefPoll, WebError> {
        if self.child.is_none() {
            return Ok(CefPoll::Stopped);
        }
        self.health(views)?;
        let view = &mut views.open[at];
        // Health owns the disconnect window, including validation of the status
        // and PCM tails. A closed frame peer cannot open Ready.
        if !self.caps_verified
            || self.frame_transport_closed
            || self.gpu_fault.is_some()
            || self.supervisor.final_reason().is_some()
        {
            return Ok(CefPoll::Pending);
        }
        if let Some(frame) = view.pending_paint.take() {
            return Ok(CefPoll::Frame(frame));
        }
        Ok(self
            .receive_frame(view)?
            .map_or(CefPoll::Pending, CefPoll::Frame))
    }
    /// `heard`: the helper last reported `view` sounding; only its reply carries a
    /// PCM epoch.
    fn accept_activity(
        &mut self,
        view: &mut View,
        heard: bool,
        reply: crate::cef_activity::Reply,
    ) -> Result<(), WebError> {
        if !heard && reply.pcm_epoch != 0 {
            return Err(WebError::Limit(
                "CEF view that does not sound answered activity with a PCM epoch",
            ));
        }
        view.activity.acknowledge(reply)?;
        if reply.paused
            && let Some(worker) = &self.gpu_worker
        {
            worker.forget_sources(view.id);
        }
        // A pause ACK proves the helper published Ready even if the ordered
        // frame channel has not delivered the barrier to the host yet.
        let now = Instant::now();
        view.activity_clock_from.get_or_insert(now);
        if heard {
            self.pcm.clear();
            self.pcm_frames = 0;
            // Status and PCM use independent pipes. Never rewind a new epoch already
            // consumed/discarded while pending before this applied ACK arrived.
            self.observe_pcm_epoch(reply.pcm_epoch);
        }
        self.spectrum_sent = None;
        self.service_activity(view, now)
    }
    fn product_error_context(&self, views: &Views) -> String {
        error_context(
            crate::cef_metrics::enabled(),
            || self.diagnostics(views),
            || {
                let mut caps = String::new();
                self.stop_diagnostics.append_unverified(&mut caps);
                compact_trace_error_context(
                    &self.diagnostics,
                    &caps,
                    self.caps_verified,
                    self.initialized(),
                    self.stderr_eof,
                    self.diagnostic_tail_discarded,
                )
            },
        )
    }
    /// Waits for the supervisor to tell the end of a browser that goes. Its exit or its
    /// Final says that; the limit only says that the browser hangs.
    fn still_leaving(&mut self, views: &Views, now: Instant) -> Result<(), WebError> {
        let since = *self.leaving_since.get_or_insert(now);
        if now.saturating_duration_since(since) < cef_caps::LEAVING_LIMIT {
            return Ok(());
        }
        Err(self.closed_error(views))
    }
    fn closed_error(&self, views: &Views) -> WebError {
        if let Some(fault) = &self.gpu_fault {
            return cef_gpu_frames::failure(fault);
        }
        if let Some((view, termination)) = self.renderer_terminated {
            return WebError::Browser(format!(
                "CEF renderer of view {} {termination}; {}{}",
                view.get(),
                given_up(&self.diagnostics),
                self.product_error_context(views)
            ));
        }
        WebError::Browser(format!(
            "CEF helper closed IPC during header/payload; {}",
            self.product_error_context(views)
        ))
    }
    fn first_paint_timeout_error(
        &mut self,
        views: &Views,
        accelerated: bool,
        clock: impl FnOnce() -> (Instant, u64),
    ) -> WebError {
        let _ = self.drain_errors();
        let tail = first_paint_stderr_tail(&self.diagnostics);
        let reason = format!(
            "CEF authored first paint timeout; stderr_tail=\"{tail}\"; {}",
            self.product_error_context(views)
        );
        if accelerated {
            let (observed, _) = clock();
            if self.deadline.is_some_and(|deadline| observed >= deadline) {
                return WebError::Limit("CEF session deadline exceeded");
            }
            self.recovery_reason = Some(CefRecoveryReason::AcceleratedStartupTimeout);
            return cef_gpu_frames::failure(reason);
        }
        WebError::Browser(reason)
    }
    fn record_paint_progress(&mut self, view: &View, frame: &OwnedPaint) {
        // A fresh paint proves startup progress even while presentation is paused.
        if view.paint_proves_progress(frame) {
            self.first_paint.get_or_insert_with(Instant::now);
        }
    }
    // True: available input reached EOF/WouldBlock (partial fields remain explicit).
    // False: the existing bounded parser work ended; more input may be queued.
    fn drain_pcm(&mut self, views: &Views) -> Result<bool, WebError> {
        if self.pcm_output.is_none() || (self.scope().is_some() && !self.caps_verified) {
            return Ok(true);
        }
        for _ in 0..16 {
            if self.pcm_header.is_none() {
                let needed = HEADER_BYTES - self.pcm_header_bytes.len();
                let mut bytes = [0; HEADER_BYTES];
                match self
                    .pcm_output
                    .as_mut()
                    .ok_or(WebError::Stopped)?
                    .read(&mut bytes[..needed])
                {
                    Ok(0) if self.pcm_header_bytes.is_empty() && self.pcm_payload.is_empty() => {
                        // A poll can cross the delivery deadline after health
                        // reads the status pipe. Recheck Final before classifying.
                        self.leaving_since.get_or_insert_with(Instant::now);
                        return Ok(true);
                    }
                    Ok(0) => return Err(WebError::Limit("truncated CEF PCM header")),
                    Ok(count) => self.pcm_header_bytes.extend_from_slice(&bytes[..count]),
                    Err(error) if error.kind() == ErrorKind::WouldBlock => return Ok(true),
                    Err(error) => return Err(error.into()),
                }
                if self.pcm_header_bytes.len() != HEADER_BYTES {
                    continue;
                }
                let mut bytes = [0; HEADER_BYTES];
                bytes.copy_from_slice(&self.pcm_header_bytes);
                self.pcm_header_bytes.clear();
                let header = Header::decode(&bytes)?;
                if header.kind != Kind::Pcm {
                    return Err(WebError::Browser(
                        "non-PCM message on dedicated audio pipe".into(),
                    ));
                }
                self.pcm_payload = Vec::with_capacity(header.payload as usize);
                self.pcm_header = Some(header);
            }
            let header = self
                .pcm_header
                .ok_or(WebError::Limit("missing PCM header"))?;
            // While a `WLSV` is unconfirmed a newer epoch may be the moved sound's.
            // The PCM and status channels are independent, so its packets can
            // overtake the status that names its view: they wait for that status
            // while the helper's statuses can still come. Once the helper is
            // disconnected or its Final observed no status follows, and the PCM
            // drains under the view last confirmed.
            if header.generation > self.pcm_generation
                && !views.sound.moving.is_empty()
                && self.leaving_since.is_none()
                && self.supervisor.final_reason().is_none()
            {
                return Ok(true);
            }
            let remaining = header.payload as usize - self.pcm_payload.len();
            let mut bytes = [0; 32768];
            match self
                .pcm_output
                .as_mut()
                .ok_or(WebError::Stopped)?
                .read(&mut bytes[..remaining.min(32768)])
            {
                Ok(0) => return Err(self.closed_error(views)),
                Ok(count) => self.pcm_payload.extend_from_slice(&bytes[..count]),
                Err(error) if error.kind() == ErrorKind::WouldBlock => return Ok(true),
                Err(error) => return Err(error.into()),
            }
            if self.pcm_payload.len() == header.payload as usize {
                self.pcm_header.take();
                self.accept_pcm(views, header)?;
            }
        }
        Ok(false)
    }
    fn accept_pcm(&mut self, views: &Views, header: Header) -> Result<(), WebError> {
        if !self.local_audio {
            return Err(WebError::Browser(
                "unsolicited PCM without audio capability".into(),
            ));
        }
        if header.generation < self.pcm_generation {
            self.pcm_payload.clear();
            return Ok(());
        }
        self.observe_pcm_epoch(header.generation);
        if header.sequence != self.pcm_packet_sequence {
            return Err(WebError::Limit("CEF PCM packet sequence discontinuity"));
        }
        let expected_nanos = crate::audio::pcm_nanos(self.pcm_received_frames)?;
        if header.nanos != expected_nanos {
            return Err(WebError::Limit("CEF PCM sample timeline discontinuity"));
        }
        let frames = header.height as usize;
        let mut samples = Vec::with_capacity(frames * 2);
        for bytes in self.pcm_payload.as_chunks::<4>().0 {
            let sample = f32::from_le_bytes(*bytes);
            if !sample.is_finite() || !(-1.0..=1.0).contains(&sample) {
                return Err(WebError::Limit("invalid normalized CEF PCM sample"));
            }
            samples.push(sample);
        }
        self.pcm_payload.clear();
        if self.pcm_frames + frames > 9600 || self.pcm.len() >= 64 {
            // The consumer fell behind: the backlog goes, and the timestamp of
            // the next chunk jumps over it.
            self.pcm.clear();
            self.pcm_frames = 0;
            self.pcm_emitted_frames = self.pcm_received_frames;
        }
        self.pcm_frames += frames;
        self.pcm_received_frames = self
            .pcm_received_frames
            .checked_add(frames as u64)
            .ok_or(WebError::Limit("PCM received frame overflow"))?;
        self.pcm_packet_sequence = header
            .sequence
            .checked_add(1)
            .ok_or(WebError::Limit("PCM packet sequence exhausted"))?;
        if views.audible().is_some_and(|view| {
            view.activity.active() && header.generation >= view.activity.pcm_epoch
        }) {
            self.pcm.push_back(PcmPacket {
                header,
                samples,
                offset: 0,
            });
        } else {
            self.pcm_frames -= frames;
            self.pcm_emitted_frames = self.pcm_received_frames;
        }
        Ok(())
    }
}
impl View {
    /// A view just opened, the launch view and every created one alike: its
    /// first generation of `epoch`, an empty frame stream, the retained
    /// properties and media snapshot to deliver, and active.
    fn opened(
        id: crate::CefViewId,
        (instance, epoch): (crate::CefInstanceId, u64),
        viewport: CefViewport,
        created_deadline_ns: Option<u64>,
        properties: Option<&RetainedProperties>,
        media: &crate::CefMediaSnapshot,
    ) -> Result<Self, WebError> {
        let generation = (epoch << 32) | 1;
        let mut sender = crate::cef_media_wire::Sender::default();
        sender.offer(media.clone())?;
        Ok(Self {
            id,
            created_deadline_ns,
            generation,
            viewport,
            frames: Some(crate::cef_frames::FrameReceiver::with_identity(
                epoch, instance, id, generation,
            )),
            pending_paint: None,
            property_transfer: properties.map(|properties| {
                crate::cef_property_wire::Transfer::new(
                    properties.revision,
                    std::sync::Arc::clone(&properties.snapshot),
                )
            }),
            property_observed: None,
            media: sender,
            activity: crate::cef_activity::Host::default(),
            activity_clock_from: None,
            pointer: crate::cef_pointer::Queue::default(),
            graphics: crate::cef_graphics_loss::PageGraphics::default(),
        })
    }
    /// Polls the frame stream; a closed transport is returned to the instance.
    fn receive_frame(
        &mut self,
        channel: &crate::cef_frames::FrameChannel,
    ) -> Result<Option<OwnedPaint>, WebError> {
        let frames = self.frames.as_mut().ok_or(WebError::Stopped)?;
        let frame = frames.poll(channel, self.generation, self.viewport.physical_size())?;
        if frame.is_some()
            && matches!(
                frames.document_state(),
                crate::CefDocumentState::Ready { .. }
            )
        {
            self.activity_clock_from.get_or_insert_with(Instant::now);
        }
        Ok(frame)
    }
    /// Returns a lease; a closed transport is returned to the instance.
    fn recycle_paint(
        &mut self,
        channel: &crate::cef_frames::FrameChannel,
        paint: OwnedPaint,
    ) -> Result<(), WebError> {
        let Some(receiver) = self.frames.as_mut() else {
            return Ok(());
        };
        receiver.recycle(channel, paint)
    }
    fn activation_state(&self, document: &crate::CefDocumentState) -> crate::CefActivationState {
        if !matches!(document, crate::CefDocumentState::Ready { .. }) {
            return crate::CefActivationState::Pending(Some(document.identity()));
        }
        self.frames.as_ref().map_or(
            crate::CefActivationState::Pending(None),
            crate::cef_frames::FrameReceiver::activation_state,
        )
    }
    fn paint_update_waiting(&self) -> bool {
        self.frames
            .as_ref()
            .is_some_and(crate::cef_frames::FrameReceiver::update_waiting)
    }
    fn paint_proves_progress(&self, frame: &OwnedPaint) -> bool {
        frame.generation == self.generation && frame.sequence > self.activity.paint_floor
    }
    fn accepts_paint(&self, frame: &OwnedPaint) -> bool {
        self.activity.active() && self.paint_proves_progress(frame)
    }
}
impl Drop for CefInstance {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn trace_product_error_context_keeps_positive_fault_and_omits_only_embedded_copy() {
        let mut raw = b"Fontconfig warning: first unique warning\nFontconfig warning: another unique warning\n".repeat(100);
        raw.extend_from_slice(b"CEF audio-ticket timeout page=2:1 serial=1 send=Some(Called) delivery=UNKNOWN\nCEF helper: web probe limit: renderer audio ACK timeout\n");
        let original = raw.clone();
        let context = compact_trace_error_context(
            &raw,
            "unverified_caps_stop_first=reason=running\nunverified_caps_stop_final=reason=normal_stop\n",
            true,
            true,
            false,
            17,
        );
        assert!(context.len() <= 2048);
        assert!(context.contains("page=2:1 serial=1"));
        assert!(context.contains("renderer audio ACK timeout"));
        assert!(context.contains("caps_verified=true"));
        assert!(context.contains("stderr_complete_observed=false"));
        assert!(context.contains("tail_discarded_bytes=17"));
        assert!(context.contains("omitted_raw_bytes="));
        assert!(!context.contains("Fontconfig warning"));
        assert!(context.contains("reason=running"));
        assert!(context.contains("reason=normal_stop"));
        let old = "unverified_caps_stop_first=full\nraw warnings\n";
        assert_eq!(
            error_context(
                false,
                || old.to_owned(),
                || panic!("traceOFF compact branch must not run")
            ),
            old
        );
        assert_eq!(
            error_context(
                true,
                || panic!("traceON full duplicate must not be rendered"),
                || context.clone()
            ),
            context
        );
        assert_eq!(
            raw, original,
            "full retained diagnostic bytes never modified"
        );
        let unknown =
            compact_trace_error_context(b"only other warnings", "", false, false, true, 0);
        assert!(unknown.contains("positive_fault=false"));
        assert!(unknown.contains("missing_fault_is_unknown=true"));
        let mut hostile = b"CEF helper: ".to_vec();
        hostile.extend_from_slice(&[0; 65500]);
        let context = compact_trace_error_context(
            &hostile,
            &format!(
                "unverified_caps_stop_first={}\nunverified_caps_stop_final={}\n",
                "x".repeat(512),
                "y".repeat(512)
            ),
            false,
            false,
            false,
            0,
        );
        assert!(context.len() <= 2048);
        assert!(!context.chars().any(char::is_control));
        assert!(context.contains("selected_text_truncated=true"));
        // Fatal budget256:12 ASCII prefix bytes then61 NUL escapes (4 bytes
        // each) consume73 source bytes exactly; caps budget256 likewise.
        let mut escaped_raw = b"CEF helper: ".to_vec();
        escaped_raw.extend_from_slice(&[0; 100]);
        escaped_raw.push(255);
        let caps_prefix = "unverified_caps_stop_first=";
        let caps = format!("{caps_prefix}{}", "\0".repeat(100));
        let escaped = compact_trace_error_context(&escaped_raw, &caps, false, false, false, 0);
        assert!(escaped.contains(&format!("omitted_raw_bytes={} ", escaped_raw.len() - 73)));
        let caps_consumed = caps_prefix.len() + (256 - caps_prefix.len()) / 4;
        assert!(escaped.contains(&format!(
            "caps_omitted_bytes={} ",
            caps.len() - caps_consumed
        )));
        let invalid = compact_trace_error_context(b"CEF helper: \xff", "", false, false, false, 0);
        assert!(invalid.contains("\\xff"));
        assert!(!invalid.chars().any(char::is_control));
    }

    use super::*;

    #[test]
    fn first_paint_timeout_includes_helper_diagnostics() {
        use std::os::unix::net::UnixStream;

        let mut session = CefInstance::inert();
        session.instance.terminal = None;
        session.instance.first_paint = None;
        let (_status_writer, status_reader) = UnixStream::pair().expect("fixture status socket");
        status_reader
            .set_nonblocking(true)
            .expect("nonblocking status socket");
        session.instance.output = File::from(OwnedFd::from(status_reader));
        session.instance.input = Some(
            File::options()
                .write(true)
                .open("/dev/null")
                .expect("fixture control sink"),
        );
        let warning = "Chromium warning: earlier helper stderr line\n";
        session.instance.diagnostics = warning.repeat(128).into_bytes();
        assert!(session.instance.diagnostics.len() >= 4096);
        let marker = "CEF helper: renderer terminated out of memory [first-paint-tail-marker]";
        session
            .instance
            .diagnostics
            .extend_from_slice(marker.as_bytes());
        session.instance.diagnostics.push(b'\n');

        let now = session.instance.started + Duration::from_secs(31);
        let error = session
            .instance
            .health_with_clock(&mut session.views, || {
                (now, Duration::from_secs(31).as_nanos() as u64)
            })
            .expect_err("uninitialized session must report the first-paint timeout");
        let WebError::Browser(message) = &error else {
            panic!("expected a browser error, got {error}");
        };
        let (tail, context) = message
            .strip_prefix("CEF authored first paint timeout; stderr_tail=\"")
            .and_then(|text| text.split_once("\"; "))
            .expect("first-paint timeout carries a stderr tail before the context");
        assert!(tail.ends_with(&format!("{marker}\\n")), "{tail}");
        assert!(!tail.chars().any(char::is_control), "{tail:?}");
        let wrapped = format!("presenter update: invalid render input: {error}");
        let visible: String = wrapped.chars().take(1024).collect();
        assert!(visible.contains(marker), "{visible}");
        if crate::cef_metrics::enabled() {
            assert!(context.starts_with("CEF trace-error-context"), "{context}");
        } else {
            assert!(context.contains(&warning.repeat(128)), "{context}");
        }
    }

    #[test]
    fn first_paint_stderr_tail_caps_escaped_bytes_at_a_utf8_boundary() {
        let raw = format!("{}!", "é".repeat(500));
        let tail = first_paint_stderr_tail(raw.as_bytes());
        assert!(
            tail.len() <= 480,
            "the escaped suffix exceeded its budget: {tail}"
        );
        assert_eq!(tail, format!("{}!", "\\xc3\\xa9".repeat(59)));
        assert_eq!(first_paint_stderr_tail(&[0x80; 128]), "\\x80".repeat(120));
        assert_eq!(first_paint_stderr_tail(b""), "");
    }

    fn unexecuted_config() -> CefConfig {
        CefConfig {
            helper: PathBuf::from("not-executed"),
            runtime: PathBuf::from("not-loaded"),
            lifetime: CefLifetime::Continuous,
            timezone: "UTC".into(),
            local_audio: false,
            contained_service: false,
            contained_parent: None,
            frame_rate: 30,
            properties: None,
            hardware: None,
            gpu_frames: GpuFrameConfig::default(),
            tools: crate::cef_tools::CefTools::unexecuted(),
            injected_fault: None,
        }
    }

    /// A valid generation parent requires contained mode and survives cloning.
    #[test]
    fn contained_service_parent_is_validated_and_retained() {
        for parent in ["../other", "manager", "cgroup.procs", &"a".repeat(65)] {
            assert!(matches!(
                unexecuted_config().with_contained_service_beneath(parent),
                Err(WebError::IsolationUnavailable(_))
            ));
        }
        let parent = "web-12-0011223344556677";
        let config = unexecuted_config()
            .with_contained_service_beneath(parent)
            .unwrap();
        let recreated = config.clone().with_contained_service();
        assert!(config.contained_service && recreated.contained_service);
        assert_eq!(recreated.contained_parent.as_deref(), Some(parent));
    }

    #[test]
    fn frame_rate_bounds_and_recovery_recipe_preserve_helper_argument() {
        for bad in [0, 241, u32::MAX] {
            assert!(validate_frame_rate(bad).is_err());
        }
        for fps in [1, 15, 60, 180, 240] {
            assert_eq!(validate_frame_rate(fps).unwrap(), fps);
            let config = unexecuted_config().with_contained_service();
            assert!(
                config.clone().contained_service,
                "recreation recipe retains the mandatory containment policy"
            );
            assert_eq!(config.frame_rate_argument(), "--wlr-fps=30");
            assert!(config.clone().with_frame_rate(0).is_err());
            let recipe = LaunchRecipe {
                instance: crate::CefInstanceId::fresh().unwrap(),
                config: config.with_frame_rate(fps).unwrap(),
                root: std::sync::Arc::new(File::open("/dev/null").unwrap()),
                entry: "not-opened.html".into(),
                pointer_ordinal: 0,
            };
            // The immutable recipe is intentionally cloned because recovery owns
            // its own retained configuration/root for a later launch.
            let recovered = recipe.clone();
            assert_eq!(
                recovered.instance, recipe.instance,
                "recovery retains logical host session identity"
            );
            assert_eq!(
                recovered.config.frame_rate_argument(),
                format!("--wlr-fps={fps}")
            );
            assert!(recovered.config.clone().with_frame_rate(241).is_err());
        }
    }

    fn descendants(pid: u32, pids: &mut Vec<u32>) {
        if let Ok(children) = std::fs::read_to_string(format!("/proc/{pid}/task/{pid}/children")) {
            for child in children
                .split_whitespace()
                .filter_map(|value| value.parse::<u32>().ok())
            {
                pids.push(child);
                descendants(child, pids);
            }
        }
    }
    fn live(pid: u32) -> bool {
        std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
            !stat
                .rsplit_once(") ")
                .is_some_and(|(_, data)| data.starts_with('Z'))
        })
    }
    fn assert_dead(pids: &[u32]) {
        let until = Instant::now() + Duration::from_secs(2);
        while pids.iter().any(|pid| live(*pid)) {
            assert!(
                Instant::now() < until,
                "CEF owned tree still executing: {pids:?}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    fn configuration() -> CefConfig {
        let helper = std::env::var_os("WLR_CEF_HELPER")
            .expect("set WLR_CEF_HELPER to built dedicated binary");
        let runtime = std::env::var_os("WLR_CEF_RUNTIME")
            .expect("set WLR_CEF_RUNTIME to exact CEF158 directory");
        CefConfig::new(Path::new(&helper), Path::new(&runtime)).expect("explicit helper/runtime")
    }
    /// The first-party timed red/green page as a rooted project.
    fn timed_project() -> WebAssets {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/web/timed");
        WebAssets::open(&root, "index.html").expect("first-party timed project")
    }
    fn snapshot(session: &CefInstance) -> Vec<u32> {
        let pid = session
            .instance
            .child
            .as_ref()
            .expect("owned supervisor")
            .id();
        let mut pids = vec![pid];
        descendants(pid, &mut pids);
        pids
    }

    #[test]
    #[ignore = "requires explicit WLR_CEF_HELPER/WLR_CEF_RUNTIME and Linux CEF sandbox"]
    fn cef_renderer_sandbox_tree_profile_and_clean_stop() {
        let mut session = CefInstance::launch_project(
            &configuration(),
            timed_project(),
            Viewport::new(128, 96).expect("viewport"),
        )
        .expect("launch");
        let until = Instant::now() + Duration::from_secs(8);
        loop {
            assert!(Instant::now() < until, "initial OnPaint");
            if matches!(
                session
                    .view_mut(crate::CefViewId::FIRST)
                    .unwrap()
                    .poll_frame()
                    .expect("paint transport"),
                CefPoll::Frame(_)
            ) {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let pids = snapshot(&session);
        // Embedded CEF leaves its process comm as the helper executable. Renderer
        // workers are identified by their compositor task, unlike the GPU process's
        // VizCompositorTh; their sandbox state is then checked independently.
        let renderer = pids
            .iter()
            .find(|pid| {
                std::fs::read_dir(format!("/proc/{pid}/task"))
                    .into_iter()
                    .flatten()
                    .filter_map(Result::ok)
                    .any(|entry| {
                        std::fs::read_to_string(entry.path().join("comm"))
                            .is_ok_and(|name| name.trim() == "Compositor")
                    })
            })
            .copied()
            .expect("CEF renderer compositor worker");
        let status = std::fs::read_to_string(format!("/proc/{renderer}/status"))
            .expect("renderer proc status");
        assert!(
            status.lines().any(|line| line == "Seccomp:\t2"),
            "renderer seccomp filter active"
        );
        assert!(
            status.lines().any(|line| line == "NoNewPrivs:\t1"),
            "renderer cannot acquire new privileges"
        );
        let namespace_depth = status
            .lines()
            .find(|line| line.starts_with("NSpid:"))
            .expect("NSpid")
            .split_whitespace()
            .count()
            - 1;
        assert!(
            namespace_depth >= 3,
            "renderer has inner PID namespace in addition to outer bubblewrap: {namespace_depth}"
        );
        let command =
            std::fs::read(format!("/proc/{renderer}/cmdline")).expect("renderer command line");
        assert!(
            !command
                .windows(b"--no-sandbox".len())
                .any(|part| part == b"--no-sandbox"),
            "renderer sandbox never disabled"
        );
        let profile = pids
            .iter()
            .map(|pid| PathBuf::from(format!("/proc/{pid}/root/tmp/cef-profile")))
            .find(|path| path.is_dir())
            .expect("private CEF tmpfs profile");
        eprintln!(
            "CEF renderer sandbox PASS: seccomp2 nnp1 pidnamespace_depth{namespace_depth}; owned_tree_processes{}",
            pids.len()
        );
        session.stop().expect("clean stop");
        assert_dead(&pids);
        assert!(!profile.exists(), "private profile removed");
        assert!(
            !Path::new(&format!("/proc/{}", pids[0])).exists(),
            "owned supervisor reaped"
        );
    }
    /// Services the instance until `view` paints and recycles that paint.
    fn painted(session: &mut CefInstance, view: crate::CefViewId, until: Instant) {
        loop {
            assert!(
                Instant::now() < until,
                "paint of view {}: {}",
                view.get(),
                session.diagnostics()
            );
            let mut page = session.view_mut(view).expect("open view");
            match page.poll_frame().expect("paint transport") {
                CefPoll::Frame(frame) => {
                    page.recycle_paint(frame).expect("return canvas");
                    return;
                }
                CefPoll::Pending => std::thread::sleep(Duration::from_millis(2)),
                CefPoll::Stopped => panic!("stopped before a paint of view {}", view.get()),
            }
        }
    }
    #[test]
    #[ignore = "requires explicit WLR_CEF_HELPER/WLR_CEF_RUNTIME and Linux CEF sandbox"]
    fn renderer_crash_of_one_view_recovers_the_instance() {
        let mut owner = Some(
            CefInstance::launch_project(
                &configuration(),
                timed_project(),
                Viewport::new(128, 96).expect("viewport"),
            )
            .expect("launch"),
        );
        let session = owner.as_mut().unwrap();
        let until = Instant::now() + Duration::from_secs(15);
        painted(session, crate::CefViewId::FIRST, until);
        let second = session
            .create_view(crate::CefViewport::new([96, 64], 120).unwrap())
            .expect("second view");
        painted(session, second, until);
        // Only a renderer of this instance's own process tree is killed. Renderers
        // forked from the zygote keep its command line; their compositor task names
        // them (see `cef_renderer_sandbox_tree_profile_and_clean_stop`).
        let renderer = snapshot(session)
            .into_iter()
            .find(|pid| {
                std::fs::read_dir(format!("/proc/{pid}/task"))
                    .into_iter()
                    .flatten()
                    .filter_map(Result::ok)
                    .any(|entry| {
                        std::fs::read_to_string(entry.path().join("comm"))
                            .is_ok_and(|name| name.trim() == "Compositor")
                    })
            })
            .expect("a CEF renderer of the instance");
        rustix::process::kill_process(
            rustix::process::Pid::from_raw(renderer as i32).expect("renderer pid"),
            rustix::process::Signal::KILL,
        )
        .expect("kill the renderer");
        let until = Instant::now() + Duration::from_secs(5);
        while session.recovery_reason() != Some(CefRecoveryReason::RendererTerminated) {
            assert!(
                Instant::now() < until,
                "renderer termination recovers the instance; reason {:?}; {}",
                session.recovery_reason(),
                session.diagnostics()
            );
            match session
                .view_mut(crate::CefViewId::FIRST)
                .expect("first view")
                .poll_frame()
            {
                Ok(CefPoll::Frame(frame)) => session
                    .view_mut(crate::CefViewId::FIRST)
                    .unwrap()
                    .recycle_paint(frame)
                    .expect("return canvas"),
                Ok(_) | Err(_) => std::thread::sleep(Duration::from_millis(2)),
            }
        }
        let mut recovery = CefRecovery::recreate(&mut owner).expect("recreate");
        let until = Instant::now() + Duration::from_secs(15);
        let mut session = loop {
            match recovery.poll().expect("recovery") {
                CefRecoveryPoll::Pending => {
                    assert!(Instant::now() < until, "bounded recreation");
                    std::thread::sleep(Duration::from_millis(2));
                }
                CefRecoveryPoll::Ready(session) => break *session,
                other => panic!("unexpected {other:?}; {:?}", recovery.failure()),
            }
        };
        assert_eq!(
            session.view_ids().collect::<Vec<_>>(),
            [crate::CefViewId::FIRST],
            "the recreated instance opens one view"
        );
        painted(&mut session, crate::CefViewId::FIRST, until);
        session.stop().expect("clean stop");
    }
    /// Pauses the page `entry` once it paints and asks it to resume.
    fn resuming(entry: &str) -> CefInstance {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/web/slow-resume");
        let config = configuration()
            .with_lifetime(CefLifetime::Continuous)
            .expect("continuous");
        let mut session = CefInstance::launch_project(
            &config,
            WebAssets::open(&root, entry).expect("first-party page"),
            Viewport::new(128, 96).expect("viewport"),
        )
        .expect("launch");
        painted(
            &mut session,
            crate::CefViewId::FIRST,
            Instant::now() + CEF_FIRST_PAINT_BUDGET,
        );
        for (request, applied) in [
            (
                crate::CefBrowserActivity::Paused,
                Some(crate::CefBrowserActivityStatus::Paused),
            ),
            (crate::CefBrowserActivity::Active, None),
        ] {
            let mut page = session.view_mut(crate::CefViewId::FIRST).unwrap();
            page.request_browser_activity(request).expect("request");
            if let Some(applied) = applied {
                until_activity(&mut session, applied).expect("pause");
            }
        }
        session
    }
    /// Services the page until its activity is `applied`; the error that ends it.
    fn until_activity(
        session: &mut CefInstance,
        applied: crate::CefBrowserActivityStatus,
    ) -> Result<(), WebError> {
        let until = Instant::now() + crate::cef_activity::ACK_BUDGET;
        loop {
            let mut page = session.view_mut(crate::CefViewId::FIRST).unwrap();
            if let CefPoll::Frame(frame) = page.poll_frame()? {
                page.recycle_paint(frame)?;
            }
            let page = session.view(crate::CefViewId::FIRST).unwrap();
            if page.browser_activity()? == applied {
                return Ok(());
            }
            assert!(Instant::now() < until, "{}", session.diagnostics());
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    #[test]
    #[ignore = "requires explicit WLR_CEF_HELPER/WLR_CEF_RUNTIME and Linux CEF sandbox"]
    fn a_page_that_resumes_late_goes_on_in_its_browser() {
        let mut session = resuming("index.html");
        let since = Instant::now();
        until_activity(&mut session, crate::CefBrowserActivityStatus::Active)
            .unwrap_or_else(|error| panic!("{:?}: {error}", session.recovery_reason()));
        assert!(since.elapsed() >= Duration::from_secs(5), "it was late");
        painted(
            &mut session,
            crate::CefViewId::FIRST,
            Instant::now() + CEF_FIRST_PAINT_BUDGET,
        );
        session.stop().expect("clean stop");
    }
    /// The browser process of `session`: the one that started the zygotes.
    fn browser(session: &CefInstance) -> u32 {
        snapshot(session)
            .into_iter()
            .find(|pid| {
                let mut children = Vec::new();
                descendants(*pid, &mut children);
                children.iter().any(|child| {
                    std::fs::read_to_string(format!("/proc/{child}/status"))
                        .is_ok_and(|status| status.contains(&format!("\nPPid:\t{pid}\n")))
                        && std::fs::read_to_string(format!("/proc/{child}/cmdline"))
                            .is_ok_and(|line| line.contains("--type=zygote"))
                })
            })
            .expect("the browser runs its zygotes")
    }
    fn signal(pid: u32, signal: rustix::process::Signal) {
        let pid = rustix::process::Pid::from_raw(i32::try_from(pid).unwrap()).unwrap();
        rustix::process::kill_process(pid, signal).expect("signal the owned browser");
    }
    /// Services the page for `time`; the error that ends it.
    fn serviced(session: &mut CefInstance, time: Duration) -> Result<(), WebError> {
        let until = Instant::now() + time;
        while Instant::now() < until {
            let mut page = session.view_mut(crate::CefViewId::FIRST).unwrap();
            if let CefPoll::Frame(frame) = page.poll_frame()? {
                page.recycle_paint(frame)?;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        Ok(())
    }
    fn running() -> CefInstance {
        let config = configuration()
            .with_lifetime(CefLifetime::Continuous)
            .expect("continuous");
        let viewport = Viewport::new(128, 96).expect("viewport");
        let mut session =
            CefInstance::launch_project(&config, timed_project(), viewport).expect("launch");
        let until = Instant::now() + CEF_FIRST_PAINT_BUDGET;
        painted(&mut session, crate::CefViewId::FIRST, until);
        session
    }
    /// A busy machine keeps the browser's main thread from running for ten seconds. Nothing
    /// is given up: the same browser then takes the pause and the resume it was asked for.
    #[test]
    #[ignore = "requires explicit WLR_CEF_HELPER/WLR_CEF_RUNTIME and Linux CEF sandbox"]
    fn a_browser_silent_for_ten_seconds_goes_on() {
        let mut session = running();
        let pid = browser(&session);
        signal(pid, rustix::process::Signal::STOP);
        session
            .view_mut(crate::CefViewId::FIRST)
            .unwrap()
            .request_browser_activity(crate::CefBrowserActivity::Paused)
            .expect("request");
        let silent = serviced(&mut session, Duration::from_secs(10));
        signal(pid, rustix::process::Signal::CONT);
        silent.unwrap_or_else(|error| panic!("{:?}: {error}", session.recovery_reason()));
        until_activity(&mut session, crate::CefBrowserActivityStatus::Paused).expect("pause");
        session
            .view_mut(crate::CefViewId::FIRST)
            .unwrap()
            .request_browser_activity(crate::CefBrowserActivity::Active)
            .expect("request");
        until_activity(&mut session, crate::CefBrowserActivityStatus::Active).expect("resume");
        painted(
            &mut session,
            crate::CefViewId::FIRST,
            Instant::now() + CEF_FIRST_PAINT_BUDGET,
        );
        assert_eq!(browser(&session), pid, "the same browser");
        session.stop().expect("clean stop");
    }
    /// A browser that hangs for good is given up once the budget is over, and may be started
    /// again. Stopping one never waits for that.
    #[test]
    #[ignore = "requires explicit WLR_CEF_HELPER/WLR_CEF_RUNTIME and Linux CEF sandbox"]
    fn a_hung_browser_is_given_up_after_the_page_budget_and_stops_at_once() {
        for given_up in [false, true] {
            let mut session = running();
            let tree = snapshot(&session);
            signal(browser(&session), rustix::process::Signal::STOP);
            let hung = Instant::now();
            if given_up {
                let error = serviced(&mut session, PAGE_BUDGET + Duration::from_secs(5))
                    .expect_err("a hung browser is given up");
                let after = hung.elapsed();
                assert!(after > PAGE_BUDGET - Duration::from_secs(2), "{after:?}");
                assert_eq!(
                    session.recovery_reason(),
                    Some(CefRecoveryReason::HeartbeatTimeout),
                    "{error}"
                );
            } else {
                serviced(&mut session, Duration::from_secs(1)).expect("not judged yet");
            }
            let stopping = Instant::now();
            session.stop().expect("clean stop");
            assert!(stopping.elapsed() < Duration::from_secs(3));
            assert_dead(&tree);
        }
    }
    #[test]
    #[ignore = "requires explicit WLR_CEF_HELPER/WLR_CEF_RUNTIME and Linux CEF sandbox"]
    fn a_page_that_never_resumes_gets_a_new_browser() {
        let mut session = resuming("stuck.html");
        let error = until_activity(&mut session, crate::CefBrowserActivityStatus::Active)
            .expect_err("a stuck page is given up");
        assert!(session.recovery_reason().is_some(), "{error}");
        let mut owner = Some(session);
        let mut recovery = CefRecovery::recreate(&mut owner).expect("recreate");
        let until = Instant::now() + CEF_FIRST_PAINT_BUDGET;
        let mut session = loop {
            match recovery.poll().expect("recovery") {
                CefRecoveryPoll::Pending => {
                    assert!(Instant::now() < until, "bounded recreation");
                    std::thread::sleep(Duration::from_millis(2));
                }
                CefRecoveryPoll::Ready(session) => break *session,
                other => panic!("unexpected {other:?}; {:?}", recovery.failure()),
            }
        };
        painted(
            &mut session,
            crate::CefViewId::FIRST,
            Instant::now() + CEF_FIRST_PAINT_BUDGET,
        );
        session.stop().expect("clean stop");
    }
    #[test]
    #[ignore = "requires explicit WLR_CEF_HELPER/WLR_CEF_RUNTIME and Linux CEF sandbox"]
    fn initialized_lifetime_guard_aborts_unwind_and_closed_stderr_is_nonpanicking() {
        let mut config = configuration();
        config.injected_fault = Some("--wlr-panic-after-initialize");
        let mut session = CefInstance::launch_project(
            &config,
            timed_project(),
            Viewport::new(32, 24).expect("viewport"),
        )
        .expect("owned panic helper");
        let pids = snapshot(&session);
        let until = Instant::now() + Duration::from_secs(8);
        let status = loop {
            assert!(Instant::now() < until, "panic helper bounded failure");
            session.instance.drain_errors().expect("panic diagnostics");
            session.instance.drain_retiring_status(&mut session.views);
            if session.instance.supervisor.final_reason().is_some() {
                // The supervisor holds its scope until the host has settled the Final.
                session.instance.input.take();
            }
            if let Some(status) = session
                .instance
                .child
                .as_mut()
                .expect("owned child")
                .try_wait()
                .expect("owned status")
            {
                break status;
            }
            std::thread::sleep(Duration::from_millis(2));
        };
        use std::os::unix::process::ExitStatusExt;
        assert!(
            status.signal() == Some(6) || status.code() == Some(134),
            "armed lifetime guard aborts rather than allowing native unload: {status}"
        );
        session
            .instance
            .drain_errors()
            .expect("final panic diagnostic");
        let diagnostic = session.diagnostics();
        assert!(
            diagnostic.contains("injected CEF main-thread panic"),
            "panic diagnostic preserved: {diagnostic}"
        );
        assert!(
            !diagnostic.contains("library-unload sentinel dropped"),
            "guard aborted before unload sentinel was dropped"
        );
        session.stop().expect("nobody needs the aborted helper");
        assert!(session.diagnostics().contains("before the stop"));
        assert_dead(&pids);
        let until = Instant::now() + Duration::from_secs(8);
        config.injected_fault = Some("--wlr-close-stderr-after-initialize");
        let mut quiet = CefInstance::launch_project(
            &config,
            timed_project(),
            Viewport::new(32, 24).expect("viewport"),
        )
        .expect("owned closed-stderr helper");
        loop {
            assert!(
                Instant::now() < until,
                "closed stderr must still produce OnPaint"
            );
            if matches!(
                quiet
                    .view_mut(crate::CefViewId::FIRST)
                    .unwrap()
                    .poll_frame()
                    .expect("nonpanicking closed-stderr diagnostics"),
                CefPoll::Frame(_)
            ) {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        quiet.stop().expect("closed-stderr helper stops");
    }
    #[test]
    #[ignore = "requires explicit WLR_CEF_HELPER/WLR_CEF_RUNTIME and Linux CEF sandbox"]
    fn expired_single_spectrum_is_zero_after_renderer_stall_and_v8_preparation() {
        for flag in ["--wlr-audio-test-delay=450", "--wlr-audio-test-delay=-450"] {
            let mut config = configuration();
            config.injected_fault = Some(flag);
            let root =
                Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/web/audio-freshness");
            let assets =
                WebAssets::open(&root, "index.html").expect("sticky authored freshness oracle");
            let mut session = CefInstance::launch_project(
                &config,
                assets,
                Viewport::new(128, 128).expect("viewport"),
            )
            .expect("capped scheduling-test helper");
            session
                .set_spectrum_state(crate::AudioState::Running, 7)
                .expect("monitor epoch");
            let until = Instant::now() + Duration::from_secs(6);
            loop {
                assert!(Instant::now() < until, "authored initial oracle");
                if let CefPoll::Frame(frame) = session
                    .view_mut(crate::CefViewId::FIRST)
                    .unwrap()
                    .poll_frame()
                    .expect("initial authored paint")
                {
                    let matched = frame.pixels[(127 * 128) * 4 + 1] > 0;
                    session
                        .view_mut(crate::CefViewId::FIRST)
                        .unwrap()
                        .recycle_paint(frame)
                        .unwrap();
                    if matched {
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            let mut values = [0.0; 128];
            values[0] = 1.0;
            let captured = Instant::now();
            assert!(
                session
                    .submit_spectrum(&values, 7, captured)
                    .expect("ONE original timestamp")
            );
            let until = Instant::now() + Duration::from_secs(5);
            let mut ack_paint = None;
            loop {
                assert!(
                    Instant::now() < until,
                    "delayed expired envelope ACK/new paint: {}",
                    session.diagnostics()
                );
                let poll = session
                    .view_mut(crate::CefViewId::FIRST)
                    .unwrap()
                    .poll_frame()
                    .expect("ACK under2s keeps browser live");
                for line in session.diagnostics().lines() {
                    if let Some(value) = line.strip_prefix("CEF TEST audio-ack after-paint=") {
                        ack_paint = value.parse::<u64>().ok();
                    }
                }
                if let CefPoll::Frame(frame) = poll {
                    if ack_paint.is_some_and(|minimum| frame.sequence > minimum) {
                        assert_eq!(
                            &frame.pixels[(8 * 128 + 8) * 4..(8 * 128 + 8) * 4 + 4],
                            &[0, 0, 0, 255],
                            "sticky red would reveal ANY expired nonzero JS delivery"
                        );
                        assert!(
                            frame.pixels[(127 * 128) * 4 + 1] > 0,
                            "actual listener called with zero levels"
                        );
                        session
                            .view_mut(crate::CefViewId::FIRST)
                            .unwrap()
                            .recycle_paint(frame)
                            .unwrap();
                        break;
                    }
                    session
                        .view_mut(crate::CefViewId::FIRST)
                        .unwrap()
                        .recycle_paint(frame)
                        .unwrap();
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            assert!(
                captured.elapsed() >= Duration::from_millis(400),
                "controlled native renderer/preparation stall"
            );
            println!(
                "{flag}: one original capture timestamp, expired delivery remains sticky-black, ACK/newpaint after {:?}",
                captured.elapsed()
            );
            assert!(
                session
                    .submit_spectrum(&values, 7, Instant::now())
                    .expect("new fresh sample after old ACK")
            );
            let until = Instant::now() + Duration::from_secs(3);
            loop {
                assert!(
                    Instant::now() < until,
                    "fresh follow-up listener remains alive"
                );
                if let CefPoll::Frame(frame) = session
                    .view_mut(crate::CefViewId::FIRST)
                    .unwrap()
                    .poll_frame()
                    .expect("fresh follow-up paint")
                {
                    let matched = frame.pixels[(8 * 128 + 8) * 4 + 2] == 255;
                    session
                        .view_mut(crate::CefViewId::FIRST)
                        .unwrap()
                        .recycle_paint(frame)
                        .unwrap();
                    if matched {
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            session
                .stop()
                .expect("clean scheduling-test callback barrier");
        }
    }
    #[test]
    #[ignore = "requires explicit CEF158 helper/runtime and capped sandbox"]
    fn native_reloaded_context_rejects_old_notification_and_ack() {
        let mut config = configuration();
        config.injected_fault = Some("--wlr-audio-test-reload");
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/web/audio-reload");
        let mut session = CefInstance::launch_project(
            &config,
            WebAssets::open(&root, "index.html").expect("fixture"),
            Viewport::new(128, 128).expect("extent"),
        )
        .expect("launch");
        session
            .set_spectrum_state(crate::AudioState::Running, 7)
            .expect("epoch");
        let until = Instant::now() + Duration::from_secs(6);
        loop {
            assert!(
                Instant::now() < until,
                "reload+old ACK proof: {}",
                session.diagnostics()
            );
            let polled = session
                .view_mut(crate::CefViewId::FIRST)
                .unwrap()
                .poll_frame()
                .expect("new document paint");
            if let CefPoll::Frame(frame) = polled {
                if frame.pixels[127 * 128 * 4 + 1] == 2
                    && session
                        .diagnostics()
                        .contains("CEF TEST old-context ACK ignored active=")
                {
                    assert_eq!(
                        &frame.pixels[(8 * 128 + 8) * 4..(8 * 128 + 8) * 4 + 4],
                        &[0, 0, 0, 255],
                        "fresh positive old-context replay never invokes replacement or disposed listener"
                    );
                    session
                        .view_mut(crate::CefViewId::FIRST)
                        .unwrap()
                        .recycle_paint(frame)
                        .unwrap();
                    break;
                }
                session
                    .view_mut(crate::CefViewId::FIRST)
                    .unwrap()
                    .recycle_paint(frame)
                    .unwrap();
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let values = [1.0; 128];
        let until = Instant::now() + Duration::from_secs(3);
        loop {
            assert!(
                Instant::now() < until,
                "replacement listener and ticket remain live"
            );
            session
                .submit_spectrum(&values, 7, Instant::now())
                .expect("fresh replacement data");
            if let CefPoll::Frame(frame) = session
                .view_mut(crate::CefViewId::FIRST)
                .unwrap()
                .poll_frame()
                .expect("fresh replacement paint")
            {
                let matched = frame.pixels[(8 * 128 + 8) * 4 + 2] == 255;
                session
                    .view_mut(crate::CefViewId::FIRST)
                    .unwrap()
                    .recycle_paint(frame)
                    .unwrap();
                if matched {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        println!(
            "actual same-origin reload: disposed-context positive replay ignored, old ACK preserves new in-flight ticket, new listener receives fresh data"
        );
        session.stop().expect("all context roots released");
    }

    #[test]
    #[ignore = "requires explicit CEF158 helper/runtime and capped sandbox"]
    fn native_missing_ack_fails_with_bounded_ticket() {
        let mut config = configuration();
        config.injected_fault = Some("--wlr-audio-test-no-ack");
        config.lifetime = CefLifetime::Continuous;
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/web/audio-freshness");
        let mut session = CefInstance::launch_project(
            &config,
            WebAssets::open(&root, "index.html").expect("fixture"),
            Viewport::new(128, 128).expect("extent"),
        )
        .expect("launch");
        session
            .set_spectrum_state(crate::AudioState::Running, 7)
            .expect("epoch");
        let initial_deadline = Instant::now() + Duration::from_secs(6);
        loop {
            assert!(
                Instant::now() < initial_deadline,
                "authored initial ACK oracle"
            );
            if let CefPoll::Frame(frame) = session
                .view_mut(crate::CefViewId::FIRST)
                .unwrap()
                .poll_frame()
                .expect("initial authored frame")
            {
                session
                    .view_mut(crate::CefViewId::FIRST)
                    .unwrap()
                    .recycle_paint(frame)
                    .unwrap();
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let owned_tree = snapshot(&session);
        let owned_scope = session
            .instance
            .scope()
            .map(str::to_owned)
            .expect("owned capped scope identifier");
        let started = Instant::now();
        loop {
            assert!(
                started.elapsed() < crate::cef_activity::ACK_BUDGET,
                "missing ACK must fail boundedly"
            );
            session
                .submit_spectrum(&[1.0; 128], 7, Instant::now())
                .expect("latest bounded submission");
            match session
                .view_mut(crate::CefViewId::FIRST)
                .unwrap()
                .poll_frame()
            {
                Ok(CefPoll::Frame(frame)) => session
                    .view_mut(crate::CefViewId::FIRST)
                    .unwrap()
                    .recycle_paint(frame)
                    .expect("return ACK-oracle canvas"),
                Err(error) => {
                    assert!(
                        format!("{error}").contains("renderer audio ACK timeout"),
                        "explicit ACK failure: {error}"
                    );
                    break;
                }
                Ok(_) => {}
            }
            std::thread::sleep(Duration::from_millis(3));
        }
        assert!(started.elapsed() >= crate::cef_activity::PAGE_BUDGET);
        assert_eq!(
            session.recovery_reason(),
            Some(CefRecoveryReason::RendererTerminated)
        );
        println!(
            "one in-flight ACK timeout cleaned owned helper after {:?}",
            started.elapsed()
        );
        assert_dead(&owned_tree);
        let state = Command::new("/usr/bin/timeout")
            .args([
                "1s",
                "/usr/bin/systemctl",
                "--user",
                "show",
                "--property=LoadState",
                "--value",
            ])
            .arg(&owned_scope)
            .output()
            .expect("bounded own scope check");
        assert_eq!(
            String::from_utf8_lossy(&state.stdout).trim(),
            "not-found",
            "the original owned scope was removed by first timeout cleanup, before repeated stop"
        );
        println!(
            "ACK timeout first cleanup: {} owned PIDs stopped; exact scope not-found",
            owned_tree.len()
        );
        session.stop().expect("idempotent cleanup");
    }

    #[test]
    #[ignore = "requires explicit CEF158 helper/runtime and capped sandbox"]
    fn native_pcm_continues_with_actual_maximum_paint_pipe_backpressure() {
        let root =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/web/audio-backpressure");
        let mut session = CefInstance::launch_project(
            &configuration().with_local_audio(),
            WebAssets::open(&root, "index.html").expect("fixture"),
            Viewport::new(1280, 720).expect("extent"),
        )
        .expect("launch");
        // The engine gives the first paint this long, and a bounded session ends
        // soon after it.
        let until = Instant::now() + CEF_FIRST_PAINT_BUDGET + Duration::from_secs(5);
        loop {
            assert!(Instant::now() < until, "first actual MAX paint");
            while session.poll_audio().expect("drain startup PCM").is_some() {}
            if let CefPoll::Frame(frame) = session
                .view_mut(crate::CefViewId::FIRST)
                .unwrap()
                .poll_frame()
                .expect("paint")
            {
                assert_eq!((frame.width, frame.height), (1280, 720));
                session
                    .view_mut(crate::CefViewId::FIRST)
                    .unwrap()
                    .recycle_paint(frame)
                    .unwrap();
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        // At least 500 ms of sound within 800 ms. A busy machine may render some of it
        // slower than real time: it has to keep the pace once.
        const WINDOW: Duration = Duration::from_millis(800);
        let mut started = Instant::now();
        let mut frames = 0u64;
        let mut expected_sequence = None;
        loop {
            if started.elapsed() >= WINDOW {
                if frames >= 24000 {
                    break;
                }
                assert!(Instant::now() < until, "PCM keeps no pace: {frames} frames");
                started = Instant::now();
                frames = 0;
            }
            // Intentionally NO poll_audio/poll_inner/output.read: stdout remains unread.
            session.instance.drain_errors().expect("diagnostics");
            session
                .instance
                .drain_pcm(&session.views)
                .expect("separate PCM pipe drains with stdout blocked");
            while let Some(packet) = session.instance.pcm.pop_front() {
                if let Some((generation, expected)) = expected_sequence {
                    // A busy machine may lose sound, but only with a new generation.
                    let expected = if packet.header.generation == generation {
                        expected
                    } else {
                        0
                    };
                    assert_eq!(
                        packet.header.sequence, expected,
                        "no hidden PCM loss during paint stall"
                    );
                }
                expected_sequence = Some((packet.header.generation, packet.header.sequence + 1));
                frames += (packet.samples.len() / 2) as u64;
                session.instance.pcm_frames -= packet.samples.len() / 2 - packet.offset;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        // Project paint bodies travel as sealed memfd publications on the frame
        // socket (decisions `web/damage-rect-upload`, `web/memfd-per-frame-kept`), not on stdout: an unread notice of a published
        // MAX paint, with the helper bounded by its ACK credits, is the backpressure.
        // The notice is unread in the channel, or in the view inbox if the last
        // service before this window drained it.
        assert!(
            session
                .instance
                .frames
                .as_ref()
                .expect("project frame channel")
                .unread()
                || session.views.open[0]
                    .frames
                    .as_ref()
                    .expect("project frame receiver")
                    .update_waiting(),
            "actual MAX paint publication is backpressured on the frame channel"
        );
        let until = Instant::now() + Duration::from_secs(3);
        let mut paints = 0;
        while paints < 2 {
            assert!(
                Instant::now() < until,
                "actual MAX paint progress after resume"
            );
            if let CefPoll::Frame(frame) = session
                .view_mut(crate::CefViewId::FIRST)
                .unwrap()
                .poll_frame()
                .expect("resume paint")
            {
                assert_eq!((frame.width, frame.height), (1280, 720));
                paints += 1;
                session
                    .view_mut(crate::CefViewId::FIRST)
                    .unwrap()
                    .recycle_paint(frame)
                    .unwrap();
            }
            while session.poll_audio().expect("continue PCM").is_some() {}
            std::thread::sleep(Duration::from_millis(1));
        }
        session
            .view_mut(crate::CefViewId::FIRST)
            .unwrap()
            .resize(Viewport::new(1280, 700).expect("extent"))
            .expect("resize");
        std::thread::sleep(Duration::from_millis(50));
        let pids = snapshot(&session);
        session
            .stop()
            .expect("stop while next paint can be partial");
        assert_dead(&pids);
        assert!(session.poll_audio().is_err());
        println!(
            "dedicated PCM pipe: {frames} contiguous frames during800ms unread MAX paint; {paints} actual1280x720 paints after resume; partial-paint stop/reap PASS"
        );
    }
}

/// A nonblocking retirement/recreation result. Ready transfers the new native owner.
#[derive(Debug)]
pub enum CefRecoveryPoll {
    Pending,
    Ready(Box<CefInstance>),
    Retryable,
    Failed,
    Stopped,
}

#[derive(Debug)]
enum RecoveryStatus {
    MemoryExhausted,
    Ready,
    Retryable,
    Failed,
    // Report the typed error once while retaining the failed owner.
    FailedWithCause(Option<WebError>),
    Stopped,
}
/// Bounded diagnostics collected only after the owned session passed retirement checks.
/// Text remains unverified; this record cannot authorize recovery or prove presentation retirement.
#[derive(Debug)]
pub struct CefRetirementDiagnostics {
    identity: crate::CefFrameIdentity,
    elapsed: Duration,
    text: String,
    truncated_bytes: usize,
    stderr_complete: bool,
    tail_discarded_bytes: u64,
    stop_error: Option<String>,
    drain_error: Option<String>,
}
fn bounded_diagnostic(mut text: String, limit: usize) -> (String, usize) {
    let original = text.len();
    let mut end = original.min(limit);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    if original > end {
        text.shrink_to_fit();
    }
    (text, original - end)
}
impl CefRetirementDiagnostics {
    fn collect(
        owner: &mut CefInstance,
        identity: crate::CefFrameIdentity,
        stop_error: Option<WebError>,
    ) -> Self {
        let drain_error = owner.instance.drain_errors().err();
        let (text, mut truncated_bytes) = bounded_diagnostic(owner.diagnostics(), 65536);
        let mut error_text = |error: Option<WebError>| {
            error.map(|error| {
                let (text, lost) = bounded_diagnostic(error.to_string(), 2048);
                truncated_bytes = truncated_bytes.saturating_add(lost);
                text
            })
        };
        let stop_error = error_text(stop_error);
        let drain_error = error_text(drain_error);
        Self {
            identity,
            elapsed: owner.instance.started.elapsed(),
            text,
            truncated_bytes,
            stderr_complete: owner.instance.stderr_eof && drain_error.is_none(),
            tail_discarded_bytes: owner.instance.diagnostic_tail_discarded,
            stop_error,
            drain_error,
        }
    }
    /// Moves bounded diagnostic strings into structured data without output I/O.
    /// Identity is observed protocol state, possibly Pending/unpainted.
    pub fn into_json(self) -> serde_json::Value {
        let identity = self.identity;
        let mut value = serde_json::json!({"observed_document_identity":{
            "instance":identity.instance().get(),"epoch":identity.transport_epoch(),
            "viewport_generation":identity.viewport_generation(),"document_revision":identity.document_revision().get(),
            "property_revision":identity.property_revision().get()},
            "elapsed_ns":self.elapsed.as_nanos().min(u128::from(u64::MAX)) as u64,
            "truncated_bytes":self.truncated_bytes,"stderr_complete":self.stderr_complete,
            "tail_discarded_bytes":self.tail_discarded_bytes,"unverified_text":true});
        value["text"] = serde_json::Value::String(self.text);
        value["stop_error"] = self
            .stop_error
            .map_or(serde_json::Value::Null, serde_json::Value::String);
        value["drain_error"] = self
            .drain_error
            .map_or(serde_json::Value::Null, serde_json::Value::String);
        value
    }
    /// Observed document protocol identity with requested viewport generation.
    /// It may be Pending/unpainted and is never reconstructed from stderr.
    pub fn identity(&self) -> crate::CefFrameIdentity {
        self.identity
    }
    /// Actual session elapsed time at collection, not paint/scanout latency.
    pub fn elapsed(&self) -> Duration {
        self.elapsed
    }
    /// Bounded unverified diagnostic text; missing metrics remain unknown.
    pub fn diagnostics(&self) -> &str {
        &self.text
    }
    /// Bytes removed by the diagnostic/error-text caps.
    pub fn truncated_bytes(&self) -> usize {
        self.truncated_bytes
    }
    /// Whether the bounded final drain reached stderr EOF without an error.
    pub fn stderr_complete(&self) -> bool {
        self.stderr_complete
    }
    /// Raw stderr tail bytes previously discarded, not recoverable complete logs.
    pub fn tail_discarded_bytes(&self) -> u64 {
        self.tail_discarded_bytes
    }
    /// Operational stop error, separate from the confirmed absence of native ownership.
    pub fn stop_error(&self) -> Option<&str> {
        self.stop_error.as_deref()
    }
    /// Final bounded diagnostic-read error, independent of retirement status.
    pub fn drain_error(&self) -> Option<&str> {
        self.drain_error.as_deref()
    }
}
#[derive(Debug, Default)]
struct RetirementDiagnostics {
    records: VecDeque<CefRetirementDiagnostics>,
    lost: u64,
}
impl RetirementDiagnostics {
    fn push(&mut self, record: CefRetirementDiagnostics) {
        if self.records.len() == 2 {
            self.records.pop_back(); // Keep first + latest, including cancel/recreate recursion.
            self.lost = self.lost.saturating_add(1);
        }
        self.records.push_back(record);
    }
    fn transfer_to(&mut self, destination: &mut Self) {
        destination.lost = destination
            .lost
            .saturating_add(std::mem::take(&mut self.lost));
        for record in self.records.drain(..) {
            destination.push(record);
        }
    }
}
struct RecoveryWork {
    retired: RetirementDiagnostics,
    owner: Option<CefInstance>,
    recipe: Option<LaunchRecipe>,
    viewport: CefViewport,
    epoch: u64,
    recreate: bool,
}
struct RecoveryResult {
    work: RecoveryWork,
    status: RecoveryStatus,
    failure: Option<String>,
}
impl RecoveryWork {
    fn run(&mut self, cancel: &std::sync::atomic::AtomicBool) -> (RecoveryStatus, Option<String>) {
        use std::sync::atomic::Ordering;
        if let Some(owner) = self.owner.as_mut() {
            let identity = owner
                .instance
                .document_state(owner.views.first())
                .identity();
            let recovery_authorized = owner.instance.recovery_reason.is_some();
            let error = owner.stop().err();
            if owner.instance.child.is_some()
                || owner.instance.scope().is_some()
                || owner.instance.cleanup_failure.is_some()
            {
                let failure = error.as_ref().map_or_else(
                    || "native retirement remains unconfirmed".to_owned(),
                    ToString::to_string,
                );
                let status = match error {
                    Some(error @ WebError::RetirementFailed { .. }) => {
                        RecoveryStatus::FailedWithCause(Some(error))
                    }
                    _ => RecoveryStatus::Failed,
                };
                return (status, Some(failure));
            }
            let recovery_revoked = recovery_authorized && owner.instance.recovery_reason.is_none();
            let memory_exhausted = matches!(&error, Some(WebError::MemoryExhausted));
            self.retired
                .push(CefRetirementDiagnostics::collect(owner, identity, error));
            self.owner.take();
            if memory_exhausted {
                return (RecoveryStatus::MemoryExhausted, None);
            }
            if self.recreate && recovery_revoked {
                return (
                    RecoveryStatus::Stopped,
                    Some("browser task limit reached".to_owned()),
                );
            }
        }
        if !self.recreate || cancel.load(Ordering::Acquire) {
            return (RecoveryStatus::Stopped, None);
        }
        let Some(recipe) = self.recipe.as_ref() else {
            return (
                RecoveryStatus::Failed,
                Some("fixture has no rooted restart recipe".to_owned()),
            );
        };
        match recipe.launch(self.viewport, self.epoch) {
            Ok(owner) => self.owner = Some(owner),
            Err(error) => return (RecoveryStatus::Retryable, Some(error.to_string())),
        }
        if cancel.load(Ordering::Acquire) {
            self.recreate = false;
            return self.run(cancel);
        }
        (RecoveryStatus::Ready, None)
    }
}

/// Owns all native retirement and launch work away from the render loop.
///
/// Keep polling until Ready/Stopped/Failed. Retryable retains the securely opened
/// asset root for a later retry; it never reopens the original filesystem pathname.
/// Cancellation also retires an unread Ready owner. Drop cancels and joins as a
/// final blocking teardown fallback, so normal render loops retain this handle.
/// Failed retains the native owner and forbids relaunch. The application must take
/// its fatal shutdown path; dropping this handle is best effort, not cleanup proof.
pub struct CefRecovery {
    retired: RetirementDiagnostics,
    worker: Option<std::thread::JoinHandle<RecoveryResult>>,
    result: Option<RecoveryResult>,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    failure: Option<String>,
}
impl std::fmt::Debug for CefRecovery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CefRecovery")
            .field("pending", &self.worker.is_some())
            .field("failure", &self.failure)
            .finish()
    }
}
fn next_epoch(epoch: u64, recreate: bool) -> Result<u64, WebError> {
    if !recreate {
        return Ok(epoch);
    }
    epoch
        .checked_add(1)
        .filter(|next| *next <= u64::from(u32::MAX))
        .ok_or(WebError::Limit("CEF epoch exhausted"))
}
impl CefRecovery {
    /// Transfers the session only after an empty receiving worker was spawned.
    /// Spawn/transfer failure leaves ownership in the supplied Option.
    pub fn recreate(owner: &mut Option<CefInstance>) -> Result<Self, WebError> {
        Self::begin(owner, true)
    }
    /// Retires the session without starting a replacement.
    pub fn stop(owner: &mut Option<CefInstance>) -> Result<Self, WebError> {
        Self::begin(owner, false)
    }
    fn begin(owner: &mut Option<CefInstance>, recreate: bool) -> Result<Self, WebError> {
        let session = owner.as_ref().ok_or(WebError::Stopped)?;
        if recreate
            && (session.instance.cleanup_failure.is_some()
                || (session.instance.terminal.is_some()
                    && session.instance.recovery_reason.is_none()))
        {
            return Err(WebError::Limit(
                "fatal CEF protocol/resource/cleanup failure cannot recreate",
            ));
        }
        if recreate && session.instance.rooted.is_none() {
            return Err(WebError::Limit("fixture recreation unsupported"));
        }
        let epoch = next_epoch(session.instance.epoch, recreate)?;
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (sender, worker) = Self::empty_worker(std::sync::Arc::clone(&cancel))?;
        let work = RecoveryWork {
            retired: RetirementDiagnostics::default(),
            recipe: session
                .instance
                .rooted
                .as_ref()
                .map(|rooted| rooted.recipe.clone()),
            // The recreated instance opens one view, at the earliest open one's viewport.
            viewport: session.views.first().viewport,
            epoch,
            recreate,
            owner: owner.take(),
        };
        if let Err(error) = sender.send(work) {
            *owner = error.0.owner;
            let _ = worker.join();
            return Err(WebError::Limit("recovery owner transfer failed"));
        }
        Ok(Self {
            retired: RetirementDiagnostics::default(),
            worker: Some(worker),
            result: None,
            cancel,
            failure: None,
        })
    }
    fn empty_worker(
        cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<
        (
            std::sync::mpsc::SyncSender<RecoveryWork>,
            std::thread::JoinHandle<RecoveryResult>,
        ),
        WebError,
    > {
        let (sender, receiver) = std::sync::mpsc::sync_channel::<RecoveryWork>(1);
        let worker = std::thread::Builder::new()
            .name("wlr-cef-retire".to_owned())
            .spawn(move || {
                let mut work = receiver
                    .recv()
                    .expect("owner transferred to receiving worker");
                // The owner is OUTSIDE the unwind region. A Rust panic cannot drop a
                // live native owner before we retain it in the fatal result.
                let outcome =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work.run(&cancel)));
                let (status, failure) = outcome.unwrap_or_else(|_| {
                    (
                        RecoveryStatus::Failed,
                        Some("CEF recovery worker panicked; owner retained".to_owned()),
                    )
                });
                RecoveryResult {
                    work,
                    status,
                    failure,
                }
            })?;
        Ok((sender, worker))
    }
    /// Polling never waits for a running retirement worker.
    ///
    /// # Errors
    /// Reports memory exhaustion, a retirement failure with an exhaustion cause, or a worker failure.
    pub fn poll(&mut self) -> Result<CefRecoveryPoll, WebError> {
        use std::sync::atomic::Ordering;
        if self
            .worker
            .as_ref()
            .is_some_and(|worker| !worker.is_finished())
        {
            return Ok(CefRecoveryPoll::Pending);
        }
        if let Some(worker) = self.worker.take() {
            let mut result = worker
                .join()
                .map_err(|_| WebError::Limit("recovery worker join failed"))?;
            result.work.retired.transfer_to(&mut self.retired);
            self.result = Some(result);
        }
        let Some(result) = self.result.as_mut() else {
            return Ok(CefRecoveryPoll::Stopped);
        };
        self.failure = result.failure.clone();
        if self.cancel.load(Ordering::Acquire) && matches!(result.status, RecoveryStatus::Retryable)
        {
            result.status = RecoveryStatus::Stopped;
        }
        if self.cancel.load(Ordering::Acquire)
            && matches!(result.status, RecoveryStatus::Ready)
            && result.work.owner.is_some()
        {
            let (sender, worker) = Self::empty_worker(std::sync::Arc::clone(&self.cancel))?;
            let mut work = self.result.take().ok_or(WebError::Stopped)?.work;
            work.recreate = false;
            if let Err(error) = sender.send(work) {
                self.result = Some(RecoveryResult {
                    work: error.0,
                    status: RecoveryStatus::Failed,
                    failure: Some("retirement transfer failed".to_owned()),
                });
                let _ = worker.join();
                return Err(WebError::Limit("retirement transfer failed"));
            }
            self.worker = Some(worker);
            return Ok(CefRecoveryPoll::Pending);
        }
        Ok(match &mut result.status {
            RecoveryStatus::MemoryExhausted => {
                self.result.take();
                return Err(WebError::MemoryExhausted);
            }
            RecoveryStatus::Ready => {
                let owner = result.work.owner.take().ok_or(WebError::Stopped)?;
                self.result.take();
                CefRecoveryPoll::Ready(Box::new(owner))
            }
            RecoveryStatus::Retryable => CefRecoveryPoll::Retryable,
            RecoveryStatus::Failed => CefRecoveryPoll::Failed,
            RecoveryStatus::FailedWithCause(error) => match error.take() {
                Some(error) => return Err(error),
                None => CefRecoveryPoll::Failed,
            },
            RecoveryStatus::Stopped => CefRecoveryPoll::Stopped,
        })
    }
    /// Retries a failed launch after the caller's backoff; cleanup failures cannot retry.
    pub fn retry(&mut self) -> Result<(), WebError> {
        if self.cancel.load(std::sync::atomic::Ordering::Acquire)
            || self.worker.is_some()
            || !self
                .result
                .as_ref()
                .is_some_and(|result| matches!(result.status, RecoveryStatus::Retryable))
        {
            return Err(WebError::Limit("CEF recovery is not retryable"));
        }
        let (sender, worker) = Self::empty_worker(std::sync::Arc::clone(&self.cancel))?;
        let work = self.result.take().ok_or(WebError::Stopped)?.work;
        if let Err(error) = sender.send(work) {
            self.result = Some(RecoveryResult {
                work: error.0,
                status: RecoveryStatus::Retryable,
                failure: Some("retry transfer failed".to_owned()),
            });
            let _ = worker.join();
            return Err(WebError::Limit("retry transfer failed"));
        }
        self.worker = Some(worker);
        Ok(())
    }
    /// Moves one confirmed retired-owner snapshot, without polling or any I/O.
    /// Call after every poll outcome before dropping this handle. None is not retirement proof.
    pub fn take_retired_diagnostics(&mut self) -> Option<CefRetirementDiagnostics> {
        self.retired.records.pop_front()
    }
    /// Moves the count of overwritten intermediate diagnostic records; never an ownership signal.
    pub fn take_retired_diagnostic_loss(&mut self) -> u64 {
        std::mem::take(&mut self.retired.lost)
    }
    pub fn failure(&self) -> Option<&str> {
        self.failure.as_deref()
    }
    pub fn cancel(&self) {
        self.cancel
            .store(true, std::sync::atomic::Ordering::Release);
    }
}
impl Drop for CefRecovery {
    fn drop(&mut self) {
        self.cancel();
        if let Some(worker) = self.worker.take()
            && let Ok(result) = worker.join()
        {
            self.result = Some(result);
        }
        if let Some(result) = self.result.as_mut()
            && let Some(owner) = result.work.owner.as_mut()
        {
            let _ = owner.stop();
        }
    }
}

/// Owners without a native helper: for tests in this crate and, with the
/// `test-support` feature, for callers that drive their own recovery policy.
#[cfg(any(test, feature = "test-support"))]
impl CefInstance {
    /// A retired-looking owner: no child, no scope, a sticky cleanup failure.
    fn inert() -> Self {
        let null = File::open("/dev/null").expect("fixture opens /dev/null");
        CefInstance {
            instance: Instance {
                id: crate::CefInstanceId::fresh().expect("fixture session instance"),
                child: None,
                input: None,
                output: null.try_clone().expect("fixture duplicates /dev/null"),
                pcm_output: None,
                pcm_header_bytes: Vec::new(),
                pcm_header: None,
                pcm_payload: Vec::new(),
                errors: null,
                header_bytes: Vec::new(),
                deadline: None,
                startup_deadline_ns: CEF_FIRST_PAINT_BUDGET.as_nanos() as u64,
                startup_paused_since_ns: None,
                first_paint: Some(Instant::now()),
                started: Instant::now(),
                heartbeat: None,
                heartbeat_sent: Instant::now(),
                leaving_since: None,
                frames: None,
                frame_transport_closed: false,
                supervisor: cef_caps::supervisor::Observed::default(),
                gpu_worker: None,
                gpu_fallback_selected: false,
                gpu_fault: None,
                gpu_launches: 0,
                gpu_replaced_at: None,
                gpu_restart_asked: false,
                page_problems: Vec::new(),
                wear: crate::cef_wear::Wear::default(),
                renderer_terminated: None,
                epoch: 0,
                terminal: Some("retained owner".to_owned()),
                recovery_reason: None,
                cleanup_failure: Some("sticky cleanup failure".to_owned()),
                rooted: None,
                diagnostics: Vec::new(),
                stop_diagnostics: cef_caps::StopDiagnostics::default(),
                helper_snapshots: crate::cef_metrics::HelperSnapshots::default(),
                retired_host_snapshot: String::new(),
                stderr_eof: false,
                diagnostic_tail_discarded: 0,
                error_bytes: 0,
                error_rate: None,
                owned_scope: None,
                scope_budget: Budget::new(sandbox::ScopeProfile::SoftwareComposited),
                caps_verified: true,
                oom_events: None,
                pids_events: None,
                known_host_counts: ResourceCounts::default(),
                spectrum_generation: 0,
                spectrum_state: crate::AudioState::Paused,
                spectrum_sent: None,
                pcm: VecDeque::new(),
                pcm_frames: 0,
                pcm_generation: 0,
                pcm_packet_sequence: 0,
                pcm_chunk_sequence: 0,
                pcm_received_frames: 0,
                pcm_emitted_frames: 0,
                local_audio: false,
                properties: None,
                media: crate::CefMediaSnapshot::default(),
                priority: crate::cef_control::Priority::default(),
            },
            views: Views::launched(View {
                id: crate::CefViewId::FIRST,
                created_deadline_ns: None,
                generation: 1,
                viewport: CefViewport::new([1, 1], 120).expect("1x1 at 120 Hz is a valid viewport"),
                frames: None,
                pending_paint: None,
                property_transfer: None,
                property_observed: None,
                media: crate::cef_media_wire::Sender::default(),
                activity: crate::cef_activity::Host::default(),
                activity_clock_from: None,
                pointer: crate::cef_pointer::Queue::default(),
                graphics: crate::cef_graphics_loss::PageGraphics::default(),
            }),
        }
    }
    /// An owner without a helper whose typed recovery cause is `reason`, as
    /// after a helper crash, so a caller's restart policy may recreate it.
    /// Stopping it touches no process.
    #[cfg(feature = "test-support")]
    #[must_use]
    pub fn recoverable_fixture(reason: CefRecoveryReason) -> Self {
        let mut owner = Self::inert();
        owner.instance.terminal = None;
        owner.instance.cleanup_failure = None;
        owner.instance.recovery_reason = Some(reason);
        owner
    }

    /// An owned CPU-only fixture whose resource counters report an OOM kill.
    #[cfg(feature = "test-support")]
    #[must_use]
    pub fn memory_exhausted_fixture() -> Self {
        let mut owner = Self::inert();
        let counts = rustix::fs::memfd_create("wlr-oom-test", rustix::fs::MemfdFlags::CLOEXEC)
            .expect("fixture memory events fd");
        let mut counts = File::from(counts);
        counts
            .write_all(b"oom 1\noom_kill 1\n")
            .expect("fixture memory events");
        owner.instance.oom_events = Some(counts);
        owner.instance.cleanup_failure = None;
        owner.instance.child = Some(
            Command::new("/usr/bin/true")
                .spawn()
                .expect("fixture owns a short-lived CPU child"),
        );
        owner
    }

    /// An OOM fixture whose scope stop fails before invoking systemctl.
    #[cfg(feature = "test-support")]
    #[must_use]
    pub fn memory_exhausted_fixture_with_scope_stop_failure() -> Self {
        use crate::cef_tools::{CefTools, SandboxTools, ScopeTool};

        let mut owner = Self::memory_exhausted_fixture();
        owner.instance.rooted = Some(Rooted {
            recipe: LaunchRecipe {
                instance: owner.instance.id,
                config: CefConfig {
                    helper: PathBuf::new(),
                    runtime: PathBuf::new(),
                    lifetime: CefLifetime::Continuous,
                    timezone: "UTC".into(),
                    local_audio: false,
                    contained_service: false,
                    contained_parent: None,
                    frame_rate: 30,
                    properties: None,
                    hardware: None,
                    gpu_frames: GpuFrameConfig::default(),
                    tools: CefTools {
                        sandbox: SandboxTools {
                            bwrap: PathBuf::new(),
                            timeout: PathBuf::new(),
                            sh: PathBuf::new(),
                        },
                        systemd_run: ScopeTool::Unavailable("fixture cannot launch".into()),
                        systemctl: ScopeTool::Unavailable("fixture scope stop unavailable".into()),
                        software: None,
                    },
                    #[cfg(test)]
                    injected_fault: None,
                },
                root: Arc::new(File::open("/dev/null").expect("fixture opens /dev/null")),
                entry: "index.html".into(),
                pointer_ordinal: 0,
            },
            scope: Some("wlr-cef-stop-test.scope".into()),
        });
        owner
    }

    /// Injects an expired first-paint budget after launch attestation.
    ///
    /// # Errors
    /// Rejects a session without an active GPU worker or one that fails attestation.
    #[cfg(feature = "test-support")]
    pub fn expire_accelerated_startup_for_test(&mut self) -> Result<(), WebError> {
        if self.instance.gpu_worker.is_none() || self.instance.first_paint.is_some() {
            return Err(WebError::Limit(
                "expected an unqualified accelerated session",
            ));
        }
        while !self.instance.caps_verified {
            self.instance.health(&mut self.views)?;
            if crate::audio::monotonic_nanos() >= self.instance.startup_deadline_ns {
                return Err(WebError::Limit("CEF scope attestation timed out"));
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        self.instance.startup_deadline_ns = crate::audio::monotonic_nanos();
        Ok(())
    }
}

#[cfg(feature = "test-support")]
impl CefRecovery {
    /// A recovery whose relaunch failed: every `poll` returns `Retryable`
    /// until the caller retries. The fixture has no launch recipe, so a
    /// `retry` ends `Failed`.
    #[must_use]
    pub fn retryable_fixture() -> Self {
        Self {
            retired: RetirementDiagnostics::default(),
            worker: None,
            result: Some(RecoveryResult {
                work: RecoveryWork {
                    retired: RetirementDiagnostics::default(),
                    owner: None,
                    recipe: None,
                    viewport: CefViewport::new([1, 1], 120)
                        .expect("1x1 at 120 Hz is a valid viewport"),
                    epoch: 1,
                    recreate: true,
                },
                status: RecoveryStatus::Retryable,
                failure: Some("fixture relaunch failure".to_owned()),
            }),
            cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            failure: None,
        }
    }
}

#[cfg(test)]
mod recovery_tests {
    use super::*;
    fn handle(status: RecoveryStatus) -> CefRecovery {
        CefRecovery {
            retired: RetirementDiagnostics::default(),
            worker: None,
            result: Some(RecoveryResult {
                work: RecoveryWork {
                    retired: RetirementDiagnostics::default(),
                    owner: None,
                    recipe: None,
                    viewport: CefViewport::new([1, 1], 120).unwrap(),
                    epoch: 1,
                    recreate: true,
                },
                status,
                failure: Some("preserved cause".to_owned()),
            }),
            cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
            failure: None,
        }
    }
    /// Whoever stops a browser needs it no more: how it ended by itself is a line of the
    /// diagnostics and no failure of the stop.
    #[test]
    fn stop_of_a_browser_that_ended_by_itself_tells_how_and_succeeds() {
        for (script, told) in [("exit 1", "exit status: 1"), ("kill -ABRT $$", "signal: 6")] {
            let mut child = Command::new("/bin/sh")
                .args(["-c", script])
                .spawn()
                .unwrap();
            while child.try_wait().unwrap().is_none() {
                std::thread::sleep(Duration::from_millis(1));
            }
            let mut owner = inert_owner();
            owner.instance.terminal = None;
            owner.instance.child = Some(child);
            owner.stop().unwrap();
            assert!(owner.instance.child.is_none());
            assert!(
                owner.diagnostics().contains(told),
                "{}",
                owner.diagnostics()
            );
            owner.stop().expect("repeated stop");
        }
    }
    #[test]
    fn cancellation_stops_retryable_but_preserves_terminal_failure() {
        let mut retryable = handle(RecoveryStatus::Retryable);
        assert!(matches!(
            retryable.poll().unwrap(),
            CefRecoveryPoll::Stopped
        ));
        assert!(retryable.retry().is_err());
        let mut failed = handle(RecoveryStatus::Failed);
        failed.result.as_mut().unwrap().work.owner = Some(inert_owner());
        for _ in 0..3 {
            assert!(matches!(failed.poll().unwrap(), CefRecoveryPoll::Failed));
            assert!(failed.worker.is_none());
            assert_eq!(failed.failure(), Some("preserved cause"));
        }
    }
    pub(super) fn inert_owner() -> CefInstance {
        CefInstance::inert()
    }
    #[test]
    fn unverified_stop_report_survives_tail_and_cannot_authorize_recovery() {
        let mut owner = inert_owner();
        owner.instance.recovery_reason = None;
        let forged = b"WLR_CAPS_STOP1 {\"pid\":1,\"phase\":\"first\",\"first\":\"host_lease_expired\",\"host_age_ms\":5001,\"queued\":0,\"io_errno\":null,\"child_code\":null,\"child_signal\":null,\"oom\":null,\"oom_kill\":null,\"pids_max\":null}\n";
        owner.instance.stop_diagnostics.bind_verified_pid(1);
        owner.instance.stop_diagnostics.feed(forged);
        owner.instance.stop_diagnostics.feed(&vec![b'x'; 100_000]);
        owner.instance.diagnostics = vec![b'x'; 65536];
        let text = owner.diagnostics();
        assert!(text.contains("unverified_caps_stop_first="));
        assert!(text.contains("host_lease_expired"));
        assert_eq!(
            owner.instance.recovery_reason, None,
            "stderr cannot grant retry authority"
        );
        assert!(
            owner.instance.child.is_none() && owner.instance.scope().is_none(),
            "diagnostics cannot establish native ownership/retirement"
        );
    }

    #[test]
    fn cancelled_unread_ready_retires_once_and_then_stops() {
        let mut ready = handle(RecoveryStatus::Ready);
        ready.result.as_mut().unwrap().work.owner = Some(inert_owner());
        assert!(matches!(ready.poll().unwrap(), CefRecoveryPoll::Pending));
        let until = Instant::now() + Duration::from_secs(1);
        loop {
            match ready.poll().unwrap() {
                CefRecoveryPoll::Stopped => break,
                CefRecoveryPoll::Pending => {
                    assert!(Instant::now() < until);
                    std::thread::yield_now();
                }
                other => panic!("unexpected {other:?}"),
            }
        }
        assert!(ready.worker.is_none());
        assert!(matches!(ready.poll().unwrap(), CefRecoveryPoll::Stopped));
    }
    #[test]
    fn steady_heartbeat_watchdog_starts_at_first_paint() {
        let mut owner = inert_owner();
        let now = Instant::now();
        owner.instance.first_paint = None;
        owner.instance.heartbeat = Some(now - Duration::from_secs(8));
        assert_eq!(owner.instance.last_ui_progress(), None);
        owner.instance.first_paint = Some(now);
        assert_eq!(owner.instance.last_ui_progress(), Some(now));
        owner.instance.heartbeat = Some(now + Duration::from_secs(1));
        assert_eq!(owner.instance.last_ui_progress(), owner.instance.heartbeat);
    }

    fn native_config() -> CefConfig {
        CefConfig::new(
            Path::new(&std::env::var_os("WLR_CEF_HELPER").expect("built helper")),
            Path::new(&std::env::var_os("WLR_CEF_RUNTIME").expect("explicit runtime")),
        )
        .unwrap()
        .with_lifetime(CefLifetime::Continuous)
        .unwrap()
    }
    fn native_frame(
        session: &mut CefInstance,
        authored: impl Fn(&OwnedPaint) -> bool,
    ) -> OwnedPaint {
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            assert!(
                Instant::now() < until,
                "authored paint; {}",
                session.diagnostics()
            );
            match session
                .view_mut(crate::CefViewId::FIRST)
                .unwrap()
                .poll_frame()
                .expect("native sealed frame")
            {
                CefPoll::Frame(frame) if authored(&frame) => return frame,
                CefPoll::Frame(frame) => session
                    .view_mut(crate::CefViewId::FIRST)
                    .unwrap()
                    .recycle_paint(frame)
                    .expect("return skipped canvas"),
                CefPoll::Pending => std::thread::sleep(Duration::from_millis(1)),
                CefPoll::Stopped => panic!("stopped"),
            }
        }
    }
    fn geometry_corners(frame: &OwnedPaint) -> bool {
        let right = (frame.width as usize - 1) * 4;
        let bottom = (frame.height as usize - 1) * frame.stride;
        frame.pixels[..4] == [0, 0, 255, 255]
            && frame.pixels[right..right + 4] == [0, 255, 0, 255]
            && frame.pixels[bottom..bottom + 4] == [255, 0, 0, 255]
            && frame.pixels[bottom + right..bottom + right + 4] == [0, 255, 255, 255]
    }
    #[test]
    #[ignore = "requires explicit CEF158 runtime/helper and coordinated native slot"]
    fn continuous_startup_can_exceed_steady_heartbeat_budget() {
        let mut config = native_config();
        config.injected_fault = Some("--wlr-startup-test-delay");
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/web/daily-geometry");
        let assets = WebAssets::open(&root, "static.html").unwrap();
        let started = Instant::now();
        let mut owner = CefInstance::launch_project_scaled(
            &config,
            assets,
            CefViewport::new([701, 503], 150).unwrap(),
        )
        .unwrap();
        let frame = native_frame(&mut owner, geometry_corners);
        assert!(started.elapsed() >= Duration::from_millis(5500));
        assert_eq!([frame.width, frame.height], [877, 629]);
        assert!(owner.recovery_reason().is_none());
        owner
            .view_mut(crate::CefViewId::FIRST)
            .unwrap()
            .poll_frame()
            .expect("first late frame must not trigger immediate steady timeout");
        owner.stop().expect("late startup clean stop");
        println!(
            "continuous startup after5500ms delay PASS; authored{}x{}; elapsed{:?}",
            frame.width,
            frame.height,
            started.elapsed()
        );
    }
    #[test]
    #[ignore = "requires explicit CEF158 runtime/helper and coordinated native slot"]
    fn continuous_recovery_retains_root_across_retryable_launch_and_path_replacement() {
        let path = std::env::temp_dir().join(format!("wlr-cef-recovery-{}", std::process::id()));
        let moved = path.with_extension("original");
        std::fs::create_dir(&path).unwrap();
        std::fs::write(
            path.join("index.html"),
            "<!doctype html><style>html{background:rgb(19,79,157)}</style>",
        )
        .unwrap();
        let assets = WebAssets::open(&path, "index.html").unwrap();
        let mut owner = Some(
            CefInstance::launch_project_scaled(
                &native_config(),
                assets,
                CefViewport::new([128, 96], 120).unwrap(),
            )
            .unwrap(),
        );
        let first = native_frame(owner.as_mut().unwrap(), |frame| {
            frame
                .pixels
                .as_chunks::<4>()
                .0
                .iter()
                .all(|pixel| pixel == &[157, 79, 19, 255])
        });
        assert!(
            first
                .pixels
                .as_chunks::<4>()
                .0
                .iter()
                .all(|pixel| pixel == &[157, 79, 19, 255])
        );
        owner
            .as_mut()
            .unwrap()
            .view_mut(crate::CefViewId::FIRST)
            .unwrap()
            .recycle_paint(first)
            .unwrap();
        std::fs::rename(&path, &moved).unwrap();
        std::fs::create_dir(&path).unwrap();
        std::fs::write(
            path.join("index.html"),
            "<!doctype html><style>html{background:red}</style>",
        )
        .unwrap();
        owner
            .as_mut()
            .unwrap()
            .instance
            .recipe_mut()
            .unwrap()
            .config
            .injected_fault = Some("--wlr-fail-before-launch");
        use std::os::unix::fs::MetadataExt;
        let session = owner.as_ref().unwrap();
        let mut descendants = Vec::new();
        tree(
            session.instance.child.as_ref().unwrap().id(),
            &mut descendants,
        );
        let expected = std::fs::metadata(
            &session
                .instance
                .rooted
                .as_ref()
                .unwrap()
                .recipe
                .config
                .helper,
        )
        .unwrap();
        let unit = session.instance.scope().unwrap();
        let helper = descendants
            .into_iter()
            .find(|pid| {
                let args = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
                let main = args.split(|byte| *byte == 0).next()
                    == Some(b"/app/wlr-cef-helper".as_slice())
                    && !args.windows(7).any(|bytes| bytes == b"--type=");
                let executable =
                    std::fs::metadata(format!("/proc/{pid}/exe")).is_ok_and(|actual| {
                        actual.dev() == expected.dev() && actual.ino() == expected.ino()
                    });
                let scoped = std::fs::read_to_string(format!("/proc/{pid}/cgroup"))
                    .is_ok_and(|groups| groups.lines().any(|line| line.ends_with(unit)));
                main && executable && scoped
            })
            .expect("actual mainCEF helper inowned scope withmatchingexecutable inode");
        assert!(
            Command::new("/usr/bin/kill")
                .args(["-KILL", &helper.to_string()])
                .status()
                .unwrap()
                .success(),
            "signal onlyverifiedownedCEF helper"
        );

        let until = Instant::now() + Duration::from_secs(2);
        loop {
            if owner
                .as_mut()
                .unwrap()
                .view_mut(crate::CefViewId::FIRST)
                .unwrap()
                .poll_frame()
                .is_err()
            {
                break;
            }
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(
            owner.as_ref().unwrap().recovery_reason(),
            Some(CefRecoveryReason::ProcessExited)
        );
        let mut recovery = CefRecovery::recreate(&mut owner).unwrap();
        assert!(owner.is_none());
        let until = Instant::now() + Duration::from_secs(8);
        loop {
            match recovery.poll().unwrap() {
                CefRecoveryPoll::Pending => {
                    assert!(Instant::now() < until);
                    std::thread::sleep(Duration::from_millis(1));
                }
                CefRecoveryPoll::Retryable => break,
                other => panic!("unexpected {other:?}; {:?}", recovery.failure()),
            }
        }
        let result = recovery.result.as_mut().unwrap();
        assert!(
            result.work.owner.is_none(),
            "old helper confirmed retired before retryable"
        );
        result.work.recipe.as_mut().unwrap().config.injected_fault = None;
        recovery.retry().unwrap();
        loop {
            match recovery.poll().unwrap() {
                CefRecoveryPoll::Pending => {
                    assert!(Instant::now() < until);
                    std::thread::sleep(Duration::from_millis(1));
                }
                CefRecoveryPoll::Ready(session) => {
                    owner = Some(*session);
                    break;
                }
                other => panic!("unexpected {other:?}; {:?}", recovery.failure()),
            }
        }
        let frame = native_frame(owner.as_mut().unwrap(), |frame| {
            frame
                .pixels
                .as_chunks::<4>()
                .0
                .iter()
                .all(|pixel| pixel == &[157, 79, 19, 255])
        });
        assert_eq!(owner.as_ref().unwrap().epoch(), 1);
        assert_eq!(frame.generation, (1u64 << 32) | 1);
        assert!(
            frame
                .pixels
                .as_chunks::<4>()
                .0
                .iter()
                .all(|pixel| pixel == &[157, 79, 19, 255]),
            "secure oldroot retained; replacement red path never reopened"
        );
        let mut retirement = CefRecovery::stop(&mut owner).unwrap();
        let stop_until = Instant::now() + Duration::from_secs(8);
        loop {
            assert!(
                Instant::now() < stop_until,
                "bounded nonblocking retirement"
            );
            match retirement.poll().unwrap() {
                CefRecoveryPoll::Pending => std::thread::sleep(Duration::from_millis(1)),
                CefRecoveryPoll::Stopped => break,
                other => panic!("retirement {other:?}"),
            }
        }
        std::fs::remove_dir_all(&path).unwrap();
        std::fs::remove_dir_all(&moved).unwrap();
        println!(
            "continuous crash→confirmedretirement→Retryable→secure-root retry→epoch1 authoredpaint→nonblockingstop PASS"
        );
    }
    fn tree(pid: u32, owned: &mut Vec<u32>) {
        if owned.contains(&pid) {
            return;
        }
        assert!(owned.len() < 256, "bounded owned process census");
        owned.push(pid);
        // Linux records children on the thread that spawned them. Libtest runs
        // this case on a worker, so reading only the main TID misses its child.
        if let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) {
            for (index, task) in tasks.enumerate() {
                assert!(index < 512, "bounded owned thread census");
                let Ok(task) = task else { continue };
                let Ok(children) = std::fs::read_to_string(task.path().join("children")) else {
                    continue;
                };
                for child in children
                    .split_whitespace()
                    .filter_map(|value| value.parse::<u32>().ok())
                {
                    tree(child, owned);
                }
            }
        }
    }
    fn process_identity(pid: u32) -> Option<(u32, u64)> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let (_, tail) = stat.rsplit_once(") ")?;
        if tail.starts_with('Z') {
            return None;
        }
        Some((pid, tail.split_whitespace().nth(19)?.parse().ok()?))
    }
    struct TestChild(Child);
    impl TestChild {
        fn terminate(&mut self) -> std::io::Result<std::process::ExitStatus> {
            if let Some(status) = self.0.try_wait()? {
                return Ok(status);
            }
            self.0.kill()?;
            let until = Instant::now() + Duration::from_secs(2);
            loop {
                if let Some(status) = self.0.try_wait()? {
                    return Ok(status);
                }
                if Instant::now() >= until {
                    return Err(std::io::Error::new(
                        ErrorKind::TimedOut,
                        "owned test child did not reap after SIGKILL",
                    ));
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    }
    impl Drop for TestChild {
        fn drop(&mut self) {
            if let Err(error) = self.terminate() {
                let _ = writeln!(std::io::stderr(), "test child cleanup failed: {error}");
            }
        }
    }
    #[test]
    fn test_child_scope_lookup_panic_reaps_worker_thread_child() {
        let child = TestChild(Command::new("/usr/bin/sleep").arg("30").spawn().unwrap());
        let pid = child.0.id();
        let identity = process_identity(pid).expect("owned sleep is executing");
        let mut owned = Vec::new();
        tree(std::process::id(), &mut owned);
        assert!(owned.contains(&pid), "child of libtest worker was missed");
        let started = Instant::now();
        let result = std::panic::catch_unwind(move || {
            let _guard = child;
            panic!("injected scope lookup assertion failure");
        });
        assert!(result.is_err());
        assert!(started.elapsed() < Duration::from_secs(3));
        assert_ne!(process_identity(pid), Some(identity));
        assert!(
            !Path::new(&format!("/proc/{pid}")).exists(),
            "panic guard must reap, not leave a zombie"
        );
    }
    #[test]
    fn test_child_termination_preserves_already_exited_status() {
        use std::os::unix::process::ExitStatusExt;
        let mut child = TestChild(Command::new("/usr/bin/true").spawn().unwrap());
        assert!(child.0.wait().unwrap().success());
        let status = child.terminate().unwrap();
        assert_eq!(status.code(), Some(0));
        assert_eq!(
            status.signal(),
            None,
            "prior exit must never count as SIGKILL"
        );
    }
    #[test]
    #[ignore = "requires explicit CEF158 runtime/helper and coordinated native slot"]
    fn continuous_host_death_retires_scope_without_host_cleanup() {
        const CHILD: &str = "WLR_CEF_DAILY_HOST_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let root =
                Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/web/daily-geometry");
            let mut owner = CefInstance::launch_project_scaled(
                &native_config(),
                WebAssets::open(&root, "static.html").unwrap(),
                CefViewport::new([128, 96], 120).unwrap(),
            )
            .unwrap();
            let paint = native_frame(&mut owner, geometry_corners);
            owner
                .view_mut(crate::CefViewId::FIRST)
                .unwrap()
                .recycle_paint(paint)
                .unwrap();
            println!("\nDAILY_SCOPE={}", owner.instance.scope().unwrap());
            std::io::stdout().flush().unwrap();
            loop {
                let mut page = owner.view_mut(crate::CefViewId::FIRST).unwrap();
                if let CefPoll::Frame(paint) = page.poll_frame().unwrap() {
                    page.recycle_paint(paint).unwrap();
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        let mut child=TestChild(Command::new(std::env::current_exe().unwrap()).args(["--exact","cef_session::recovery_tests::continuous_host_death_retires_scope_without_host_cleanup","--ignored","--nocapture"]).env(CHILD,"1").stdout(Stdio::piped()).spawn().unwrap());
        let mut output = child.0.stdout.take().unwrap();
        let flags = rustix::fs::fcntl_getfl(&output).unwrap();
        rustix::fs::fcntl_setfl(&output, flags | OFlags::NONBLOCK).unwrap();
        let until = Instant::now() + Duration::from_secs(12);
        let mut text = String::new();
        let scope = loop {
            let mut bytes = [0; 2048];
            match output.read(&mut bytes) {
                Ok(count) => text.push_str(&String::from_utf8_lossy(&bytes[..count])),
                Err(error) if error.kind() == ErrorKind::WouldBlock => {}
                Err(error) => panic!("{error}"),
            }
            if let Some(scope) = text
                .lines()
                .find_map(|line| line.strip_prefix("DAILY_SCOPE="))
            {
                break scope.to_owned();
            }
            assert!(
                child.0.try_wait().unwrap().is_none(),
                "host exited beforefirstpaint: {text}"
            );
            if Instant::now() >= until {
                panic!("host startup timeout: {text}");
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        let mut owned = Vec::new();
        tree(child.0.id(), &mut owned);
        let group = owned
            .iter()
            .find_map(|pid| {
                std::fs::read_to_string(format!("/proc/{pid}/cgroup"))
                    .ok()
                    .and_then(|groups| {
                        groups.lines().find_map(|line| {
                            line.strip_prefix("0::")
                                .filter(|path| {
                                    Path::new(path).file_name()
                                        == Some(std::ffi::OsStr::new(&scope))
                                })
                                .map(str::to_owned)
                        })
                    })
            })
            .expect("owned kernel scope");
        let cgroup = Path::new("/sys/fs/cgroup").join(group.trim_start_matches('/'));
        use std::os::unix::fs::MetadataExt;
        let expected = std::fs::metadata(native_config().helper).unwrap();
        let members = std::fs::read_to_string(cgroup.join("cgroup.procs")).unwrap();
        let scoped: Vec<u32> = members
            .split_whitespace()
            .map(|value| value.parse().unwrap())
            .collect();
        assert!(scoped.len() <= 128, "owned scope TasksMax remains enforced");
        assert!(
            scoped.iter().any(|pid| {
                let args = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
                let bootstrap = args
                    .split(|byte| *byte == 0)
                    .any(|arg| arg == b"--caps-bootstrap");
                let executable =
                    std::fs::metadata(format!("/proc/{pid}/exe")).is_ok_and(|actual| {
                        actual.dev() == expected.dev() && actual.ino() == expected.ino()
                    });
                bootstrap && executable && owned.contains(pid)
            }),
            "owned bootstrap identity and kernel scope membership"
        );
        owned.extend(scoped);
        owned.sort_unstable();
        owned.dedup();
        let identities: Vec<_> = owned
            .iter()
            .filter_map(|pid| process_identity(*pid))
            .collect();
        println!("host death census scope={scope}; identities={identities:?}");
        use std::os::unix::process::ExitStatusExt;
        let until = Instant::now() + Duration::from_secs(7);
        let status = child.terminate().unwrap();
        assert_eq!(
            status.signal(),
            Some(9),
            "host must be SIGKILLed, not exit/panic and clean up itself: {status}"
        );
        while cgroup.exists()
            || identities
                .iter()
                .any(|identity| process_identity(identity.0) == Some(*identity))
        {
            assert!(
                Instant::now() < until,
                "independent hostEOF cleanup; scope={scope}; tree={owned:?}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            Instant::now() < until,
            "shared signal/reap/scope cleanup deadline"
        );
        println!(
            "hostSIGKILL→bootstrapEOF→CEFclose→scopegone PASS; owned{}processes",
            owned.len()
        );
    }
    #[test]
    fn stopping_at_last_epoch_does_not_require_another_epoch() {
        assert_eq!(
            next_epoch(u64::from(u32::MAX), false).unwrap(),
            u64::from(u32::MAX)
        );
        assert!(next_epoch(u64::from(u32::MAX), true).is_err());
        assert_eq!(
            next_epoch(u64::from(u32::MAX) - 1, true).unwrap(),
            u64::from(u32::MAX)
        );
    }
}

#[cfg(test)]
#[path = "cef_supervisor_health_tests.rs"]
mod supervisor_health_tests;

#[cfg(test)]
mod activity_pcm_tests {
    use super::*;

    #[test]
    fn startup_pause_ack_budget_starts_at_first_ready() {
        let mut owner = recovery_tests::inert_owner();
        let before_ready = owner.instance.started;
        let ready = before_ready + Duration::from_secs(6);
        owner.views.open[0]
            .activity
            .request(crate::CefBrowserActivity::Paused);
        owner
            .instance
            .service_activity(owner.views.first_mut(), before_ready)
            .unwrap();
        assert!(
            owner.instance.priority.pending(),
            "send the pause before Ready"
        );
        owner
            .instance
            .service_activity(owner.views.first_mut(), ready)
            .unwrap();

        owner.views.open[0].activity_clock_from = Some(ready);
        owner
            .instance
            .service_activity(
                owner.views.first_mut(),
                ready + crate::cef_activity::ACK_BUDGET - Duration::from_nanos(1),
            )
            .unwrap();
        assert!(matches!(
            owner.instance.service_activity(
                owner.views.first_mut(),
                ready + crate::cef_activity::ACK_BUDGET
            ),
            Err(WebError::Limit(
                "browser activity applied acknowledgement timeout"
            ))
        ));
    }

    #[test]
    fn first_activity_ack_starts_the_activity_clock() {
        let mut owner = recovery_tests::inert_owner();
        let started = owner.instance.started;
        owner.views.open[0]
            .activity
            .request(crate::CefBrowserActivity::Paused);
        owner
            .instance
            .service_activity(owner.views.first_mut(), started)
            .unwrap();
        assert_eq!(owner.views.open[0].activity_clock_from, None);

        let before = Instant::now();
        owner
            .instance
            .accept_activity(
                owner.views.first_mut(),
                true,
                crate::cef_activity::Reply {
                    serial: 1,
                    paused: true,
                    paint_floor: 0,
                    pcm_epoch: 0,
                },
            )
            .unwrap();
        let anchor = owner.views.open[0]
            .activity_clock_from
            .expect("an applied ACK proves Ready and starts the activity clock");
        assert!(before <= anchor && anchor <= Instant::now());

        // The next command measures its ACK budget from that anchor.
        owner.views.open[0]
            .activity
            .request(crate::CefBrowserActivity::Active);
        owner
            .instance
            .service_activity(owner.views.first_mut(), anchor)
            .unwrap();
        owner
            .instance
            .service_activity(
                owner.views.first_mut(),
                anchor + crate::cef_activity::ACK_BUDGET - Duration::from_nanos(1),
            )
            .unwrap();
        assert!(matches!(
            owner.instance.service_activity(
                owner.views.first_mut(),
                anchor + crate::cef_activity::ACK_BUDGET
            ),
            Err(WebError::Limit(
                "browser activity applied acknowledgement timeout"
            ))
        ));
    }

    #[test]
    fn applied_ack_preserves_pcm_epoch_already_observed_on_other_pipe() {
        let mut owner = recovery_tests::inert_owner();
        owner.instance.local_audio = true;
        owner.views.open[0]
            .activity
            .request(crate::CefBrowserActivity::Paused);
        owner.views.open[0]
            .activity
            .pending_control(crate::CefViewId::FIRST, Instant::now())
            .unwrap();
        let packet = |sequence, nanos| Header {
            kind: crate::cef_ipc::Kind::Pcm,
            generation: 9,
            sequence,
            nanos,
            width: 48000,
            height: 2,
            payload: 16,
        };
        owner.instance.pcm_payload = vec![0; 16];
        owner
            .instance
            .accept_pcm(&owner.views, packet(0, 0))
            .unwrap();
        assert!(owner.instance.pcm.is_empty());
        owner
            .instance
            .accept_activity(
                owner.views.first_mut(),
                true,
                crate::cef_activity::Reply {
                    serial: 1,
                    paused: true,
                    paint_floor: 12,
                    pcm_epoch: 9,
                },
            )
            .unwrap();
        assert_eq!(
            (
                owner.instance.pcm_packet_sequence,
                owner.instance.pcm_received_frames
            ),
            (1, 2)
        );
        owner.instance.pcm_payload = vec![0; 16];
        owner
            .instance
            .accept_pcm(&owner.views, packet(1, crate::audio::pcm_nanos(2).unwrap()))
            .unwrap();
        assert_eq!(
            (
                owner.instance.pcm_packet_sequence,
                owner.instance.pcm_received_frames
            ),
            (2, 4)
        );
        assert!(owner.instance.pcm.is_empty());
        owner.instance.observe_pcm_epoch(10);
        assert_eq!(
            (
                owner.instance.pcm_packet_sequence,
                owner.instance.pcm_received_frames
            ),
            (0, 0)
        );
    }
}
