use std::{
    io::Write,
    path::PathBuf,
    process::{Command, Stdio},
};

struct Fixture(PathBuf);
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
#[ignore = "requires installed FFmpeg and Vulkan; production CLI VFR pixel oracle"]
fn production_capture_selects_exact_vfr_boundaries_and_preserves_pixels() {
    let fixture =
        Fixture(std::env::temp_dir().join(format!("wlr-video-gpu-{}", std::process::id())));
    std::fs::create_dir(&fixture.0).unwrap();
    let palette = [
        [255, 0, 0, 255],
        [0, 255, 0, 255],
        [0, 0, 255, 255],
        [255, 255, 255, 255],
    ];
    let mut raw = Vec::new();
    for color in palette {
        // Original 4x2 frames: asymmetric fixed top row, solid changing bottom row.
        raw.extend_from_slice(&[
            255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 17, 31, 57, 255,
        ]);
        raw.extend_from_slice(&color.repeat(4));
    }
    let mut child = Command::new("/usr/bin/ffmpeg")
        .args([
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "rawvideo",
            "-pixel_format",
            "rgba",
            "-video_size",
            "4x2",
            "-framerate",
            "10",
            "-i",
            "pipe:0",
            "-vf",
            "setpts=N*N/(10*TB)",
            "-fps_mode",
            "passthrough",
            "-c:v",
            "ffv1",
            "-pix_fmt",
            "bgr0",
            "-threads",
            "1",
            "-y",
        ])
        .arg(fixture.0.join("clip with spaces;.mkv"))
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(&raw).unwrap();
    assert!(
        child.wait().unwrap().success(),
        "original lossless clip generation"
    );
    std::fs::write(
        fixture.0.join("project.json"),
        r#"{"type":"Video","file":"clip with spaces;.mkv"}"#,
    )
    .unwrap();
    for (time, index) in [
        ("0", 0),
        ("0.099", 0),
        ("0.1", 1),
        ("0.399", 1),
        ("0.4", 2),
        ("0.899", 2),
        ("0.9", 3),
        ("1.5", 3),
    ] {
        let path = fixture.0.join(format!("frame-{time}.png"));
        let result = Command::new(env!("CARGO_BIN_EXE_wallarium"))
            .arg("capture")
            .arg(&fixture.0)
            .args(["--time", time])
            .arg("--output")
            .arg(&path)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "time {time}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        let pixels = image::open(path).unwrap().into_rgba8();
        assert_eq!(pixels.dimensions(), (4, 2));
        assert_eq!(
            pixels.as_raw(),
            &raw[index * 32..(index + 1) * 32],
            "exact source pixels at t={time}"
        );
    }
}

#[test]
#[ignore = "ENV-only bounded FFmpeg + Vulkan appointment; production CLI straight-alpha pixel oracle"]
fn production_capture_preserves_straight_video_alpha_and_filters_transparent_neighbors_once() {
    // The test runner sets a deadline for the process tree and pins the FFmpeg,
    // test, and engine ELFs.
    // These are literal first-party pixels, not decoded output used as its oracle.
    let fixture =
        Fixture(std::env::temp_dir().join(format!("wlr-video-alpha-gpu-{}", std::process::id())));
    std::fs::create_dir(&fixture.0).unwrap();
    let a: [u8; 32] = [
        255, 0, 0, 0, 255, 0, 0, 64, 0, 255, 0, 128, 0, 0, 255, 255, 255, 255, 255, 128, 0, 255,
        255, 64, 255, 0, 255, 0, 255, 255, 0, 255,
    ];
    let b: [u8; 32] = [
        0, 255, 0, 0, 0, 255, 255, 64, 255, 0, 255, 128, 255, 255, 0, 255, 255, 0, 0, 128, 255,
        255, 255, 64, 0, 0, 255, 0, 0, 255, 255, 255,
    ];
    let matte_a: [u8; 32] = [
        0, 0, 0, 255, 64, 0, 0, 255, 0, 128, 0, 255, 0, 0, 255, 255, 128, 128, 128, 255, 0, 64, 64,
        255, 0, 0, 0, 255, 255, 255, 0, 255,
    ];
    let matte_b: [u8; 32] = [
        0, 0, 0, 255, 0, 64, 64, 255, 128, 0, 128, 255, 255, 255, 0, 255, 128, 0, 0, 255, 64, 64,
        64, 255, 0, 0, 0, 255, 0, 255, 255, 255,
    ];
    // Centered cover from aspect2 to aspect4 keeps full horizontal extent and
    // samples source y=.25/.75: top/bottom row weights3:1 and1:3. Horizontal
    // texel-center weights are clamp,3:1,1:3,...,clamp. These literal results
    // include both interpolation axes and rounding, independent of the renderer.
    let scaled_a: [u8; 64] = [
        32, 32, 32, 255, 36, 28, 28, 255, 44, 20, 20, 255, 36, 36, 12, 255, 12, 76, 4, 255, 16, 88,
        48, 255, 48, 72, 143, 255, 64, 64, 191, 255, 96, 96, 96, 255, 76, 84, 84, 255, 36, 60, 60,
        255, 12, 44, 36, 255, 4, 36, 12, 255, 48, 72, 16, 255, 143, 151, 48, 255, 191, 191, 64,
        255,
    ];
    let mut child = Command::new("/usr/bin/ffmpeg")
        .args([
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "rawvideo",
            "-pixel_format",
            "rgba",
            "-video_size",
            "4x2",
            "-framerate",
            "2",
            "-i",
            "pipe:0",
            "-frames:v",
            "2",
            "-c:v",
            "qtrle",
            "-pix_fmt",
            "argb",
            "-threads",
            "1",
            "-y",
        ])
        .arg(fixture.0.join("alpha.mov"))
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    input.write_all(&a).unwrap();
    input.write_all(&b).unwrap();
    drop(input);
    assert!(
        child.wait().unwrap().success(),
        "literal two-frame lossless alpha clip"
    );
    std::fs::write(
        fixture.0.join("project.json"),
        r#"{"type":"Video","file":"alpha.mov"}"#,
    )
    .unwrap();
    for (label, time, size, expected) in [
        ("A", "0", "4x2", matte_a.as_slice()),
        ("B", "0.5", "4x2", matte_b.as_slice()),
        ("scaled-A", "0", "8x2", scaled_a.as_slice()),
    ] {
        let path = fixture.0.join(format!("{label}.png"));
        let output = Command::new(env!("CARGO_BIN_EXE_wallarium"))
            .arg("capture")
            .arg(&fixture.0)
            .args(["--time", time, "--size", size, "--output"])
            .arg(&path)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{label}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let image = image::open(path).unwrap().into_rgba8();
        assert_eq!(
            image.dimensions(),
            if label == "scaled-A" { (8, 2) } else { (4, 2) }
        );
        assert_eq!(image.as_raw().len(), expected.len());
        for (index, (actual, expected)) in image.as_raw().iter().zip(expected).enumerate() {
            assert!(
                actual.abs_diff(*expected) <= 1,
                "{label} byte{index}: {actual} vs {expected}"
            );
        }
    }
    // Exercise the same real renderer with deliberately wrong admitted modes.
    // Both controls must fail the literal positive oracle, proving that opaque
    // flattening or a second premultiply cannot accidentally pass this witness.
    let gpu = wlr_render::Gpu::new(wlr_render::Gpu::instance(), None).unwrap();
    let mut twice = Vec::new();
    for (matte, source) in matte_a.as_chunks::<4>().0.iter().zip(a.as_chunks::<4>().0) {
        twice.extend_from_slice(&[matte[0], matte[1], matte[2], source[3]]);
    }
    for (label, pixels, alpha) in [
        (
            "forced-opaque",
            a.as_slice(),
            wlr_content::AlphaMode::Opaque,
        ),
        (
            "double-premultiply",
            twice.as_slice(),
            wlr_content::AlphaMode::Straight,
        ),
    ] {
        let mut renderer =
            wlr_render::FrameRenderer::new(&gpu, wgpu::TextureFormat::Rgba8Unorm).unwrap();
        renderer
            .upload(
                &gpu,
                wlr_content::CpuFrameView {
                    pixels,
                    width: 4,
                    height: 2,
                    stride: 16,
                    timestamp: std::time::Duration::ZERO,
                    format: wlr_content::PixelFormat::Rgba8,
                    alpha,
                    color: wlr_content::ColorSpace::Srgb,
                },
            )
            .unwrap();
        let actual = renderer.capture(&gpu, [4, 2]).unwrap();
        assert!(
            actual
                .iter()
                .zip(matte_a)
                .any(|(actual, expected)| actual.abs_diff(expected) > 16),
            "{label} must fail positive matte oracle"
        );
        let (index, expected) = if label == "forced-opaque" {
            (0, 255)
        } else {
            (4, 16)
        };
        assert!(
            actual[index].abs_diff(expected) <= 1,
            "actual {label} control was not exercised"
        );
    }
}
