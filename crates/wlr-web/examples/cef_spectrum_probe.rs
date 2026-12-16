//! Explicit synthetic diagnostic or production monitor → actual CEF → shared GPU proof.
use std::path::Path;
use std::time::{Duration, Instant};
use wlr_content::{AlphaMode, ColorSpace, CpuFrameView, PixelFormat};
use wlr_render::{FrameRenderer, Gpu};
use wlr_web::{
    AudioState, CefConfig, CefInstance, CefPoll, CefViewId, Viewport, WebAssets, WebError,
};
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if args.len() >= 7 {
        return monitor_probe(&args);
    }
    if args.len() != 5 {
        return Err("usage: cef_spectrum_probe HELPER RUNTIME PROJECT_ROOT ENTRY OUTPUT_DIRECTORY (SYNTHETIC spectrum, not system audio)".into());
    }
    let config = CefConfig::new(Path::new(&args[0]), Path::new(&args[1]))?;
    let assets = WebAssets::open(Path::new(&args[2]), args[3].to_str().ok_or("UTF8 entry")?)?;
    let mut session = CefInstance::launch_project(&config, assets, Viewport::new(640, 360)?)?;
    session.set_spectrum_state(AudioState::Running, 1)?;
    let output = Path::new(&args[4]);
    std::fs::create_dir_all(output)?;
    let gpu = Gpu::new(Gpu::instance(), None)?;
    let mut renderer = FrameRenderer::new(&gpu, wgpu::TextureFormat::Rgba8Unorm)?;
    let started = Instant::now();
    let mut saved = [false; 3];
    while started.elapsed() < Duration::from_secs(13) {
        let elapsed = started.elapsed();
        let phase = if elapsed < Duration::from_secs(3) {
            0
        } else if elapsed < Duration::from_secs(7) {
            1
        } else {
            2
        };
        let levels = if phase == 1 { [1.0; 128] } else { [0.0; 128] };
        session.submit_spectrum(&levels, 1, Instant::now())?;
        match session
            .view_mut(CefViewId::FIRST)
            .ok_or(WebError::Stopped)?
            .poll_frame()?
        {
            CefPoll::Frame(frame)
                if !saved[phase] && elapsed > Duration::from_secs([2, 5, 10][phase]) =>
            {
                renderer.upload(
                    &gpu,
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
                let rgba = renderer.capture(&gpu, [frame.width, frame.height])?;
                assert_eq!(rgba.len(), frame.pixels.len(), "full shared upload size");
                for (bgra, pixel) in frame
                    .pixels
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(rgba.as_chunks::<4>().0.iter())
                {
                    assert_eq!(
                        [bgra[2], bgra[1], bgra[0], bgra[3]],
                        *pixel,
                        "full CEF→wgpu equality"
                    );
                }
                image::save_buffer(
                    output.join(format!("synthetic-{phase}.png")),
                    &rgba,
                    frame.width,
                    frame.height,
                    image::ColorType::Rgba8,
                )?;
                println!(
                    "SYNTHETIC phase={phase} flatlevel={} actual OnPaint seq={} t={:?}, full shared-wgpu equality PASS",
                    levels[0], frame.sequence, frame.timestamp
                );
                saved[phase] = true;
                session
                    .view_mut(CefViewId::FIRST)
                    .ok_or(WebError::Stopped)?
                    .recycle_paint(frame)?;
            }
            CefPoll::Frame(frame) => session
                .view_mut(CefViewId::FIRST)
                .ok_or(WebError::Stopped)?
                .recycle_paint(frame)?,
            CefPoll::Stopped => return Err("unexpected CEF stop".into()),
            _ => std::thread::sleep(Duration::from_millis(2)),
        }
        if saved.iter().all(|value| *value) {
            break;
        }
    }
    session.stop()?;
    if !saved.iter().all(|value| *value) {
        return Err("missing authored synthetic-spectrum phases".into());
    }
    println!(
        "PASS labelled synthetic spectrum→actual renderer listener→OnPaint→sharedwgpu; clean stop. System-monitor proof remains separate."
    );
    Ok(())
}

fn monitor_probe(args: &[std::ffi::OsString]) -> Result<(), Box<dyn std::error::Error>> {
    use wlr_audio::{MonitorCapture, MonitorTarget, SpectrumState};
    if !(args.len() == 7 || args.len() == 8)
        || args[5] != "--monitor-sink"
        || (args.len() == 8 && args[7] != "--hexagon-observer")
    {
        return Err("usage: cef_spectrum_probe HELPER RUNTIME PROJECT_ROOT ENTRY OUTPUT --monitor-sink SINK [--hexagon-observer]".into());
    }
    let output = Path::new(&args[4]);
    std::fs::create_dir_all(output)?;
    let original = Path::new(&args[2]);
    let derived = args.len() == 8;
    let root = if derived {
        if args[3] != "index.html" {
            return Err("observer requires the exact selected index.html/js.js project".into());
        }
        let hash = std::process::Command::new("/usr/bin/sha256sum")
            .arg(original.join("js.js"))
            .output()?;
        let digest = String::from_utf8(hash.stdout)?;
        if !hash.status.success()
            || !digest
                .starts_with("8d9f77392e70e44de48943e1ff8c7bf6deaa78caf323c03cc6f8cb0ecd0332f7 ")
        {
            return Err("observer refuses a different authored JS snapshot".into());
        }
        let scratch = output.join("derived-observer-project");
        std::fs::create_dir(&scratch)?;
        let authored = std::fs::read(original.join("js.js"))?;
        std::fs::write(scratch.join("js.js"), &authored)?;
        assert_eq!(
            std::fs::read(scratch.join("js.js"))?,
            authored,
            "authored script preserved byte-for-byte"
        );
        let mut index = std::fs::read_to_string(original.join("index.html"))?;
        index.push_str("<script src='observer.js'></script>");
        std::fs::write(scratch.join("index.html"), index)?;
        std::fs::write(
            scratch.join("observer.js"),
            include_str!("../../../fixtures/web/hexagon-observer/observer.js"),
        )?;
        std::fs::write(
            output.join("source-policy.txt"),
            "DERIVED DIAGNOSTIC: original js.js unchanged, SHA256 8d9f77392e70e44de48943e1ff8c7bf6deaa78caf323c03cc6f8cb0ecd0332f7. Only scratch index appends independent readonly-state observer. ROI0=input LF/HF; ROI1=actual normal Line.shaking that drives authored coordinates js.js631–675; ROI2=valid selected default author profile. Original Steam assets remain unchanged. This is not an untouched-project pixel oracle.\n",
        )?;
        scratch
    } else {
        std::fs::write(
            output.join("source-policy.txt"),
            "UNTOUCHED PROJECT: production monitor data is delivered to authored listener, actual OnPaint pixels uploaded/read back exactly. Random canvas images alone do not prove author response; paired derived observer supplies attributed geometry-state oracle.\n",
        )?;
        original.to_path_buf()
    };
    let sink = args[6].to_str().ok_or("UTF8 sink")?.to_owned();
    let mut monitor = MonitorCapture::new(MonitorTarget::Sink(sink))?;
    let config = CefConfig::new(Path::new(&args[0]), Path::new(&args[1]))?;
    let mut session = CefInstance::launch_project(
        &config,
        WebAssets::open(&root, args[3].to_str().ok_or("UTF8 entry")?)?,
        Viewport::new(640, 360)?,
    )?;
    let gpu = Gpu::new(Gpu::instance(), None)?;
    let mut renderer = FrameRenderer::new(&gpu, wgpu::TextureFormat::Rgba8Unorm)?;
    let mut started = None;
    let deadline = Instant::now() + Duration::from_secs(19);
    let mut state = None;
    let mut saved = [false; 3];
    let mut metrics = String::from(
        "phase,elapsed_ms,generation,sequence,age_ms,left_rms,right_rms,left_peak,right_peak,bands_sum,paint_sequence\n",
    );
    while Instant::now() < deadline {
        let now = Instant::now();
        let snapshot = monitor.snapshot(now);
        let next = (snapshot.generation, snapshot.state == SpectrumState::Fresh);
        if state != Some(next) {
            session.set_spectrum_state(
                if next.1 {
                    AudioState::Running
                } else {
                    AudioState::Paused
                },
                next.0,
            )?;
            state = Some(next);
        }
        let bands = snapshot.stereo_bands();
        if snapshot.state == SpectrumState::Fresh
            && let Some(captured) = snapshot.captured_at
        {
            session.submit_spectrum(&bands, snapshot.generation, captured)?;
        }
        match session
            .view_mut(CefViewId::FIRST)
            .ok_or(WebError::Stopped)?
            .poll_frame()?
        {
            CefPoll::Frame(frame) => {
                let start = *started.get_or_insert_with(|| {println!("MONITOR_READY:15s trial; baseline0..3s; moderate tone3..9s; silence9..15s; derived={derived}");Instant::now()});
                let elapsed = start.elapsed();
                let phase = if elapsed < Duration::from_secs(3) {
                    0
                } else if elapsed < Duration::from_secs(9) {
                    1
                } else {
                    2
                };
                let rms = snapshot.rms[0].max(snapshot.rms[1]);
                let valid = snapshot.state == SpectrumState::Fresh
                    && snapshot.captured_at.is_some_and(|at| {
                        now.saturating_duration_since(at) <= wlr_web::SPECTRUM_MAX_AGE
                    })
                    && if phase == 1 {
                        rms > 0.01 && rms < 0.3
                    } else {
                        rms < 0.001
                    };
                let pixel = |x: usize| &frame.pixels[x * 4..x * 4 + 4];
                let authored_effect = !derived
                    || (pixel(34) == [0, 255, 0, 255]
                        && if phase == 1 {
                            pixel(2) == [0, 0, 255, 255] && pixel(18) == [0, 0, 255, 255]
                        } else {
                            pixel(2) == [0, 0, 0, 255] && pixel(18) == [0, 0, 0, 255]
                        });
                if !saved[phase]
                    && elapsed > Duration::from_secs([2, 6, 13][phase])
                    && valid
                    && authored_effect
                {
                    renderer.upload(
                        &gpu,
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
                    let rgba = renderer.capture(&gpu, [frame.width, frame.height])?;
                    for (bgra, rgba) in frame
                        .pixels
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .zip(rgba.as_chunks::<4>().0)
                    {
                        assert_eq!(
                            [bgra[2], bgra[1], bgra[0], bgra[3]],
                            *rgba,
                            "full shared GPU equality"
                        );
                    }
                    image::save_buffer(
                        output.join(format!("monitor-{phase}.png")),
                        &rgba,
                        frame.width,
                        frame.height,
                        image::ColorType::Rgba8,
                    )?;
                    let age = now
                        .saturating_duration_since(snapshot.captured_at.ok_or("fresh timestamp")?)
                        .as_millis();
                    let sum = bands.iter().sum::<f32>();
                    use std::fmt::Write;
                    writeln!(
                        metrics,
                        "{phase},{},{},{},{age},{},{},{},{},{sum},{}",
                        elapsed.as_millis(),
                        snapshot.generation,
                        snapshot.sequence,
                        snapshot.rms[0],
                        snapshot.rms[1],
                        snapshot.peak[0],
                        snapshot.peak[1],
                        frame.sequence
                    )?;
                    println!(
                        "PRODUCTION_MONITOR phase={phase} RMS={:?} peaks={:?} sum={sum} age_ms={age} authored_geometry_oracle={} actualpaint={} sharedGPU=PASS",
                        snapshot.rms,
                        snapshot.peak,
                        if derived {
                            "PASS"
                        } else {
                            "separate derived trial"
                        },
                        frame.sequence
                    );
                    saved[phase] = true;
                }
                session
                    .view_mut(CefViewId::FIRST)
                    .ok_or(WebError::Stopped)?
                    .recycle_paint(frame)?;
                if elapsed > Duration::from_secs(15) {
                    break;
                }
            }
            CefPoll::Stopped => return Err("unexpected helper stop".into()),
            _ => std::thread::sleep(Duration::from_millis(2)),
        }
    }
    session.stop()?;
    monitor.stop()?;
    std::fs::write(output.join("monitor-metrics.csv"), metrics)?;
    if !saved.iter().all(|v| *v) {
        return Err(format!(
            "missing production-monitor phases/oracle {saved:?}; no acceptance claim"
        )
        .into());
    }
    println!(
        "PASS actual production MonitorCapture→CEF listener→OnPaint→sharedGPU three moderate/silence phases; derived={derived}; clean stop"
    );
    Ok(())
}
