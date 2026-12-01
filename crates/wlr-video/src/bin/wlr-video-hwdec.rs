//! Standalone hardware decode helper (decision `video/vaapi-decode`).
//!
//! The display process runs the same helper as a subcommand of itself; this
//! binary exists for tests of `wlr-video` (`CARGO_BIN_EXE_wlr-video-hwdec`).

fn main() {
    std::process::exit(wlr_video::hw::helper_main(std::env::args_os().skip(1)));
}
