//! Builds the VA-API decode shim (`src/hw/shim.c`) against the installed FFmpeg
//! headers on Linux (decision `video/vaapi-decode`).
//!
//! Without FFmpeg development files the crate still builds: the hardware path is
//! compiled out (`wlr_video_vaapi` unset) and reports `built-without-vaapi`. Other
//! OSes never build the shim; their decode path is the CPU one.

fn main() {
    println!("cargo:rustc-check-cfg=cfg(wlr_video_vaapi)");
    println!("cargo:rerun-if-changed=src/hw/shim.c");
    println!("cargo:rerun-if-env-changed=WLR_VIDEO_BUILD_VAAPI");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("linux") {
        return;
    }
    if std::env::var_os("WLR_VIDEO_BUILD_VAAPI").is_some_and(|value| value == "0") {
        println!("cargo:warning=wlr-video: VA-API decode disabled by WLR_VIDEO_BUILD_VAAPI=0");
        return;
    }
    let libraries = ["libavformat", "libavcodec", "libavutil"];
    // Probe all first without emitting link flags, so a partial set links nothing.
    for library in libraries {
        if let Err(error) = pkg_config::Config::new()
            .cargo_metadata(false)
            .probe(library)
        {
            println!("cargo:warning=wlr-video: VA-API decode compiled out ({library}: {error})");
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
    build
        .file("src/hw/shim.c")
        .warnings(true)
        .extra_warnings(true);
    for include in includes {
        build.include(include);
    }
    build.compile("wlr_video_hw_shim");
    println!("cargo:rustc-cfg=wlr_video_vaapi");
}
