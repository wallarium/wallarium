//! Diagnostic unchanged-script→text→GPU fixture; never activates a wallpaper.
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};
use wlr_content::{BlendMode, ImageSource, Scene, SceneImage, TextLayout, rasterize_text_layout};
use wlr_render::{Gpu, SceneRenderer};
use wlr_script::{
    ClockSnapshot, Retirement, TextBatch, TextProgram, TextTransaction, TextWorker, TextWorkerEvent,
};

const FONT: &[u8] = include_bytes!("../../../fixtures/fonts/dejavu-sans/DejaVuSans.ttf");
const EPOCH: u64 = 1_798_156_680_000; // 2026-12-24T23:58:00Z, checked by fixture recipe.

fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let worker = PathBuf::from(
        args.next()
            .context("absolute script worker path required")?,
    );
    let programs = PathBuf::from(args.next().context("private programs.json required")?);
    let evidence = PathBuf::from(args.next().context("new evidence directory required")?);
    ensure!(args.next().is_none(), "unexpected arguments");
    fs::create_dir(&evidence)?;
    let mut bytes = Vec::new();
    fs::File::open(programs)?
        .take(256 * 1024 + 1)
        .read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= 256 * 1024, "program metadata exceeds256KiB");
    let programs: Value = serde_json::from_slice(&bytes)?;
    ensure!(
        programs["scope"] == "minimal-unchanged-programs-supported-text-fixture",
        "wrong fixture scope"
    );
    let entries = programs["programs"]
        .as_array()
        .context("programs array required")?;
    ensure!(entries.len() == 2, "exactly two original programs required");
    let mut sources = Vec::new();
    for (entry, (expected, hash)) in entries.iter().zip([
        (
            "$.objects[1].text.script",
            "6e584ad2780fe738072c3b84c2e8d03e9ca42cafdfdb0d47cec00d94edcdad6c",
        ),
        (
            "$.objects[2].text.script",
            "ac0463075411dc05476889c2aa2ec8f3d657f7f6dfd839ca4e4041e5f149dfb7",
        ),
    ]) {
        ensure!(entry["selector"] == expected, "wrong original selector");
        let source = entry["source"].as_str().context("source required")?;
        ensure!(
            format!("{:x}", Sha256::digest(source.as_bytes())) == hash,
            "original source hash mismatch"
        );
        sources.push(TextProgram {
            properties: Vec::new(),
            source: source.to_owned(),
            initial: entry["initial"]
                .as_str()
                .context("initial required")?
                .to_owned(),
        });
    }
    ensure!(
        sources[0].initial == "<Clock>" && sources[1].initial == "Time until Christmas:",
        "wrong original initial strings"
    );
    let mut worker = TextWorker::spawn(&worker, &sources, id(1), ClockSnapshot::new(EPOCH)?)?;
    let outcome = run(&mut worker, &evidence);
    worker.stop();
    let until = Instant::now() + Duration::from_secs(2);
    while worker.poll_retirement() != Retirement::Reaped {
        if Instant::now() >= until {
            bail!("text child retirement unconfirmed; primary={outcome:?}");
        }
        thread::sleep(Duration::from_millis(1));
    }
    outcome?;
    println!("diagnostic original-program text fixture passed; child reaped");
    Ok(())
}
fn id(sequence: u64) -> TextTransaction {
    TextTransaction {
        generation: 1,
        sequence,
        base_revision: sequence - 1,
    }
}
fn event(worker: &mut TextWorker) -> Result<TextWorkerEvent> {
    loop {
        if let Some(event) = worker.poll()? {
            return Ok(event);
        }
        thread::sleep(Duration::from_millis(1));
    }
}
fn candidate(worker: &mut TextWorker) -> Result<TextBatch> {
    match event(worker)? {
        TextWorkerEvent::Candidate(batch) => Ok(batch),
        TextWorkerEvent::Accepted => bail!("unexpected receipt before candidate"),
    }
}
fn ack(worker: &mut TextWorker, transaction: TextTransaction) -> Result<()> {
    worker.accept(transaction, transaction.sequence)?;
    ensure!(
        matches!(event(worker)?, TextWorkerEvent::Accepted),
        "candidate before receipt"
    );
    Ok(())
}
struct Active {
    renderer: SceneRenderer,
    values: Vec<String>,
    revision: u64,
}
fn prepare(gpu: &Gpu, batch: &TextBatch) -> Result<Active> {
    ensure!(batch.values.len() == 2, "incomplete batch");
    let mut images = Vec::new();
    let mut budget = 0usize;
    for (index, value) in batch.values.iter().enumerate() {
        let limits = wlr_content::Limits {
            decoded_bytes: 4 << 20,
            ..wlr_content::Limits::default()
        };
        let raster = rasterize_text_layout(
            value,
            FONT,
            if index == 0 { 48. } else { 26. },
            TextLayout::default(),
            limits,
        )?;
        budget = budget
            .checked_add(raster.image.rgba.len())
            .context("text budget overflow")?;
        ensure!(budget <= 8 << 20, "pair text budget exceeded");
        images.push(SceneImage {
            pivot: [0.; 2],
            initially_visible: true,
            size: [raster.image.width as f32, raster.image.height as f32],
            source: ImageSource::Texture(raster.image),
            origin: [
                320. + raster.center_offset[0],
                if index == 0 { 230. } else { 115. } - raster.center_offset[1],
                0.,
            ],
            parallax_depth: [0.; 2],
            perspective: false,
            scale: [1.; 3],
            angles: [0.; 3],
            color: [1.; 4],
            blend_mode: BlendMode::Translucent,
            color_blend_mode: None,
            effects: Vec::new(),
            puppet: None,
            mesh: None,
        });
    }
    let scene = Scene {
        width: 640,
        height: 360,
        clear_color: [0.02, 0.04, 0.08, 1.],
        images,
        draw_order: None,
        particles: Vec::new(),
        particle_atlases: Vec::new(),
        sounds: Vec::new(),
        property_animations: Vec::new(),
        property_modules: Vec::new(),
        bloom: None,
        parallax: None,
        camera_zoom: wlr_content::CameraZoom::ONE,
        shake: None,
    };
    // Whole candidate resources are prepared before the caller replaces Active.
    let renderer = SceneRenderer::new(gpu, &scene, wgpu::TextureFormat::Rgba8Unorm)?;
    Ok(Active {
        renderer,
        values: batch.values.clone(),
        revision: batch.transaction.sequence,
    })
}
fn run(worker: &mut TextWorker, evidence: &Path) -> Result<()> {
    let gpu = Gpu::new(Gpu::instance(), None)?;
    let first = candidate(worker)?;
    ensure!(
        first.transaction == id(1) && first.clock.milliseconds() == EPOCH,
        "wrong first transaction"
    );
    ensure!(
        first.values == ["23:58", "Time until Christmas:\n0 hours, 2 minutes"],
        "unexpected original first outputs: {:?}",
        first.values
    );
    let mut active = prepare_checked(&gpu, &first)?;
    ack(worker, first.transaction)?;
    let first_pixels = active
        .renderer
        .capture(&gpu, [640, 360], Duration::ZERO, EPOCH)?;
    save(&evidence.join("first.png"), &first_pixels)?;
    worker.tick(id(2), ClockSnapshot::new(EPOCH + 60_000)?)?;
    let second = candidate(worker)?;
    ensure!(
        second.values == ["23:59", "Time until Christmas:\n0 hours, 1 minutes"],
        "unexpected original second outputs: {:?}",
        second.values
    );
    let raster_bad = TextBatch {
        transaction: second.transaction,
        clock: second.clock,
        values: vec![
            second.values[0].clone(),
            "W".repeat(wlr_script::MAX_TEXT_BYTES),
        ],
    };
    ensure!(
        prepare_checked(&gpu, &raster_bad).is_err(),
        "oversized raster accepted"
    );
    // A malformed second value must fail preparation without touching Active.
    let bad = TextBatch {
        transaction: second.transaction,
        clock: second.clock,
        values: vec![
            second.values[0].clone(),
            "x".repeat(wlr_script::MAX_TEXT_BYTES + 1),
        ],
    };
    // Production VM/IPC guarantees the string cap; the rendering boundary also
    // validates the entire candidate before allocating or replacing anything.
    ensure!(
        prepare_checked(&gpu, &bad).is_err(),
        "oversized candidate accepted"
    );
    ensure!(
        active.revision == 1 && active.values == first.values,
        "failed preparation partially committed"
    );
    let retained_pixels = active
        .renderer
        .capture(&gpu, [640, 360], Duration::ZERO, EPOCH)?;
    ensure!(
        retained_pixels == first_pixels,
        "failed preparation changed visible pixels"
    );
    let prepared = prepare_checked(&gpu, &second)?;
    active = prepared; // One ownership swap commits both layers/resources.
    ack(worker, second.transaction)?;
    let second_pixels =
        active
            .renderer
            .capture(&gpu, [640, 360], Duration::ZERO, EPOCH + 60_000)?;
    save(&evidence.join("second.png"), &second_pixels)?;
    let row_changes = |range: std::ops::Range<usize>| {
        range
            .flat_map(|row| (row * 640 * 4..(row + 1) * 640 * 4).step_by(4))
            .filter(|&p| first_pixels[p..p + 4] != second_pixels[p..p + 4])
            .count()
    };
    let clock_changes = row_changes(50..170);
    let countdown_changes = row_changes(180..320);
    ensure!(
        clock_changes > 8 && countdown_changes > 8,
        "both text regions must visibly change"
    );
    fs::write(
        evidence.join("summary.json"),
        serde_json::to_vec_pretty(
            &json!({ "scope":"unchanged actual Minimal programs on supported orthographic fixture; stock scene unsupported", "epochs":[EPOCH,EPOCH+60_000], "values":[first.values,second.values], "clock_changed_pixels":clock_changes,"countdown_changed_pixels":countdown_changes,"failed_candidate_retains_pixels":true,"failed_raster_retains_pixels":true,"revision":active.revision,"atomic_commit":"whole prepared renderer replacement; diagnostic only", "timezone":"UTC" }),
        )?,
    )?;
    Ok(())
}
fn prepare_checked(gpu: &Gpu, batch: &TextBatch) -> Result<Active> {
    ensure!(
        batch
            .values
            .iter()
            .all(|s| s.len() <= wlr_script::MAX_TEXT_BYTES && !s.contains('\0')),
        "invalid text batch"
    );
    prepare(gpu, batch)
}
fn save(path: &Path, pixels: &[u8]) -> Result<()> {
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    let mut bytes = Vec::new();
    image::write_buffer_with_format(
        &mut std::io::Cursor::new(&mut bytes),
        pixels,
        640,
        360,
        image::ColorType::Rgba8,
        image::ImageFormat::Png,
    )?;
    file.write_all(&bytes)?;
    Ok(())
}
