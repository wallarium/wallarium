//! Builds the hardware decode shim (`src/shim.c`) on Linux, once per FFmpeg major
//! the helper supports (decisions `video/vaapi-decode`,
//! `video/vaapi-ffmpeg-runtime-load`). Only headers are needed: the shim loads
//! the libraries of its major at run time, nothing links them.
//!
//! `WLR_VIDEO_FFMPEG_INCLUDE` lists include directories, one FFmpeg major each,
//! preferred first and separated by `:` (the release build). Without it the shim
//! is built for the installed FFmpeg, found by pkg-config.
//!
//! Without FFmpeg headers the helper still builds: the shim is compiled out
//! (`wlr_video_hwdec_shim` unset) and the helper refuses every run with the
//! usage status, which its owner records as `start-failure` and decodes on the
//! CPU. Other OSes never build the shim.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

const INCLUDE_ENV: &str = "WLR_VIDEO_FFMPEG_INCLUDE";
const VULKAN_ENV: &str = "WLR_VIDEO_VULKAN_INCLUDE";

fn main() {
    println!("cargo:rustc-check-cfg=cfg(wlr_video_hwdec_shim)");
    println!("cargo:rerun-if-changed=src/shim.c");
    println!("cargo:rerun-if-env-changed=WLR_VIDEO_BUILD_VAAPI");
    println!("cargo:rerun-if-env-changed={INCLUDE_ENV}");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("linux") {
        return;
    }
    if std::env::var_os("WLR_VIDEO_BUILD_VAAPI").is_some_and(|value| value == "0") {
        println!("cargo:warning=wlr-video-hwdec: VA-API shim disabled by WLR_VIDEO_BUILD_VAAPI=0");
        return;
    }
    let majors: Vec<Vec<PathBuf>> = match std::env::var_os(INCLUDE_ENV) {
        Some(list) => std::env::split_paths(&list).map(listed_headers).collect(),
        None => match installed_headers() {
            Ok(includes) => vec![includes],
            Err(error) => {
                println!("cargo:warning=wlr-video-hwdec: VA-API shim compiled out ({error})");
                return;
            }
        },
    };
    let vulkan = vulkan_headers();
    for (index, includes) in majors.iter().enumerate() {
        let mut build = cc::Build::new();
        if let Some(directory) = &vulkan {
            build.include(directory).define("WLR_VULKAN_HEADERS", None);
        }
        build
            .file("src/shim.c")
            .includes(includes)
            .define("WLR_HW_SHIM", symbol(index).as_str())
            .warnings(true)
            .extra_warnings(true)
            .compile(&symbol(index));
    }
    let output = std::env::var_os("OUT_DIR").expect("cargo sets OUT_DIR for build scripts");
    std::fs::write(Path::new(&output).join("shims.rs"), table(majors.len()))
        .expect("OUT_DIR is writable");
    println!("cargo:rustc-cfg=wlr_video_hwdec_shim");
}

/// The include directory of the Vulkan headers: `WLR_VIDEO_VULKAN_INCLUDE` (then
/// their absence is a build error) or the system's. Without them the helper
/// decodes through VA-API only.
fn vulkan_headers() -> Option<PathBuf> {
    println!("cargo:rerun-if-env-changed={VULKAN_ENV}");
    let named = std::env::var_os(VULKAN_ENV).map(PathBuf::from);
    let directory = named.clone().unwrap_or_else(|| "/usr/include".into());
    if directory.join("vulkan/vulkan.h").is_file() {
        return Some(directory);
    }
    assert!(
        named.is_none(),
        "{VULKAN_ENV}: {} does not hold vulkan/vulkan.h",
        directory.display()
    );
    println!(
        "cargo:warning=wlr-video-hwdec: no Vulkan headers, NVIDIA GPUs will decode through VA-API"
    );
    None
}

/// One directory of `WLR_VIDEO_FFMPEG_INCLUDE`. Without FFmpeg headers in it the
/// compiler would silently take the system's, so that is a build error.
fn listed_headers(directory: PathBuf) -> Vec<PathBuf> {
    let version = directory.join("libavcodec/version_major.h");
    assert!(
        version.is_file(),
        "{INCLUDE_ENV}: {} does not exist; every entry must hold the headers of one FFmpeg major",
        version.display()
    );
    println!("cargo:rerun-if-changed={}", version.display());
    vec![directory]
}

/// Include directories of the installed FFmpeg; nothing is linked.
fn installed_headers() -> Result<Vec<PathBuf>, String> {
    let mut includes = Vec::new();
    for library in ["libavformat", "libavcodec", "libavutil"] {
        let found = pkg_config::Config::new()
            .cargo_metadata(false)
            .probe(library)
            .map_err(|error| format!("{library}: {error}"))?;
        includes.extend(found.include_paths);
    }
    Ok(includes)
}

/// The exported table of the shim built for the major at `index` of the list.
fn symbol(index: usize) -> String {
    format!("wlr_video_hw_shim_{index}")
}

/// The Rust side of the list, included by `src/ffi.rs`.
fn table(count: usize) -> String {
    let mut statics = String::new();
    let mut entries = String::new();
    for index in 0..count {
        let name = symbol(index);
        writeln!(statics, "    static {name}: Shim;").expect("writing to a String");
        write!(entries, "&{name}, ").expect("writing to a String");
    }
    format!(
        "unsafe extern \"C\" {{\n{statics}}}\n\
         fn shims() -> [&'static Shim; {count}] {{\n    \
         // SAFETY: each static is a constant table defined by the shim compiled in build.rs.\n    \
         unsafe {{ [{entries}] }}\n}}\n"
    )
}
