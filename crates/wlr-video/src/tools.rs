//! Trusted FFmpeg executables and the VAAPI render node, resolved once per process.
//!
//! Tools come from `WLR_TOOL_FFMPEG` / `WLR_TOOL_FFPROBE` (absolute) or the fixed
//! system directories, never `PATH` ([`wlr_host_env::TrustedExecutable`]). The VAAPI
//! device is the node the process pinned with [`use_vaapi_render_node`] (the display
//! process pins the node of its wgpu adapter), otherwise `WLR_RENDER_NODE` or the
//! lowest verified render node. The first use resolves; later spawns reuse the
//! result, including a failure.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use wlr_host_env::{TrustedExecutable, Visibility};

use crate::{VideoError, hw::protocol::Interface};

static FFMPEG: OnceLock<Result<TrustedExecutable, String>> = OnceLock::new();
static FFPROBE: OnceLock<Result<TrustedExecutable, String>> = OnceLock::new();
static VAAPI_NODE: OnceLock<Result<PathBuf, String>> = OnceLock::new();
static HWDEC_HELPER: OnceLock<PathBuf> = OnceLock::new();

fn unavailable(reason: &str) -> VideoError {
    VideoError::Io(std::io::Error::new(
        std::io::ErrorKind::NotFound,
        reason.to_owned(),
    ))
}

fn tool(
    cell: &'static OnceLock<Result<TrustedExecutable, String>>,
    name: &str,
    setting: &'static str,
) -> Result<&'static Path, VideoError> {
    cell.get_or_init(|| {
        TrustedExecutable::resolve(name, setting, Visibility::Host)
            .map_err(|error| format!("trusted {name} unavailable: {error}"))
    })
    .as_ref()
    .map(TrustedExecutable::path)
    .map_err(|reason| unavailable(reason))
}

/// The trusted `ffmpeg` decoder executable.
pub(crate) fn ffmpeg() -> Result<&'static Path, VideoError> {
    tool(&FFMPEG, "ffmpeg", "WLR_TOOL_FFMPEG")
}

/// The trusted `ffprobe` metadata executable.
pub(crate) fn ffprobe() -> Result<&'static Path, VideoError> {
    tool(&FFPROBE, "ffprobe", "WLR_TOOL_FFPROBE")
}

/// Returns the trusted `ffmpeg` executable for generating synthetic test inputs.
///
/// Uses the decoder's [`TrustedExecutable`] resolution with `WLR_TOOL_FFMPEG`
/// or fixed system directories.
///
/// # Errors
/// A trusted `ffmpeg` executable could not be resolved.
#[cfg(feature = "test-support")]
pub fn trusted_ffmpeg() -> Result<&'static Path, VideoError> {
    ffmpeg()
}

/// Returns the trusted `ffprobe` executable for inspecting synthetic test inputs.
///
/// Uses the metadata probe's [`TrustedExecutable`] resolution with `WLR_TOOL_FFPROBE`
/// or fixed system directories.
///
/// # Errors
/// A trusted `ffprobe` executable could not be resolved.
#[cfg(feature = "test-support")]
pub fn trusted_ffprobe() -> Result<&'static Path, VideoError> {
    ffprobe()
}

/// Pins the VAAPI render node of this process before any hardware decode, so
/// video decodes on the GPU the process renders on.
///
/// # Errors
/// `node` is not a verified render node, or the process already resolved or
/// pinned a different one (pinning is once per process).
pub fn use_vaapi_render_node(node: PathBuf) -> Result<(), VideoError> {
    wlr_host_env::drm::verify_node(&node)
        .map_err(|error| unavailable(&format!("VAAPI render node unavailable: {error}")))?;
    pin(&VAAPI_NODE, node)
}

fn pin(cell: &OnceLock<Result<PathBuf, String>>, node: PathBuf) -> Result<(), VideoError> {
    let resolved = cell.get_or_init(|| Ok(node.clone()));
    if resolved.as_ref() == Ok(&node) {
        return Ok(());
    }
    Err(unavailable(&format!(
        "VAAPI render node already resolved as {resolved:?}, not {}",
        node.display()
    )))
}

/// The render node for VAAPI decoding. Its absence is a hardware start failure,
/// which the decode owner turns into the existing single software attempt.
pub(crate) fn vaapi_node() -> Result<&'static Path, VideoError> {
    VAAPI_NODE
        .get_or_init(|| match wlr_host_env::drm::select_render_node() {
            Ok(Some(node)) => Ok(node),
            Ok(None) => Err("VAAPI unavailable: no DRM render node".to_owned()),
            Err(error) => Err(format!("VAAPI render node unavailable: {error}")),
        })
        .as_deref()
        .map_err(|reason| unavailable(reason))
}

/// The driver interfaces the helper tries on that node, best first.
pub(crate) fn decode_interfaces() -> Result<Vec<Interface>, VideoError> {
    wlr_host_env::drm::driver_of_node(vaapi_node()?)
        .map(|driver| Interface::of_driver(&driver))
        .map_err(|error| unavailable(&format!("driver of the render node: {error}")))
}

/// Names the `wlr-video-hwdec` program of the installation that runs the
/// hardware decode helper, once per process (decision
/// `video/vaapi-helper-install-binary`). The caller has admitted it as a
/// trusted executable and keeps it pinned while the process may spawn it.
/// Without it the VA-API path is unavailable (`no-helper`).
///
/// # Errors
/// A different helper was already named.
pub fn use_hwdec_helper(program: PathBuf) -> Result<(), VideoError> {
    let pinned = HWDEC_HELPER.get_or_init(|| program.clone());
    if *pinned == program {
        return Ok(());
    }
    Err(unavailable(&format!(
        "hardware decode helper already named as {}",
        pinned.display()
    )))
}

/// The hardware decode helper program, if named.
pub(crate) fn hwdec_helper() -> Option<&'static Path> {
    HWDEC_HELPER.get().map(PathBuf::as_path)
}

/// The VA-API render node, or why there is none, for [`crate::hw::path::select`].
pub fn vaapi_render_node() -> Result<PathBuf, String> {
    vaapi_node()
        .map(Path::to_path_buf)
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pinned_node_is_kept_and_never_replaced() {
        let cell = OnceLock::new();
        pin(&cell, PathBuf::from("/dev/dri/renderD129")).unwrap();
        pin(&cell, PathBuf::from("/dev/dri/renderD129")).unwrap();
        assert!(pin(&cell, PathBuf::from("/dev/dri/renderD128")).is_err());
        assert_eq!(cell.get(), Some(&Ok(PathBuf::from("/dev/dri/renderD129"))));
        // A discovery result (even a failure) taken before pinning is not overridden.
        let discovered = OnceLock::from(Err::<PathBuf, _>("no node".to_owned()));
        assert!(pin(&discovered, PathBuf::from("/dev/dri/renderD128")).is_err());
    }
}
