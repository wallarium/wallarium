//! Builds the VA-API decode shim (`src/shim.c`) against the installed FFmpeg
//! headers on Linux (decisions `video/vaapi-decode`,
//! `video/vaapi-helper-install-binary`).
//!
//! Without FFmpeg development files the helper still builds: the shim is
//! compiled out (`wlr_video_hwdec_shim` unset) and the helper refuses every run
//! with the usage status, which its owner records as `start-failure` and
//! decodes on the CPU. Other OSes never build the shim.

fn main() {
    println!("cargo:rustc-check-cfg=cfg(wlr_video_hwdec_shim)");
    println!("cargo:rerun-if-changed=src/shim.c");
    println!("cargo:rerun-if-env-changed=WLR_VIDEO_BUILD_VAAPI");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("linux") {
        return;
    }
    if std::env::var_os("WLR_VIDEO_BUILD_VAAPI").is_some_and(|value| value == "0") {
        println!("cargo:warning=wlr-video-hwdec: VA-API shim disabled by WLR_VIDEO_BUILD_VAAPI=0");
        return;
    }
    let libraries = ["libavformat", "libavcodec", "libavutil"];
    // Probe all first without emitting link flags, so a partial set links nothing.
    for library in libraries {
        if let Err(error) = pkg_config::Config::new()
            .cargo_metadata(false)
            .probe(library)
        {
            println!(
                "cargo:warning=wlr-video-hwdec: VA-API shim compiled out ({library}: {error})"
            );
            return;
        }
    }
    let mut includes = Vec::new();
    for library in libraries {
        let found = pkg_config::Config::new()
            .probe(library)
            .expect("probed successfully just above");
        includes.extend(found.include_paths);
    }
    let mut build = cc::Build::new();
    build.file("src/shim.c").warnings(true).extra_warnings(true);
    for include in includes {
        build.include(include);
    }
    build.compile("wlr_video_hw_shim");
    println!("cargo:rustc-cfg=wlr_video_hwdec_shim");
}
