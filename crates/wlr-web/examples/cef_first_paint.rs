//! First-party CEF OnPaint stream diagnostic; uses no screenshots or user projects.
use std::path::Path;
use std::time::{Duration, Instant};

use wlr_web::{CefConfig, CefInstance, CefPoll, CefViewId, Viewport, WebAssets, WebError};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if args.len() != 3 {
        return Err("usage: cef_first_paint HELPER MATCHING_CEF_RUNTIME OUTPUT_DIRECTORY (first-party fixtures/web/timed only)".into());
    }
    let config = CefConfig::new(Path::new(&args[0]), Path::new(&args[1]))?;
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/web/timed");
    let assets = WebAssets::open(&root, "index.html")?;
    let mut session = CefInstance::launch_project(&config, assets, Viewport::new(128, 96)?)?;
    let output = Path::new(&args[2]);
    std::fs::create_dir_all(output)?;
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut red = false;
    let mut green = false;
    let mut count = 0;
    while Instant::now() < deadline {
        match session
            .view_mut(CefViewId::FIRST)
            .ok_or(WebError::Stopped)?
            .poll_frame()?
        {
            CefPoll::Pending => std::thread::sleep(Duration::from_millis(2)),
            CefPoll::Stopped => return Err("unexpected stop before real paints".into()),
            CefPoll::Frame(frame) => {
                count += 1;
                let pixel = &frame.pixels
                    [(frame.width as usize + 1) * 4..(frame.width as usize + 1) * 4 + 4];
                println!(
                    "paint sequence={} generation={} {:.6}s {}x{} bgra={pixel:?}",
                    frame.sequence,
                    frame.generation,
                    frame.timestamp.as_secs_f64(),
                    frame.width,
                    frame.height
                );
                let label = if pixel == [40, 30, 220, 255] && !red {
                    red = true;
                    Some("initial")
                } else if pixel == [60, 210, 20, 255] && red && !green {
                    green = true;
                    Some("changed")
                } else {
                    None
                };
                if let Some(label) = label {
                    let mut rgba = frame.pixels.to_vec();
                    for pixel in rgba.as_chunks_mut::<4>().0 {
                        pixel.swap(0, 2);
                    }
                    image::save_buffer_with_format(
                        output.join(format!("cef-{label}.png")),
                        &rgba,
                        frame.width,
                        frame.height,
                        image::ColorType::Rgba8,
                        image::ImageFormat::Png,
                    )?;
                }
                session
                    .view_mut(CefViewId::FIRST)
                    .ok_or(WebError::Stopped)?
                    .recycle_paint(frame)?;
                if red && green {
                    break;
                }
            }
        }
    }
    eprintln!("{}", session.diagnostics());
    session.stop()?;
    if !red || !green {
        return Err(format!("expected authored CEF OnPaint red/green transition missing: red={red} green={green} paints={count}").into());
    }
    println!(
        "PASS real CEF158 OnPaint BGRA stream, authored temporal colors, clean stop; paints={count}"
    );
    Ok(())
}
