//! Bounded capped project diagnostic through actual CEF OnPaint and shared wgpu.
use std::path::Path;
use std::time::{Duration, Instant};

use wlr_content::{AlphaMode, ColorSpace, CpuFrameView, PixelFormat};
use wlr_render::{FrameRenderer, Gpu};
use wlr_web::{
    CefConfig, CefInstance, CefPoll, CefViewId, OwnedPaint, Viewport, WebAssets, WebError,
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let arguments: Vec<_> = std::env::args_os().skip(1).collect();
    if arguments.len() != 6 {
        return Err("usage: cef_project_probe HELPER RUNTIME PROJECT_ROOT ENTRY TIMEZONE OUTPUT_DIRECTORY (bounded capped diagnostic)".into());
    }
    let timezone = arguments[4].to_str().ok_or("timezone must be UTF-8")?;
    let config = CefConfig::new(Path::new(&arguments[0]), Path::new(&arguments[1]))?
        .with_timezone(timezone)?;
    let entry = arguments[3].to_str().ok_or("entry must be UTF-8")?;
    let assets = WebAssets::open(Path::new(&arguments[2]), entry)?;
    let mut session = CefInstance::launch_project(&config, assets, Viewport::new(1280, 720)?)?;
    let output = Path::new(&arguments[5]);
    std::fs::create_dir_all(output)?;
    let gpu = Gpu::new(Gpu::instance(), None)?;
    let mut renderer = FrameRenderer::new(&gpu, wgpu::TextureFormat::Rgba8Unorm)?;
    let until = Instant::now() + Duration::from_secs(15);
    let mut previous = Vec::new();
    let mut saved = 0;
    let mut last_time = None;
    while Instant::now() < until && saved < 3 {
        match session
            .view_mut(CefViewId::FIRST)
            .ok_or(WebError::Stopped)?
            .poll_frame()?
        {
            CefPoll::Pending => std::thread::sleep(Duration::from_millis(2)),
            CefPoll::Stopped => return Err("unexpected capped browser stop".into()),
            CefPoll::Frame(frame) => {
                if frame.timestamp < Duration::from_secs(2)
                    || last_time.is_some_and(|time| {
                        frame.timestamp.saturating_sub(time) < Duration::from_millis(1100)
                    })
                    || frame.pixels == previous
                {
                    session
                        .view_mut(CefViewId::FIRST)
                        .ok_or(WebError::Stopped)?
                        .recycle_paint(frame)?;
                    continue;
                }
                render_save(
                    &gpu,
                    &mut renderer,
                    &frame,
                    output,
                    &format!("project-{saved}"),
                )?;
                println!(
                    "project OnPaint sequence={} generation={} t={:.6}s {}x{}; full shared-wgpu pixel equality PASS; TZ={timezone}",
                    frame.sequence,
                    frame.generation,
                    frame.timestamp.as_secs_f64(),
                    frame.width,
                    frame.height
                );
                last_time = Some(frame.timestamp);
                previous = frame.pixels.to_vec();
                session
                    .view_mut(CefViewId::FIRST)
                    .ok_or(WebError::Stopped)?
                    .recycle_paint(frame)?;
                saved += 1;
            }
        }
    }
    if saved < 3 {
        session.stop()?;
        return Err(format!(
            "only {saved} distinct project paints separated by 1100ms before bounded deadline"
        )
        .into());
    }
    session
        .view_mut(CefViewId::FIRST)
        .ok_or(WebError::Stopped)?
        .resize(Viewport::new(1280, 640)?)?;
    loop {
        if Instant::now() >= until {
            return Err("new-generation resize paint deadline exceeded".into());
        }
        match session
            .view_mut(CefViewId::FIRST)
            .ok_or(WebError::Stopped)?
            .poll_frame()?
        {
            CefPoll::Pending => std::thread::sleep(Duration::from_millis(2)),
            CefPoll::Stopped => return Err("unexpected stop before resize frame".into()),
            CefPoll::Frame(frame) => {
                if frame.generation
                    != session
                        .view(CefViewId::FIRST)
                        .ok_or(WebError::Stopped)?
                        .generation()
                    || (frame.width, frame.height) != (1280, 640)
                {
                    return Err("resize delivered wrong generation or extent".into());
                }
                render_save(&gpu, &mut renderer, &frame, output, "project-resized")?;
                println!(
                    "resized OnPaint sequence={} generation={} t={:.6}s {}x{}; full shared-wgpu equality PASS",
                    frame.sequence,
                    frame.generation,
                    frame.timestamp.as_secs_f64(),
                    frame.width,
                    frame.height
                );
                session
                    .view_mut(CefViewId::FIRST)
                    .ok_or(WebError::Stopped)?
                    .recycle_paint(frame)?;
                break;
            }
        }
    }
    session.stop()?;
    println!(
        "PASS 3 distinct capped CEF OnPaint frames across >=2200ms -> shared wgpu; resize; clean browser/scope stop"
    );
    Ok(())
}

fn render_save(
    gpu: &Gpu,
    renderer: &mut FrameRenderer,
    frame: &OwnedPaint,
    output: &Path,
    label: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    renderer.upload(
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
    )?;
    let readback = renderer.capture(gpu, [frame.width, frame.height])?;
    if !readback
        .as_chunks::<4>()
        .0
        .iter()
        .zip(frame.pixels.as_chunks::<4>().0)
        .all(|(rgba, bgra)| rgba == &[bgra[2], bgra[1], bgra[0], 255])
    {
        return Err("CEF BGRA to shared wgpu pixel roundtrip differs".into());
    }
    image::save_buffer_with_format(
        output.join(format!("{label}.png")),
        &readback,
        frame.width,
        frame.height,
        image::ColorType::Rgba8,
        image::ImageFormat::Png,
    )?;
    Ok(())
}
