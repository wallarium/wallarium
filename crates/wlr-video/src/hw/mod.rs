//! Hardware (VA-API) video decoding with frames delivered as dmabufs
//! (decisions `video/vaapi-decode`, `video/vaapi-helper-install-binary`).
//!
//! - [`path`]: which decoder a video starts with and why (pure, all OSes).
//! - [`protocol`]: the helper's wire format (pure, all OSes).
//! - `release`: the owner's side of frame releases (Linux).
//!
//! The decoder itself runs in the `wlr-video-hwdec` binary of the
//! installation, the only one that links FFmpeg; it uses [`protocol`] and the
//! items re-exported below, so both sides of the transport share one
//! definition.

pub mod path;
pub mod protocol;
#[cfg(target_os = "linux")]
pub(crate) mod release;

pub use crate::ffmpeg_input::stdin_path;
pub use crate::frame::payload_adler32;
pub use crate::probe::FORMATS;
