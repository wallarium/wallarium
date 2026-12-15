//! Waves driven by `speed * g_Time` stay smooth after hours of scene time.
use std::path::Path;
use std::time::{Duration, Instant};

use wlr_content::{Scene, SceneLoadOptions};

use super::{put, rgba_tex};
use crate::{Gpu, SceneRenderer};

const EXTENT: [u32; 2] = [256, 2];
const VERTEX: &[u8] = b"attribute vec3 a_Position;attribute vec2 a_TexCoord;uniform mat4 g_ModelViewProjectionMatrix;varying vec2 uv;void main(){gl_Position=mul(vec4(a_Position,1.0),g_ModelViewProjectionMatrix);uv=a_TexCoord;}";
const FRAGMENT: &[u8] = b"uniform sampler2D g_Texture0;uniform float g_Time;varying vec2 uv;void main(){vec2 phase=uv.x*8.0+5.0*g_Time*vec2(1.0,-0.16161616);gl_FragColor=vec4(sin(phase)*0.5+0.5,cos(phase.x)*0.5+0.5,1.0);}";

fn scene(root: &Path) -> Result<Scene, String> {
    for name in ["shaders", "materials", "models", "effects/wave"] {
        std::fs::create_dir_all(root.join(name)).map_err(|error| error.to_string())?;
    }
    for (name, bytes) in [
        ("project.json", br#"{"type":"scene","title":"Long-running wave","file":"scene.json"}"#.as_slice()),
        ("scene.json", br#"{"general":{"orthogonalprojection":{"width":256,"height":2}},"objects":[{"image":"models/source.json","size":"256 2","effects":[{"file":"effects/wave/effect.json","passes":[{}]}]}]}"#),
        ("models/source.json", br#"{"material":"materials/source.json"}"#),
        ("materials/source.json", br#"{"passes":[{"shader":"genericimage2","textures":["source"]}]}"#),
        ("effects/wave/effect.json", br#"{"passes":[{"material":"materials/wave.json"}]}"#),
        ("materials/wave.json", br#"{"passes":[{"shader":"long-wave"}]}"#),
        ("shaders/genericimage2.vert", include_bytes!("../../wlr-content/src/shader/reference/genericimage2.vert")),
        ("shaders/genericimage2.frag", include_bytes!("../../wlr-content/src/shader/reference/genericimage2.frag")),
        ("shaders/long-wave.vert", VERTEX),
        ("shaders/long-wave.frag", FRAGMENT),
    ] {
        put(&root.join(name), bytes)?;
    }
    let pixels = vec![255; (EXTENT[0] * EXTENT[1] * 4) as usize];
    put(
        &root.join("materials/source.tex"),
        &rgba_tex(3, &[(EXTENT, pixels)])?,
    )?;
    let worker = crate::scene_snapshot_tests::controls::worker()?;
    let metadata = wlr_content::load_project(root).map_err(|error| error.to_string())?;
    wlr_content::load_scene_with_options(
        root,
        None,
        &metadata,
        &SceneLoadOptions {
            shader_host: &wlr_shader_worker::ShaderWorkerLauncher::new(&worker),
            deadline: Instant::now() + Duration::from_secs(90),
            cancel: &(|| false),
        },
    )
    .map_err(|error| error.to_string())
}

/// Largest channel error against f64 trigonometry of the exact phase.
fn worst_error(frame: &[u8], seconds: u64) -> f64 {
    let mut worst = 0.0_f64;
    for (x, pixel) in frame.as_chunks::<4>().0[..EXTENT[0] as usize]
        .iter()
        .enumerate()
    {
        let across = (x as f64 + 0.5) / f64::from(EXTENT[0]) * 8.0;
        let turn = 5.0 * seconds as f64;
        let slow = across + turn * f64::from(-0.16161616_f32);
        let waves = [(across + turn).sin(), slow.sin(), (across + turn).cos()];
        for (&actual, wave) in pixel.iter().zip(waves) {
            worst = worst.max((f64::from(actual) - (wave * 0.5 + 0.5) * 255.0).abs());
        }
    }
    worst
}

#[test]
#[ignore = "Vulkan GPU and WLR_SHADER_WORKER"]
fn time_driven_waves_stay_smooth_after_hours_of_scene_time() -> Result<(), String> {
    let dir = tempfile::TempDir::new().map_err(|error| error.to_string())?;
    let scene = scene(dir.path())?;
    let gpu = Gpu::new(Gpu::instance(), None).map_err(|error| error.to_string())?;
    let renderer = || {
        SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm)
            .map_err(|error| error.to_string())
    };
    // Every time is drawn by a fresh renderer, so only the clock value differs.
    for seconds in [0, 10, 3_600, 20_580, 20_600, 43_200, 86_400] {
        let frame = renderer()?
            .capture(&gpu, EXTENT, Duration::from_secs(seconds), 0)
            .map_err(|error| error.to_string())?;
        // The phase itself is an f32: its rounding grows to 1/32 rad in a day.
        let rounding = f64::from((5.0 * seconds as f32).next_up() - 5.0 * seconds as f32);
        let error = worst_error(&frame, seconds);
        if error > 2.0 + rounding * 255.0 {
            return Err(format!("t={seconds}: wave is off by {error:.1}/255"));
        }
    }
    // A renderer that has drawn every frame before that point matches a fresh one.
    let mut running = renderer()?;
    let step = Duration::from_nanos(1_000_000_000 / 144);
    let end = Duration::from_secs(20_600);
    for frame in (1..=2_880).rev() {
        running
            .produce(&gpu, end - step * frame)
            .map_err(|error| error.to_string())?;
    }
    let continuous = running.capture(&gpu, EXTENT, end, 0);
    let fresh = renderer()?.capture(&gpu, EXTENT, end, 0);
    if continuous.map_err(|error| error.to_string())? != fresh.map_err(|error| error.to_string())? {
        return Err("frames before the capture changed it".into());
    }
    Ok(())
}
