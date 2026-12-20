//! `wlr-video-hwdec`: the VA-API decode helper of the installation (decisions
//! `video/vaapi-decode`, `video/vaapi-helper-install-binary`).
//!
//! The display process starts this binary for one video at a time; it decodes
//! its stdin with FFmpeg and VA-API and hands frames over as dmabufs on the
//! transport of [`wlr_video::hw::protocol`]. It is the only program of the
//! installation that links FFmpeg, so no other process pays for loading it.
//!
//! - `ffi`: the safe owner of the C shim (`shim.c`), the only `unsafe` here.
//! - `helper`: argument parsing, the decode loop and the transport.
//!
//! A build without the shim (other OSes, or Linux without FFmpeg development
//! files) refuses every run with the usage status; the owner then decodes on
//! the CPU with reason `start-failure`.

#[cfg(all(target_os = "linux", wlr_video_hwdec_shim))]
mod ffi;
#[cfg(all(target_os = "linux", wlr_video_hwdec_shim))]
mod helper;

fn main() {
    std::process::exit(run());
}

#[cfg(all(target_os = "linux", wlr_video_hwdec_shim))]
fn run() -> i32 {
    helper::main(std::env::args_os().skip(1))
}

#[cfg(not(all(target_os = "linux", wlr_video_hwdec_shim)))]
fn run() -> i32 {
    eprintln!("wlr-video-hwdec: built without the VA-API shim");
    wlr_video::hw::protocol::Exit::Usage as i32
}
