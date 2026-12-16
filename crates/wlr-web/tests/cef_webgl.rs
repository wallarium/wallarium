//! Current-profile capability diagnostic, not a fluid-wallpaper compatibility claim.
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::Value;
use wlr_content::{AlphaMode, ColorSpace, CpuFrameView, PixelFormat};
use wlr_render::{FrameRenderer, Gpu};
use wlr_web::{CefConfig, CefInstance, CefLifetime, CefPoll, CefViewport, OwnedPaint, WebAssets};

const WIDTH: usize = 128;
const HEIGHT: usize = 160;
const REPORT_HEIGHT: usize = 128;
const REPORT_BYTES: usize = WIDTH * REPORT_HEIGHT / 8;
const MAX_JSON: usize = REPORT_BYTES - 10;

fn checksum(bytes: &[u8]) -> u32 {
    bytes.iter().fold(2_166_136_261, |hash, byte| {
        (hash ^ u32::from(*byte)).wrapping_mul(16_777_619)
    })
}

fn decode_report(pixels: &[u8]) -> Result<Option<Value>, &'static str> {
    if pixels.len() != WIDTH * HEIGHT * 4 {
        return Err("incorrect physical frame length");
    }
    let mut bytes = [0_u8; REPORT_BYTES];
    for (index, pixel) in pixels[..WIDTH * REPORT_HEIGHT * 4]
        .as_chunks::<4>()
        .0
        .iter()
        .enumerate()
    {
        let bit = match *pixel {
            [0, 0, 0, 255] => 0,
            [255, 255, 255, 255] => 1,
            _ => return Err("nonbinary or nonopaque diagnostic pixel"),
        };
        bytes[index / 8] |= bit << (7 - index % 8);
    }
    if bytes.iter().all(|byte| *byte == 0) {
        return Ok(None); // Initial paint before first-party JS publishes its report.
    }
    if &bytes[..4] != b"WGL1" {
        return Err("incorrect diagnostic magic");
    }
    let length = usize::from(u16::from_be_bytes([bytes[4], bytes[5]]));
    if length == 0 || length > MAX_JSON {
        return Err("diagnostic payload length exceeds fixed canvas");
    }
    let payload = &bytes[6..6 + length];
    let actual = u32::from_be_bytes(
        bytes[6 + length..10 + length]
            .try_into()
            .expect("bounded four checksum bytes"),
    );
    if checksum(payload) != actual {
        return Err("diagnostic checksum mismatch");
    }
    let report: Value = serde_json::from_slice(payload).map_err(|_| "invalid diagnostic JSON")?;
    if report["schema"].as_u64() != Some(1)
        || !matches!(
            report["context"].as_str(),
            Some("none" | "webgl2" | "webgl" | "experimental-webgl")
        )
        || report["outcome"].as_str().is_none()
    {
        return Err("invalid diagnostic schema or context");
    }
    Ok(Some(report))
}

fn literal_output(pixels: &[u8]) -> bool {
    pixels.len() == WIDTH * HEIGHT * 4
        && (REPORT_HEIGHT..HEIGHT).all(|y| {
            (0..WIDTH).all(|x| {
                pixels[(y * WIDTH + x) * 4..(y * WIDTH + x + 1) * 4]
                    == if x < WIDTH / 2 {
                        [0, 0, 255, 255] // Red FBO clear, BGRA.
                    } else {
                        [0, 255, 0, 255] // Green shader draw, BGRA.
                    }
            })
        })
}

// This is bounded first-party driver reporting, not security authority or a
// substitute for the appointment's exact render-node/ICD/ELF provenance.
fn validate_hardware_renderer(report: &Value) -> Result<(), &'static str> {
    let gpu = &report["gpu"];
    for (field, cap) in [
        ("vendor", 64),
        ("renderer", 96),
        ("unmaskedVendor", 64),
        ("unmaskedRenderer", 160),
    ] {
        if gpu[field]
            .as_str()
            .is_none_or(|value| value.is_empty() || value.len() > cap)
        {
            return Err("missing or oversized actual GPU renderer diagnostic");
        }
    }
    if gpu["debug"].as_bool() != Some(true) {
        return Err("actual unmasked GPU renderer unavailable");
    }
    let renderer = gpu["unmaskedRenderer"]
        .as_str()
        .ok_or("missing unmasked renderer")?
        .to_ascii_lowercase();
    if [
        "swiftshader",
        "llvmpipe",
        "lavapipe",
        "softpipe",
        "software",
    ]
    .iter()
    .any(|marker| renderer.contains(marker))
    {
        return Err("software renderer is not hardware qualification");
    }
    let vendor = gpu["unmaskedVendor"]
        .as_str()
        .ok_or("missing unmasked vendor")?
        .to_ascii_lowercase();
    if !vendor.contains("intel") || !renderer.contains("intel") {
        return Err("actual renderer/vendor differs from automatic Intel hardware policy");
    }
    if !renderer.contains("angle") || !renderer.contains("vulkan") {
        return Err("actual renderer does not identify requested ANGLE/Vulkan path");
    }
    Ok(())
}

fn validate_capability(report: &Value) -> Result<(), &'static str> {
    if report["outcome"].as_str() != Some("rendered") {
        return Err("current CEF profile did not render the half-float probe");
    }
    let webgl2 = match report["context"].as_str() {
        Some("webgl2") => true,
        Some("webgl" | "experimental-webgl") => false,
        _ => return Err("no selected WebGL context"),
    };
    let attempts = report["attempts"]
        .as_array()
        .ok_or("missing context attempts")?;
    let expected = ["webgl2", "webgl", "experimental-webgl"];
    let count = match report["context"].as_str() {
        Some("webgl2") => 1,
        Some("webgl") => 2,
        _ => 3,
    };
    if attempts.len() != count
        || attempts.iter().enumerate().any(|(i, attempt)| {
            attempt["name"].as_str() != Some(expected[i])
                || attempt["available"].as_bool() != Some(i + 1 == count)
        })
    {
        return Err("incorrect WebGL2 to WebGL1 fallback trace");
    }
    let linear_name = if webgl2 {
        "OES_texture_float_linear"
    } else {
        "OES_texture_half_float_linear"
    };
    let linear = report["extensions"][linear_name]
        .as_bool()
        .ok_or("missing exact linear extension result")?;
    if report["linearFiltering"].as_bool() != Some(linear)
        || report["authoredShadingBloomDowngrade"].as_bool() != Some(!linear)
        || report["error"].as_u64() != Some(0)
    {
        return Err("incorrect linear downgrade or nonzero render GL error");
    }
    if !webgl2 && report["extensions"]["OES_texture_half_float"].as_bool() != Some(true) {
        return Err("WebGL1 half-float type extension absent");
    }
    let formats = report["formats"]
        .as_array()
        .ok_or("missing format results")?;
    // Numeric GL enums are independent of the fixture's reported format names.
    let tuples: &[(&str, u64, u64, u64)] = if webgl2 {
        &[
            ("RGBA16F", 0x881a, 0x1908, 0x140b),
            ("RG16F", 0x822f, 0x8227, 0x140b),
            ("R16F", 0x822d, 0x1903, 0x140b),
        ]
    } else {
        &[("RGBA", 0x1908, 0x1908, 0x8d61)]
    };
    if formats.len() != tuples.len()
        || formats.iter().zip(tuples).any(|(format, (name, internal, layout, kind))| {
            format["name"].as_str() != Some(*name)
                || format["internal"].as_u64() != Some(*internal)
                || format["format"].as_u64() != Some(*layout)
                || format["type"].as_u64() != Some(*kind)
                || format["status"].as_u64().is_none()
                || format["error"].as_u64().is_none()
        })
        || formats[0]["status"].as_u64() != Some(0x8cd5) // FRAMEBUFFER_COMPLETE
        || formats[0]["error"].as_u64() != Some(0)
        || report["selected"]["rgba"].as_str() != Some(tuples[0].0)
    {
        return Err("missing or incomplete half-float RGBA target");
    }
    if webgl2 {
        let supported = |index: usize| {
            formats[index]["status"].as_u64() == Some(0x8cd5)
                && formats[index]["error"].as_u64() == Some(0)
        };
        let rg = if supported(1) { "RG16F" } else { "RGBA16F" };
        let r = if supported(2) { "R16F" } else { rg };
        if report["selected"]["rg"].as_str() != Some(rg)
            || report["selected"]["r"].as_str() != Some(r)
        {
            return Err("incorrect R to RG to RGBA fallback");
        }
    } else if report["selected"]["rg"].as_str() != Some("RGBA")
        || report["selected"]["r"].as_str() != Some("RGBA")
    {
        return Err("incorrect WebGL1 RGBA format fallback");
    }
    let shader = report["shader"]
        .as_array()
        .ok_or("missing shader results")?;
    if shader.len() != 6
        || shader
            .iter()
            .any(|stage| stage["ok"].as_bool() != Some(true))
    {
        return Err("shader compile or program link failed");
    }
    if report["samples"] != serde_json::json!([[255, 0, 0, 255], [0, 255, 0, 255]]) {
        return Err("default framebuffer readPixels differs from independent red/green oracle");
    }
    Ok(())
}

fn verify_gpu(gpu: &Gpu, renderer: &mut FrameRenderer, frame: &OwnedPaint) -> Result<(), String> {
    renderer
        .upload(
            gpu,
            CpuFrameView {
                pixels: &frame.pixels,
                width: frame.width,
                height: frame.height,
                stride: frame.stride,
                timestamp: frame.timestamp,
                format: PixelFormat::Bgra8,
                alpha: AlphaMode::Opaque,
                color: ColorSpace::Srgb,
            },
        )
        .map_err(|error| format!("upload: {error}"))?;
    let rgba = renderer
        .capture(gpu, [frame.width, frame.height])
        .map_err(|error| format!("capture: {error}"))?;
    if rgba.len() != frame.pixels.len()
        || rgba
            .as_chunks::<4>()
            .0
            .iter()
            .zip(frame.pixels.as_chunks::<4>().0.iter())
            .any(|(actual, bgra)| *actual != [bgra[2], bgra[1], bgra[0], bgra[3]])
    {
        return Err("exact full CPU BGRA to GPU RGBA comparison failed".into());
    }
    Ok(())
}

fn observe(
    session: &mut CefInstance,
    gpu: &Gpu,
    renderer: &mut FrameRenderer,
    hardware: bool,
) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut logged = false;
    let mut first = None;
    while Instant::now() < deadline {
        match session
            .view_mut(wlr_web::CefViewId::FIRST)
            .unwrap()
            .poll_frame()
            .map_err(|error| format!("CEF poll: {error}; {}", session.diagnostics()))?
        {
            CefPoll::Pending => std::thread::sleep(Duration::from_millis(1)),
            CefPoll::Stopped => return Err(format!("CEF stopped: {}", session.diagnostics())),
            CefPoll::Frame(frame) => {
                let result: Result<bool, String> = (|| {
                    if (frame.width, frame.height, frame.stride, frame.generation)
                        != (
                            WIDTH as u32,
                            HEIGHT as u32,
                            WIDTH * 4,
                            session
                                .view(wlr_web::CefViewId::FIRST)
                                .unwrap()
                                .generation(),
                        )
                    {
                        return Err("wrong native physical geometry/stride/generation".into());
                    }
                    let Some(report) = decode_report(&frame.pixels).map_err(str::to_owned)? else {
                        return Ok(false);
                    };
                    if !logged {
                        println!("WEBGL_CURRENT_PROFILE report={report}");
                        logged = true;
                    }
                    validate_capability(&report).map_err(str::to_owned)?;
                    if hardware {
                        validate_hardware_renderer(&report).map_err(str::to_owned)?;
                    }
                    if !literal_output(&frame.pixels) {
                        return Ok(false);
                    }
                    verify_gpu(gpu, renderer, &frame)?;
                    if Instant::now() > deadline {
                        return Err("GPU verification exceeded the10s observation deadline".into());
                    }
                    println!(
                        "WEBGL_CURRENT_PROFILE exact_pixels sequence={} generation={} t={:?} context={}",
                        frame.sequence, frame.generation, frame.timestamp, report["context"]
                    );
                    if let Some(previous) = first {
                        if frame.sequence <= previous {
                            return Err("nonincreasing observed frame sequence".into());
                        }
                        Ok(true)
                    } else {
                        first = Some(frame.sequence);
                        Ok(false)
                    }
                })();
                let recycled = session
                    .view_mut(wlr_web::CefViewId::FIRST)
                    .unwrap()
                    .recycle_paint(frame)
                    .map_err(|error| format!("return immutable lease: {error}"));
                recycled?;
                if result? {
                    return Ok(());
                }
            }
        }
    }
    Err(format!(
        "no two exact half-float output frames within10s; first={first:?}; {}",
        session.diagnostics()
    ))
}

#[test]
#[ignore = "requires explicitly reserved CEF/GPU slot; current flags only"]
fn current_profile_webgl_half_float_fbo_shader_pixels_roundtrip() {
    let runtime =
        PathBuf::from(std::env::var_os("WLR_CEF_RUNTIME").expect("explicit accepted runtime"));
    let config = CefConfig::new(Path::new(env!("CARGO_BIN_EXE_wlr-cef-helper")), &runtime)
        .expect("exact trusted helper/runtime")
        .with_lifetime(CefLifetime::Bounded(Duration::from_secs(25)))
        .expect("bounded capability observation");
    run_native_profile(&config, false);
}

#[test]
#[ignore = "explicit one-render-node/system-ICD hardware qualification; reserved CEF/GPU slot"]
fn hardware_profile_webgl_half_float_fbo_shader_pixels_roundtrip() {
    let runtime =
        PathBuf::from(std::env::var_os("WLR_CEF_RUNTIME").expect("explicit pinned runtime"));
    let config = CefConfig::new(Path::new(env!("CARGO_BIN_EXE_wlr-cef-helper")), &runtime)
        .expect("trusted exact helper/runtime")
        .with_lifetime(CefLifetime::Bounded(Duration::from_secs(25)))
        .unwrap()
        .with_system_hardware_webgl(&wlr_web::GpuSelection::default())
        .expect("automatic discovered system hardware authority");
    run_native_profile(&config, true);
}

// Test output is independently bounded below the test runner's 64 KiB per-stream cap.
// The production diagnostics getter/retention is unchanged.
fn diagnostic_excerpt(text: &str) -> String {
    const LIMIT: usize = 8 * 1024;
    if text.len() <= LIMIT {
        return text.to_owned();
    }
    let end = text.floor_char_boundary(LIMIT);
    format!(
        "{} [diagnostic_omitted_bytes={}]",
        &text[..end],
        text.len() - end
    )
}

fn run_native_profile(config: &CefConfig, hardware: bool) {
    let gpu = Gpu::new(Gpu::instance(), None).expect("explicit native GPU slot");
    let mut renderer =
        FrameRenderer::new(&gpu, wgpu::TextureFormat::Rgba8Unorm).expect("shared uploader");
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/web/webgl-capability");
    let mut session = CefInstance::launch_project_scaled(
        config,
        WebAssets::open(&root, "index.html").expect("bounded first-party fixture"),
        CefViewport::new([WIDTH as u32, HEIGHT as u32], 120).expect("DPR1 exact telemetry pixels"),
    )
    .expect("isolated project using the explicit validated CEF profile");
    let result = observe(&mut session, &gpu, &mut renderer, hardware);
    let cleanup = session.stop();
    let diagnostics = diagnostic_excerpt(&session.diagnostics());
    cleanup.unwrap_or_else(|error| {
        panic!(
            "bounded clean capability retirement: {}; {diagnostics}",
            diagnostic_excerpt(&error.to_string())
        )
    });
    for line in diagnostics
        .lines()
        .filter(|line| line.starts_with("CEF hardware policy verified "))
        .take(4)
    {
        println!(
            "WEBGL_HARDWARE_POLICY {}",
            line.chars().take(320).collect::<String>()
        );
    }
    result.unwrap_or_else(|error| {
        panic!(
            "current profile capability; unavailable is not support: {}; {diagnostics}",
            diagnostic_excerpt(&error)
        )
    });
}

#[cfg(test)]
fn encoded_frame(payload: &[u8]) -> Vec<u8> {
    assert!(payload.len() <= MAX_JSON, "bounded synthetic report");
    let mut bytes = [0_u8; REPORT_BYTES];
    bytes[..4].copy_from_slice(b"WGL1");
    bytes[4..6].copy_from_slice(&(payload.len() as u16).to_be_bytes());
    bytes[6..6 + payload.len()].copy_from_slice(payload);
    bytes[6 + payload.len()..10 + payload.len()].copy_from_slice(&checksum(payload).to_be_bytes());
    let mut pixels = vec![0; WIDTH * HEIGHT * 4];
    for (index, pixel) in pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        *pixel = if index < WIDTH * REPORT_HEIGHT {
            let value = ((bytes[index / 8] >> (7 - index % 8)) & 1) * 255;
            [value, value, value, 255]
        } else if index % WIDTH < WIDTH / 2 {
            [0, 0, 255, 255]
        } else {
            [0, 255, 0, 255]
        };
    }
    pixels
}

#[test]
fn bounded_pixel_report_distinguishes_absence_unsupported_and_corruption() {
    let payload = br#"{"schema":1,"context":"none","outcome":"no-context"}"#;
    let frame = encoded_frame(payload);
    let report = decode_report(&frame).unwrap().unwrap();
    assert_eq!(report["outcome"], "no-context");
    assert!(
        validate_capability(&report).is_err(),
        "no-context must not count as support"
    );
    assert!(decode_report(&frame[..frame.len() - 1]).is_err());
    let mut absent = vec![0; WIDTH * HEIGHT * 4];
    for pixel in absent.as_chunks_mut::<4>().0 {
        pixel[3] = 255;
    }
    assert!(decode_report(&absent).unwrap().is_none());
    let mut corrupt = frame.clone();
    corrupt[6 * 8 * 4] ^= 255;
    assert!(decode_report(&corrupt).is_err());
    let mut checksum_corrupt = frame.clone();
    for channel in &mut checksum_corrupt[6 * 8 * 4..6 * 8 * 4 + 3] {
        *channel ^= 255;
    }
    assert_eq!(
        decode_report(&checksum_corrupt),
        Err("diagnostic checksum mismatch")
    );
    let mut oversized = frame;
    // Set all16 length bits, while retaining otherwise valid binary telemetry.
    oversized[4 * 8 * 4..6 * 8 * 4].fill(255);
    assert!(decode_report(&oversized).is_err());
    assert!(decode_report(&encoded_frame(b"not JSON")).is_err());
}

#[test]
fn literal_oracle_checks_every_output_pixel_and_both_color_channels() {
    let mut frame = encoded_frame(b"{}");
    assert!(literal_output(&frame));
    frame[(WIDTH * REPORT_HEIGHT + 5) * 4] = 255;
    assert!(
        !literal_output(&frame),
        "single wrong red/blue channel must fail"
    );
    let mut frame = encoded_frame(b"{}");
    frame[(WIDTH * HEIGHT - 1) * 4 + 3] = 0;
    assert!(
        !literal_output(&frame),
        "last output pixel opacity must be checked"
    );
    assert!(
        !literal_output(&[]),
        "empty image cannot vacuously satisfy oracle"
    );
}

#[test]
fn missing_linear_filtering_is_a_downgrade_not_missing_half_float_renderability() {
    let mut report = serde_json::json!({
        "schema":1, "context":"webgl", "outcome":"rendered",
        "attempts":[{"name":"webgl2","available":false},{"name":"webgl","available":true}],
        "extensions":{"OES_texture_half_float":true,"OES_texture_half_float_linear":false},
        "linearFiltering":false,"authoredShadingBloomDowngrade":true,"error":0,
        "formats":[{"name":"RGBA","internal":6408,"format":6408,"type":36193,"status":36053,"error":0}],
        "selected":{"rgba":"RGBA","rg":"RGBA","r":"RGBA"},
        "shader":[{"ok":true},{"ok":true},{"ok":true},{"ok":true},{"ok":true},{"ok":true}],
        "samples":[[255,0,0,255],[0,255,0,255]]
    });
    assert!(validate_capability(&report).is_ok());
    report["formats"][0]["status"] = Value::from(0x8cd6);
    assert!(
        validate_capability(&report).is_err(),
        "incomplete FBO cannot be hidden by filtering downgrade"
    );
    report["formats"][0]["status"] = Value::from(0x8cd5);
    report["attempts"][0]["available"] = Value::Bool(true);
    assert!(
        validate_capability(&report).is_err(),
        "WebGL1 fallback must follow a failed WebGL2 request"
    );
    report["attempts"][0]["available"] = Value::Bool(false);
    report["formats"][0]["type"] = Value::from(0x1401);
    assert!(
        validate_capability(&report).is_err(),
        "RGBA8/UNSIGNED_BYTE cannot impersonate half-float by name/status"
    );
    report["context"] = Value::from("webgl2");
    report["attempts"] = serde_json::json!([{"name":"webgl2","available":true}]);
    report["extensions"] =
        serde_json::json!({"EXT_color_buffer_float":true,"OES_texture_float_linear":false});
    report["formats"] = serde_json::json!([
        {"name":"RGBA16F","internal":34842,"format":6408,"type":5131,"status":36053,"error":0},
        {"name":"RG16F","internal":33327,"format":33319,"type":5131,"status":36053,"error":0},
        {"name":"R16F","internal":33325,"format":6403,"type":5131,"status":36053,"error":0}
    ]);
    report["selected"] = serde_json::json!({"rgba":"RGBA16F","rg":"RG16F","r":"R16F"});
    assert!(validate_capability(&report).is_ok());
    report["formats"][2]["format"] = Value::from(0x1908);
    assert!(
        validate_capability(&report).is_err(),
        "R16F must report RED, not RGBA layout"
    );
}

#[test]
fn hardware_renderer_report_rejects_software_absence_and_oversize() {
    let valid = serde_json::json!({"gpu":{"vendor":"WebKit","renderer":"WebKit WebGL","debug":true,"unmaskedVendor":"Google Inc. (Intel)","unmaskedRenderer":"ANGLE (Intel, Intel Graphics, Vulkan 1.3.280)"}});
    assert!(validate_hardware_renderer(&valid).is_ok());
    for marker in [
        "SwiftShader",
        "llvmpipe",
        "lavapipe",
        "softpipe",
        "software",
    ] {
        let mut report = valid.clone();
        report["gpu"]["unmaskedRenderer"] = format!("ANGLE (Intel, {marker}, Vulkan)").into();
        assert_eq!(
            validate_hardware_renderer(&report),
            Err("software renderer is not hardware qualification"),
            "{marker}"
        );
    }
    let mut report = valid.clone();
    report["gpu"]["unmaskedRenderer"] = "ANGLE (Intel, OpenGL)".into();
    assert_eq!(
        validate_hardware_renderer(&report),
        Err("actual renderer does not identify requested ANGLE/Vulkan path")
    );
    let mut report = valid.clone();
    report["gpu"]["unmaskedVendor"] = "Google Inc. (NVIDIA)".into();
    assert_eq!(
        validate_hardware_renderer(&report),
        Err("actual renderer/vendor differs from automatic Intel hardware policy")
    );
    let mut report = valid.clone();
    report["gpu"]["debug"] = false.into();
    assert_eq!(
        validate_hardware_renderer(&report),
        Err("actual unmasked GPU renderer unavailable")
    );
    let mut report = valid.clone();
    report["gpu"]["unmaskedRenderer"] = format!(
        "ANGLE (Intel, Vulkan){}",
        "x".repeat(161 - "ANGLE (Intel, Vulkan)".len())
    )
    .into();
    assert_eq!(
        report["gpu"]["unmaskedRenderer"].as_str().unwrap().len(),
        161
    );
    assert_eq!(
        validate_hardware_renderer(&report),
        Err("missing or oversized actual GPU renderer diagnostic")
    );
    let mut report = valid;
    report["gpu"]
        .as_object_mut()
        .unwrap()
        .remove("unmaskedRenderer");
    assert_eq!(
        validate_hardware_renderer(&report),
        Err("missing or oversized actual GPU renderer diagnostic")
    );
}

#[test]
fn printed_diagnostic_excerpt_is_utf8_bounded_and_explicit_about_loss() {
    let raw = "ё".repeat(40_000);
    let excerpt = diagnostic_excerpt(&raw);
    assert!(excerpt.len() < 8 * 1024 + 80);
    assert!(excerpt.starts_with("ёё"));
    assert!(excerpt.ends_with("diagnostic_omitted_bytes=71808]"));
    assert_eq!(diagnostic_excerpt("original reason"), "original reason");
}
