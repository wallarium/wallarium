//! Hardware (VA-API) video decoding with frames delivered as dmabufs
//! (decision `video/vaapi-decode`).
//!
//! - [`path`]: which decoder a video starts with and why (pure, all OSes).
//! - `protocol`: the helper's wire format (pure, all OSes).
//! - `ffi` and `helper`: the decode helper process, Linux builds with the shim only.

pub mod path;
#[cfg_attr(
    not(all(target_os = "linux", wlr_video_vaapi)),
    allow(
        dead_code,
        reason = "wire format is shared with the Linux VA-API helper"
    )
)]
pub(crate) mod protocol;
#[cfg(target_os = "linux")]
pub(crate) mod release;

#[cfg(all(target_os = "linux", wlr_video_vaapi))]
mod ffi;
#[cfg(all(target_os = "linux", wlr_video_vaapi))]
pub(crate) mod helper;

use std::ffi::OsString;

/// Runs the hardware decode helper in this process and returns its exit status.
///
/// The process that renders starts itself (or, in tests, the `wlr-video-hwdec`
/// binary) with these arguments; see [`crate::use_hwdec_helper`]. Builds without
/// the shim and other OSes return the usage status at once.
pub fn helper_main(args: impl Iterator<Item = OsString>) -> i32 {
    #[cfg(all(target_os = "linux", wlr_video_vaapi))]
    {
        helper::main(args)
    }
    #[cfg(not(all(target_os = "linux", wlr_video_vaapi)))]
    {
        drop(args);
        protocol::Exit::Usage as i32
    }
}
