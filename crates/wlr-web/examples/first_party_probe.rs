//! Captures the built-in trusted fixture through Chromium and the shared wgpu uploader.
use std::path::Path;
use std::time::Duration;

use wlr_content::{AlphaMode, ColorSpace, CpuFrameView, PixelFormat};
use wlr_render::{FrameRenderer, Gpu};
use wlr_web::{BrowserConfig, ProbeFrame, Viewport, WebAssets, WebProbe};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if args.len() != 2 {
        return Err("usage: first_party_probe EXPLICIT_CHROMIUM OUTPUT_DIRECTORY (built-in trusted fixture only)".into());
    }
    let output = Path::new(&args[1]);
    std::fs::create_dir_all(output)?;
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/web/timed");
    let config = BrowserConfig::new(Path::new(&args[0]))?;
    let mut probe = WebProbe::launch(
        &config,
        WebAssets::open(&fixture, "index.html")?,
        Viewport::new(128, 96)?,
    )?;
    let gpu = Gpu::new(Gpu::instance(), None)?;
    let mut renderer = FrameRenderer::new(&gpu, wgpu::TextureFormat::Rgba8Unorm)?;
    let initial = probe.capture_after(Duration::ZERO)?;
    render_verify_save(
        &gpu,
        &mut renderer,
        &initial,
        output,
        "initial",
        [220, 30, 40, 255],
        (64, 48),
    )?;
    let changed = probe.capture_after(Duration::from_millis(1250))?;
    render_verify_save(
        &gpu,
        &mut renderer,
        &changed,
        output,
        "changed",
        [20, 210, 60, 255],
        (8, 48),
    )?;
    probe.resize(Viewport::new(160, 90)?)?;
    let resized = probe.capture_after(Duration::ZERO)?;
    render_verify_save(
        &gpu,
        &mut renderer,
        &resized,
        output,
        "resized",
        [20, 210, 60, 255],
        (8, 45),
    )?;
    probe.stop()?;
    println!(
        "PASS first-party offscreen probe -> shared wgpu: initial 128x96; changed after 1250 ms 128x96; resized 160x90; CPU/GPU pixels equal; stop/reap complete"
    );
    Ok(())
}

fn render_verify_save(
    gpu: &Gpu,
    renderer: &mut FrameRenderer,
    frame: &ProbeFrame,
    output: &Path,
    label: &str,
    background: [u8; 4],
    marker: (usize, usize),
) -> Result<(), Box<dyn std::error::Error>> {
    renderer.upload(
        gpu,
        CpuFrameView {
            pixels: &frame.pixels,
            width: frame.width,
            height: frame.height,
            stride: frame.width as usize * 4,
            timestamp: frame.timestamp,
            format: PixelFormat::Rgba8,
            alpha: AlphaMode::Straight,
            color: ColorSpace::Srgb,
        },
    )?;
    let pixels = renderer.capture(gpu, [frame.width, frame.height])?;
    if pixels != frame.pixels {
        return Err(format!("{label}: shared wgpu roundtrip differs from browser RGBA").into());
    }
    let sample = |x: usize, y: usize| {
        let offset = (y * frame.width as usize + x) * 4;
        &pixels[offset..offset + 4]
    };
    if sample(1, 1) != background || sample(marker.0, marker.1) != [10, 60, 230, 255] {
        return Err(format!("{label}: pixels differ from independent fixture colors").into());
    }
    println!(
        "{label}: capture_wall_time={:.6}s {}x{}",
        frame.timestamp.as_secs_f64(),
        frame.width,
        frame.height
    );
    image::save_buffer_with_format(
        output.join(format!("{label}.png")),
        &pixels,
        frame.width,
        frame.height,
        image::ColorType::Rgba8,
        image::ImageFormat::Png,
    )?;
    Ok(())
}
