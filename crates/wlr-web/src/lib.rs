//! Bounded Chromium offscreen rendering with isolated resources and owned process lifetime.
//!
//! [`CefSession::launch_project`] streams owned CEF135 CPU paints from a securely rooted
//! project under mandatory aggregate memory/PID caps and network/filesystem isolation.
//! This limited offline HTML/CSS/JS profile supports the bounded WE audio listener
//! and explicit local-media/WebAudio capture capability. Typed user-property ingress
//! is source WIP with separate callback ACK and paint identity; see the crate README.
//! A fixed configured-FPS General callback is source WIP after document readiness.
//! Explicit bounded pointer injection is prepared separately; no native/global input source.
//! Other general properties, keyboard/touch, GPU/WebGL remain unsupported. Browser activity is an asynchronous per-session lifecycle boundary. [`WebProbe`] remains a synchronous,
//! trusted-first-party screenshot diagnostic, with no aggregate browser resource caps.
//!
//! The browser runtime (sandbox, resource scope, descriptor transport, GPU
//! selection, CEF itself, the probe and the asset server) exists on Linux only;
//! elsewhere the crate holds the shared vocabulary and wire protocol, and Web
//! wallpapers are unavailable (decision `platform/cfg-module-boundary`, `docs/behavior/web.md` «Изоляция»).
// Off Linux nothing drives the protocol modules: type-checked, otherwise unused.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

#[cfg(target_os = "linux")]
mod assets;
mod cef_activity;
pub use cef_activity::{CefBrowserActivity, CefBrowserActivityStatus};
mod cef_activation;
pub use cef_activation::{CefActivationReceipt, CefActivationState};
mod audio;
mod cef_control;
mod cef_pointer;
pub use cef_pointer::{CefPointerAdmission, CefPointerEvent, CefPointerTarget};
mod cef_damage;
#[cfg(target_os = "linux")]
mod cef_frames;
#[cfg(target_os = "linux")]
mod cef_general;
mod cef_identity;
pub use cef_identity::{
    CefDocumentState, CefFrameIdentity, CefSessionInstance, CefUserPropertyState, DocumentRevision,
    PropertyRevision,
};
#[cfg(target_os = "linux")]
mod cef_imports;
mod cef_lifetime;
mod cef_media;
pub use cef_media::{CefMediaPlayback, CefMediaProperties, CefMediaSnapshot, CefMediaThumbnail};
#[cfg(all(test, target_os = "linux"))]
mod cef_media_live_tests;
#[cfg(target_os = "linux")]
mod cef_media_state;
#[cfg(target_os = "linux")]
mod cef_media_wire;
#[cfg(target_os = "linux")]
mod cef_metrics;
#[cfg(test)]
mod cef_preset_fixture;
#[cfg(target_os = "linux")]
mod cef_properties;
#[cfg(target_os = "linux")]
mod cef_property_state;
#[cfg(target_os = "linux")]
mod cef_property_wire;
mod cef_rate;
#[cfg(target_os = "linux")]
mod cef_tools;
mod cef_viewport;
#[cfg(target_os = "linux")]
#[allow(dead_code, reason = "wired in the next change")]
mod cef_wayland;
pub use cef_lifetime::CefLifetime;
pub use cef_viewport::CefViewport;
#[cfg(target_os = "linux")]
mod browser;
mod timezone;
pub use timezone::validate_timezone;

#[cfg(target_os = "linux")]
pub use assets::WebAssets;
pub use audio::{AUDIO_BANDS, AudioState, OwnedPcm, PCM_CHUNK_FRAMES, SPECTRUM_MAX_AGE};
#[cfg(target_os = "linux")]
pub use browser::{BrowserConfig, WebProbe};

use std::time::Duration;

/// Maximum viewport dimension accepted before starting any browser work.
pub const MAX_DIMENSION: u32 = 2048;

/// Time from launching a CEF helper to delivering its first frame.
pub const CEF_FIRST_PAINT_BUDGET: Duration = Duration::from_secs(30);

#[cfg(target_os = "linux")]
const CEF_STARTUP_DEADLINE_ARG: &str = "--wlr-startup-deadline-ns=";

/// A validated offscreen viewport with a bounded RGBA allocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Viewport {
    width: u32,
    height: u32,
}

impl Viewport {
    /// Validates nonzero dimensions up to [`MAX_DIMENSION`].
    ///
    /// # Errors
    /// Returns an error for an empty or excessive viewport.
    pub fn new(width: u32, height: u32) -> Result<Self, WebError> {
        if width == 0 || height == 0 || width > MAX_DIMENSION || height > MAX_DIMENSION {
            return Err(WebError::Limit("viewport must be 1..=2048 on each axis"));
        }
        Ok(Self { width, height })
    }

    /// Returns the viewport width in pixels.
    pub fn width(self) -> u32 {
        self.width
    }

    /// Returns the viewport height in pixels.
    pub fn height(self) -> u32 {
        self.height
    }
}

/// An owned, top-left, tightly packed RGBA8 frame with straight alpha and sRGB RGB.
#[derive(Debug)]
pub struct ProbeFrame {
    /// Frame width in pixels.
    pub width: u32,
    /// Frame height in pixels.
    pub height: u32,
    /// Rows contain exactly `width * 4` bytes without padding.
    pub pixels: Vec<u8>,
    /// Actual elapsed wall time since document load when capture was requested.
    /// Browser time runs normally; this is not a compositor presentation timestamp.
    pub timestamp: Duration,
}

/// Failures of isolated probe validation, browser execution, and bounded frame transport.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum WebError {
    /// An operating system resource could not be opened or used.
    #[error("web probe I/O: {0}")]
    Io(#[from] std::io::Error),
    /// The required browser isolation could not be established.
    #[error("browser isolation unavailable: {0}")]
    IsolationUnavailable(String),
    /// An asset was outside the permitted relative namespace.
    #[error("invalid web asset: {0}")]
    Asset(String),
    /// A fixed memory, time, message, or operation budget was exceeded.
    #[error("web probe limit: {0}")]
    Limit(&'static str),
    /// An OOM in the browser scope caused an OOM kill.
    #[error("browser scope memory limit exhausted")]
    MemoryExhausted,
    /// Cleanup failed after a confirmed browser resource failure.
    #[error("{failure}")]
    RetirementFailed {
        /// The failure that prevented retirement.
        failure: Box<WebError>,
        /// The resource failure observed during retirement.
        #[source]
        cause: Box<dyn std::error::Error + Send + Sync>,
    },
    /// An explicit content capability has not been implemented by this profile.
    #[error("unsupported web capability: {0}")]
    Unsupported(&'static str),
    /// The browser or protocol rejected the requested operation.
    #[error("browser probe failed: {0}")]
    Browser(String),
    /// The browser session was stopped or invalidated by an earlier error.
    #[error("browser probe is stopped")]
    Stopped,
}

mod cef_ipc;
pub use cef_ipc::{OwnedPaint, PaintDamage, PaintPixels};

#[cfg(target_os = "linux")]
#[allow(
    unsafe_code,
    reason = "version-checked CEF135 FFI is confined to this module"
)]
mod cef;

/// Runs the dedicated CEF135 helper/subprocess entry point.
///
/// This function is for the `wlr-cef-helper` executable only, launched in the owned
/// sandbox. Application callers should use the host session, never invoke CEF in process.
///
/// # Errors
/// Rejects ABI mismatches, missing runtime resources and browser initialization failures.
/// # Safety
/// Call exactly once on the dedicated helper process main thread. Descriptor3/4 must
/// be exclusively inherited command/frame pipes, with no other Rust owners. Local
/// audio additionally requires the exclusive inherited `--wlr-pcm-fd` pipe (>=5).
/// The browser entry also adopts the inherited `--wlr-frame-fd` socket and, in the
/// accelerated profile, a separate `--wlr-gpu-frame-fd` socket. Their descriptor
/// numbers must be distinct and neither socket may already have a Rust owner.
/// No CEF initialization may exist in the process. The native runtime must be trusted.
#[cfg(target_os = "linux")]
#[allow(
    unsafe_code,
    reason = "dedicated helper process entry enforces exclusive descriptor/main-thread CEF contract"
)]
pub unsafe fn run_cef_helper() -> Result<(), WebError> {
    cef::run()
}

#[cfg(target_os = "linux")]
mod cef_gpu;
#[cfg(target_os = "linux")]
pub use cef_gpu::GpuSelection;

#[cfg(target_os = "linux")]
mod cef_gpu_frames;
#[cfg(target_os = "linux")]
pub use cef_gpu_frames::{GpuFrame, GpuFrameError, GpuFrameSink, SLOTS as CEF_GPU_SLOTS};
#[cfg(target_os = "linux")]
pub use cef_ipc::GpuSlot;

#[cfg(target_os = "linux")]
mod cef_session;
#[cfg(target_os = "linux")]
pub use cef_session::{
    CefConfig, CefPoll, CefRecovery, CefRecoveryPoll, CefRecoveryReason, CefRetirementDiagnostics,
    CefSession, fit_cef_viewport,
};

#[cfg(target_os = "linux")]
mod cef_caps;
#[cfg(target_os = "linux")]
mod cef_contained;
#[cfg(target_os = "linux")]
mod sandbox;

/// Runs the trusted resource-scope bootstrap used by the dedicated helper binary.
/// No browser code is loaded before actual cgroup kernel limits are checked.
///
/// # Errors
/// Refuses to execute the fixed sandbox command outside its verified owned scope.
#[cfg(target_os = "linux")]
pub fn run_cef_bootstrap() -> Result<(), WebError> {
    cef_caps::bootstrap()
}

#[cfg(target_os = "linux")]
mod cef_http;
mod cef_pcm;
mod cef_pcm_wire;
