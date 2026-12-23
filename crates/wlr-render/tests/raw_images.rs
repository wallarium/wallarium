//! Ignored first-party public-loader/renderer proof. No proprietary assets or
//! display compositor. Pin the matching source, test ELF, and worker ELF before running.
#![cfg(target_os = "linux")]

use std::{
    collections::BTreeMap,
    fs::{DirBuilder, File, OpenOptions},
    io::Write,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use wlr_content::{
    ImageEffect, ImageSource, PassTexture, RawImageSource, Scene, SceneLoadOptions, TextureAddress,
    TextureFilter, TextureSampling, load_scene_from_resolved_with_options, resolve_project,
};
use wlr_render::{Gpu, SceneRenderer};

const RED: [u8; 4] = [255, 0, 0, 255];
const GREEN: [u8; 4] = [0, 255, 0, 255];
const BLUE: [u8; 4] = [0, 0, 255, 255];
const MEAN: [u8; 4] = [128, 128, 0, 255];
// Native row origin3/8 gives pixel-center UV5/8: linear weights1/4,3/4
// and nearestgreen; the nearest boundary is1/8 away before any GPU result.
const ROW_LINEAR: [u8; 4] = [64, 191, 0, 255];
const CHAIN: [u8; 4] = [128, 0, 0, 255];
const MAX_LSB: u8 = 1;
const MIN_NEGATIVE_RGB: u8 = 8;
// Exactly14 captures,4 public Scene loads and2 authored programs. The existing
// two-phase worker performs4 expected one-shot requests, fully before Gpu::new.
#[derive(Clone, Copy, Debug)]
struct Step {
    time: u64,
    rgba: [u8; 4],
    uploads: u64,
}
const INFINITE: [Step; 6] = [
    Step {
        time: 0,
        rgba: RED,
        uploads: 1,
    },
    Step {
        time: 100,
        rgba: GREEN,
        uploads: 2,
    },
    Step {
        time: 100,
        rgba: GREEN,
        uploads: 2,
    },
    Step {
        time: 350,
        rgba: RED,
        uploads: 3,
    },
    Step {
        time: 450,
        rgba: GREEN,
        uploads: 4,
    },
    Step {
        time: 10,
        rgba: RED,
        uploads: 5,
    },
];
const FINITE: [Step; 3] = [
    Step {
        time: 350,
        rgba: BLUE,
        uploads: 2,
    },
    Step {
        time: 1000,
        rgba: BLUE,
        uploads: 2,
    },
    Step {
        time: 100,
        rgba: GREEN,
        uploads: 3,
    },
];
const NEGATIVES: [(&str, [u8; 4], [u8; 4]); 7] = [
    ("native wrong filter", ROW_LINEAR, GREEN),
    ("authored wrong base clamp", CHAIN, [0, 128, 0, 255]),
    ("authored wrong effect clamp", CHAIN, [0, 0, 0, 255]),
    ("authored wrong effect nearest", CHAIN, RED),
    // Omitting Base leaves the red/green Current0 mean128; Effect then
    // multiplies that RGBA8 intermediate by the independent wrap mean1/2.
    ("base bypass", CHAIN, [64, 64, 0, 255]),
    ("effect bypass", CHAIN, RED),
    ("stuck clock", GREEN, RED),
];
const VERTEX: &[u8] = b"attribute vec3 a_Position;\nuniform mat4 g_ModelViewProjectionMatrix;\nvoid main(){gl_Position=g_ModelViewProjectionMatrix*vec4(a_Position,1.0);}\n";
const EFFECT_VERTEX: &[u8] = b"attribute vec3 a_Position;\nattribute vec2 a_TexCoord;\nvarying vec2 uv;\nvoid main(){uv=a_TexCoord;gl_Position=vec4(a_Position,1.0);}\n";
const BASE_FRAGMENT: &[u8] = b"uniform sampler2D g_Texture0;\nvoid main(){gl_FragColor=texSample2D(g_Texture0,vec2(1.25,0.5));}\n";
const EFFECT_FRAGMENT: &[u8] = b"uniform sampler2D g_Texture0;\nuniform sampler2D g_Texture1;\nvarying vec2 uv;\nvoid main(){gl_FragColor=texSample2D(g_Texture0,uv)*texSample2D(g_Texture1,vec2(1.0,0.5));}\n";

fn directory(path: &Path) -> Result<(), String> {
    DirBuilder::new()
        .mode(0o700)
        .create(path)
        .map_err(|e| format!("{}: {e}", path.display()))
}
fn write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|e| e.to_string())
}
fn check(deadline: Instant) -> Result<(), String> {
    if Instant::now() >= deadline {
        Err("absolute proof deadline exceeded between operations".into())
    } else {
        Ok(())
    }
}
fn required(name: &str) -> Result<PathBuf, String> {
    std::env::var_os(name)
        .map(PathBuf::from)
        .ok_or_else(|| format!("{name} required; no skip-success"))
}
fn declared_sha(name: &str) -> Result<String, String> {
    let value = std::env::var(name)
        .map_err(|_| format!("{name} required from external source/ELF verifier"))?;
    if value.len() != 64 || !value.bytes().all(|v| v.is_ascii_hexdigit()) {
        return Err(format!("{name} must be an externally verified SHA256"));
    }
    Ok(value)
}
#[derive(Debug, PartialEq, Eq)]
struct Stamp {
    dev: u64,
    inode: u64,
    bytes: u64,
    mtime: i64,
    mtime_ns: i64,
    ctime: i64,
    ctime_ns: i64,
}
impl Stamp {
    fn from(meta: &std::fs::Metadata) -> Self {
        Self {
            dev: meta.dev(),
            inode: meta.ino(),
            bytes: meta.len(),
            mtime: meta.mtime(),
            mtime_ns: meta.mtime_nsec(),
            ctime: meta.ctime(),
            ctime_ns: meta.ctime_nsec(),
        }
    }
}
struct WorkerPin {
    path: PathBuf,
    file: File,
    stamp: Stamp,
}
impl WorkerPin {
    fn open(path: PathBuf) -> Result<Self, String> {
        if !path.is_absolute() {
            return Err(
                "WLR_SHADER_WORKER must be exact absolute appointed capability path".into(),
            );
        }
        // Execute the provided path verbatim. No canonicalize, sibling or PATH search.
        let file = File::open(&path).map_err(|e| e.to_string())?;
        let meta = file.metadata().map_err(|e| e.to_string())?;
        if !meta.is_file() || meta.permissions().mode() & 0o111 == 0 {
            return Err("appointed worker is not executable regular file".into());
        }
        Ok(Self {
            path,
            file,
            stamp: Stamp::from(&meta),
        })
    }
    fn verify(&self) -> Result<(), String> {
        let held = Stamp::from(&self.file.metadata().map_err(|e| e.to_string())?);
        let path = Stamp::from(&std::fs::metadata(&self.path).map_err(|e| e.to_string())?);
        if held != self.stamp || path != self.stamp {
            return Err("appointed worker identity changed".into());
        }
        Ok(())
    }
}

// Literal first-party GIF LZW: eight-entry palette, clear8 before every index,
// end9; each code is four bits. Codec format is selected by magic, not .bin suffix.
fn gif(row: bool, infinite: bool) -> Vec<u8> {
    let width = if row { 2u16 } else { 1 };
    let mut data = b"GIF89a".to_vec();
    data.extend_from_slice(&width.to_le_bytes());
    data.extend_from_slice(&1u16.to_le_bytes());
    data.extend_from_slice(&[0xf2, 0, 0]);
    for rgb in [
        [0, 0, 0],
        [255, 0, 0],
        [0, 255, 0],
        [0, 0, 255],
        [255, 255, 255],
        [255, 255, 0],
        [255, 0, 255],
        [0, 255, 255],
    ] {
        data.extend(rgb);
    }
    if infinite {
        data.extend_from_slice(b"\x21\xff\x0bNETSCAPE2.0\x03\x01\0\0\0");
    }
    for (index, delay) in [(1u8, 10u16), (2, 20), (3, 5)]
        .into_iter()
        .take(if row { 1 } else { 3 })
    {
        data.extend_from_slice(&[0x21, 0xf9, 4, 4]);
        data.extend_from_slice(&delay.to_le_bytes());
        data.extend_from_slice(b"\0\0\x2c\0\0\0\0");
        data.extend_from_slice(&width.to_le_bytes());
        data.extend_from_slice(&1u16.to_le_bytes());
        data.extend_from_slice(&[0, 3, if row { 3 } else { 2 }, 8 | (index << 4)]);
        if row {
            data.push(8 | (2 << 4));
        }
        data.extend_from_slice(&[9, 0]);
    }
    data.push(0x3b);
    data
}

struct Fixture {
    base: PathBuf,
    preset: PathBuf,
}
impl Fixture {
    fn new(
        root: &Path,
        name: &str,
        row: bool,
        infinite: bool,
        chain: bool,
    ) -> Result<Self, String> {
        let root = root.join(name);
        directory(&root)?;
        let base = root.join("base");
        let preset = root.join("preset");
        directory(&base)?;
        directory(&preset)?;
        for dir in ["models", "materials", "shaders"] {
            directory(&base.join(dir))?;
        }
        directory(&preset.join("files"))?;
        let f = Self { base, preset };
        f.file("project.json", br#"{"type":"scene","file":"scene.json","general":{"properties":{"picture":{"type":"scenetexture","value":""}}}}"#)?;
        f.file(
            "models/image.json",
            br#"{"material":"materials/image.json","width":1,"height":1}"#,
        )?;
        write(
            &f.preset.join("project.json"),
            br#"{"dependency":"base","preset":{"picture":"files/retained.bin"}}"#,
        )?;
        write(&f.preset.join("files/retained.bin"), &gif(row, infinite))?;
        if chain {
            f.file("materials/image.json", br#"{"passes":[{"shader":"renamed_raw_base","textures":["missing-unused-original"],"usertextures":["picture"]}]}"#)?;
            f.file("shaders/renamed_raw_base.vert", VERTEX)?;
            f.file("shaders/renamed_raw_base.frag", BASE_FRAGMENT)?;
            f.file(
                "effect.json",
                br#"{"passes":[{"material":"materials/effect.json"}]}"#,
            )?;
            f.file("materials/effect.json", br#"{"passes":[{"shader":"renamed_raw_effect","textures":[null,"missing-unused-mask"],"usertextures":[null,"picture"]}]}"#)?;
            f.file("shaders/renamed_raw_effect.vert", EFFECT_VERTEX)?;
            f.file("shaders/renamed_raw_effect.frag", EFFECT_FRAGMENT)?;
            f.file("scene.json",br#"{"general":{"orthogonalprojection":{"width":1,"height":1}},"objects":[{"image":"models/image.json","origin":[0.5,0.5,0],"size":[1,1],"effects":[{"file":"effect.json","passes":[{}]}]}]}"#)?;
        } else {
            f.file("materials/image.json", br#"{"passes":[{"shader":"genericimage2","textures":["missing-unused-original"],"usertextures":["picture"]}]}"#)?;
            f.file(
                "shaders/genericimage2.vert",
                include_bytes!("../../wlr-content/src/shader/reference/genericimage2.vert"),
            )?;
            f.file(
                "shaders/genericimage2.frag",
                include_bytes!("../../wlr-content/src/shader/reference/genericimage2.frag"),
            )?;
            f.file("scene.json", if row { br#"{"general":{"orthogonalprojection":{"width":1,"height":1}},"objects":[{"image":"models/image.json","origin":[0.375,0.5,0],"size":[1,1]}]}"# } else { br#"{"general":{"orthogonalprojection":{"width":1,"height":1}},"objects":[{"image":"models/image.json","origin":[0.5,0.5,0],"size":[1,1]}]}"# })?;
        }
        Ok(f)
    }
    fn file(&self, name: &str, bytes: &[u8]) -> Result<(), String> {
        write(&self.base.join(name), bytes)
    }
    fn load(&self, worker: &WorkerPin, deadline: Instant) -> Result<Scene, String> {
        check(deadline)?;
        worker.verify()?;
        let resolved = resolve_project(
            &self.preset,
            &BTreeMap::from([("base".into(), self.base.clone())]),
        )
        .map_err(|e| e.to_string())?;
        let options = SceneLoadOptions {
            shader_host: &wlr_shader_worker::ShaderWorkerLauncher::new(&worker.path),
            deadline,
            cancel: &|| false,
        };
        let result = load_scene_from_resolved_with_options(&resolved, None, &options)
            .map_err(|e| e.to_string());
        worker.verify()?;
        result
    }
}
struct Prepared {
    infinite: Scene,
    finite: Scene,
    row: Scene,
    chain: Scene,
}
fn raw(scene: &Scene) -> Result<&RawImageSource, String> {
    match &scene
        .images
        .first()
        .ok_or("public loader omitted image")?
        .source
    {
        ImageSource::Raw(source) => Ok(source),
        _ => Err("public loader did not produce native Raw source".into()),
    }
}
fn prepare(root: &Path, worker: &WorkerPin, deadline: Instant) -> Result<Prepared, String> {
    let infinite = Fixture::new(root, "infinite", false, true, false)?.load(worker, deadline)?;
    let finite = Fixture::new(root, "finite", false, false, false)?.load(worker, deadline)?;
    let row = Fixture::new(root, "row", true, false, false)?.load(worker, deadline)?;
    let chain = Fixture::new(root, "chain", true, false, true)?.load(worker, deadline)?;
    for Step {
        time, rgba: color, ..
    } in INFINITE
    {
        if raw(&infinite)?.frame_at(Duration::from_millis(time)).rgba != color {
            return Err("infinite literal decoded frame mismatch".into());
        }
    }
    for Step {
        time, rgba: color, ..
    } in FINITE
    {
        if raw(&finite)?.frame_at(Duration::from_millis(time)).rgba != color {
            return Err("finite literal decoded frame mismatch".into());
        }
    }
    if raw(&row)?.frame_at(Duration::ZERO).rgba != [RED, GREEN].concat() {
        return Err("literal red/green row mismatch".into());
    }
    let ImageSource::AuthoredBase(base) = &chain.images[0].source else {
        return Err("chain lacks authored Base".into());
    };
    let Some(PassTexture::Raw(base_raw)) = base.textures.get(&0) else {
        return Err("Base0 lacks Raw resource".into());
    };
    let [ImageEffect::AuthoredPass(effect)] = chain.images[0].effects.as_slice() else {
        return Err("chain lacks one authored Effect".into());
    };
    let Some(PassTexture::Raw(effect_raw)) = effect.textures.get(&1) else {
        return Err("Effect1 lacks Raw resource".into());
    };
    if !matches!(effect.textures.get(&0), Some(PassTexture::CurrentImage(_)))
        || !std::ptr::eq(
            base_raw.frame_at(Duration::ZERO),
            effect_raw.frame_at(Duration::ZERO),
        )
    {
        return Err("shared Arc/Current0 routing changed".into());
    }
    write(&root.join("prepared.txt"),format!("observed_scenes=4 observed_authored_passes=2 expected_worker_programs=2 expected_worker_requests=4\nBaseSourceSHA={}\nEffectSourceSHA={}\nall_preparation_before_gpu=true\n",base.pipeline.source_sha256,effect.pipeline.source_sha256).as_bytes())?;
    Ok(Prepared {
        infinite,
        finite,
        row,
        chain,
    })
}
fn negatives() -> Result<(), String> {
    for (label, reference, wrong) in NEGATIVES {
        let distance = reference[..3]
            .iter()
            .zip(&wrong[..3])
            .map(|(&a, &b)| a.abs_diff(b))
            .max()
            .unwrap_or(0);
        if distance < MIN_NEGATIVE_RGB || distance <= MAX_LSB {
            return Err(format!("vacuous frozen negative {label}"));
        }
    }
    Ok(())
}
fn envelope() -> Result<(PathBuf, WorkerPin, Instant, Instant), String> {
    let start = Instant::now();
    let root = required("WLR_RAW_IMAGE_PROOF")?;
    directory(&root)?;
    let source = declared_sha("WLR_RAW_SOURCE_SHA256")?;
    let elf = declared_sha("WLR_RAW_TEST_ELF_SHA256")?;
    let worker_sha = declared_sha("WLR_RAW_WORKER_SHA256")?;
    let worker = WorkerPin::open(required("WLR_SHADER_WORKER")?)?;
    worker.verify()?;
    write(&root.join("binding.txt"),format!("source_sha256={source}\ntest_elf_sha256={elf}\nworker_sha256={worker_sha}\nworker_path={}\nheld_identity={:?}\nSHA verification is required externally before invocation; in-process held/path identity stamps are checked pre/post every load.\n",worker.path.display(),worker.stamp).as_bytes())?;
    negatives()?;
    write(
        &root.join("negative-oracles.txt"),
        format!("{NEGATIVES:?}\nminimum_rgb_separation={MIN_NEGATIVE_RGB}\n").as_bytes(),
    )?;
    let executable = std::env::current_exe().map_err(|e| e.to_string())?;
    let executable_stamp = Stamp::from(&std::fs::metadata(&executable).map_err(|e| e.to_string())?);
    write(
        &root.join("actual-test-elf.txt"),
        format!(
            "path={} identity={executable_stamp:?}\n",
            executable.display()
        )
        .as_bytes(),
    )?;
    write(&root.join("literal-oracles.txt"),format!("infinite={INFINITE:?}\nfinite={FINITE:?}\nreconnect300=({BLUE:?},2)\nrevisit_first10=({RED:?},5)\nrowRepeat=({ROW_LINEAR:?},1)\nrowClamp=({GREEN:?},1)\nchain=({CHAIN:?},2)\nmax_lsb={MAX_LSB} exact_alpha=255 captures=14\n").as_bytes())?;
    for (name, color) in [
        ("red", RED),
        ("green", GREEN),
        ("blue", BLUE),
        ("mean", MEAN),
        ("row-linear", ROW_LINEAR),
        ("chain", CHAIN),
    ] {
        write(&root.join(format!("{name}.expected.rgba")), &color)?;
    }
    Ok((
        root,
        worker,
        start + Duration::from_secs(90),
        start + Duration::from_secs(120),
    ))
}

#[test]
fn raw_literal_oracles_reject_predeclared_wrong_filter_wrap_routing_and_stuck_clock() {
    negatives().unwrap();
}

#[test]
#[ignore = "CPU-only public-loader preflight; requires exact appointed worker and source/ELF binding env"]
fn raw_import_preflight_cpu_only() -> Result<(), String> {
    let (root, worker, prep, _) = envelope()?;
    let _prepared = prepare(&root, &worker, prep)?;
    worker.verify()?;
    write(
        &root.join("cpu-success.txt"),
        b"public Scenes prepared; GPU NOT_CREATED; actual GPU upload metrics NOT_RUN\n",
    )
}

fn capture(
    root: &Path,
    name: &str,
    gpu: &Gpu,
    renderer: &mut SceneRenderer,
    step: Step,
    deadline: Instant,
) -> Result<Vec<u8>, String> {
    let Step {
        time,
        rgba: color,
        uploads: count,
    } = step;
    check(deadline)?;
    let actual = match renderer.capture(gpu, [1, 1], Duration::from_millis(time), 0) {
        Ok(actual) => actual,
        Err(error) => {
            write(
                &root.join(format!("{name}.error.txt")),
                error.to_string().as_bytes(),
            )?;
            return Err(error.to_string());
        }
    };
    let observed = renderer.source_upload_count();
    let max = actual
        .iter()
        .zip(color)
        .map(|(&a, b)| a.abs_diff(b))
        .max()
        .unwrap_or(255);
    write(&root.join(format!("{name}.actual.rgba")), &actual)?;
    write(&root.join(format!("{name}.metrics.txt")),format!("active_ms={time} expected={color:?} max_rgba_lsb={max} expected_source_write_calls={count} actual_source_write_calls={observed:?}\n").as_bytes())?;
    if actual.len() != 4 || max > MAX_LSB || actual[3] != 255 || observed != Some(count) {
        return Err(format!(
            "{name}: frozen pixel/upload admission FAIL; first evidence retained"
        ));
    }
    Ok(actual)
}
fn renderer(
    root: &Path,
    name: &str,
    gpu: &Gpu,
    scene: &Scene,
    animated: bool,
    initial: u64,
) -> Result<SceneRenderer, String> {
    let renderer = SceneRenderer::new(gpu, scene, wgpu::TextureFormat::Rgba8Unorm)
        .map_err(|e| e.to_string())?;
    write(&root.join(format!("{name}.initial.metrics.txt")), format!("expected_animated={animated} actual_animated={} expected_initial_source_calls={initial} actual_initial_source_calls={:?}\n",renderer.has_animated_images(),renderer.source_upload_count()).as_bytes())?;
    if renderer.has_animated_images() != animated || renderer.source_upload_count() != Some(initial)
    {
        return Err("initial actual source uploads/animation admission FAIL".into());
    }
    Ok(renderer)
}
fn clamp_scene(row: &Scene) -> Result<Scene, String> {
    let source = raw(row)?.with_sampling(TextureSampling {
        address: TextureAddress::ClampToEdge,
        mag: TextureFilter::Nearest,
        min: TextureFilter::Nearest,
        mip: TextureFilter::Nearest,
    });
    if !std::ptr::eq(
        raw(row)?.frame_at(Duration::ZERO),
        source.frame_at(Duration::ZERO),
    ) {
        return Err("sampler rebind copied pixels".into());
    }
    Ok(Scene {
        draw_order: None,
        width: 1,
        height: 1,
        clear_color: [0.; 4],
        images: vec![wlr_content::SceneImage {
            pivot: row.images[0].pivot,
            initially_visible: true,
            source: ImageSource::Raw(source),
            origin: row.images[0].origin,
            parallax_depth: [0.; 2],
            perspective: false,
            size: [1., 1.],
            scale: [1.; 3],
            angles: [0.; 3],
            color: [1.; 4],
            blend_mode: wlr_content::BlendMode::Opaque,
            color_blend_mode: None,
            effects: Vec::new(),
            puppet: None,
            mesh: None,
        }],
        particles: Vec::new(),
        particle_atlases: Vec::new(),
        sounds: Vec::new(),
        property_animations: Vec::new(),
        property_modules: Vec::new(),
        bloom: None,
        parallax: None,
        camera_zoom: wlr_content::CameraZoom::ONE,
        shake: None,
    })
}

#[test]
#[ignore = "Root/ENV appointed Vulkan GPU proof only; external wall/RSS guard and fresh source/ELF bindings required"]
fn raw_public_import_clock_replay_sampling_and_actual_upload_counts() -> Result<(), String> {
    let (root, worker, prep, deadline) = envelope()?;
    let prepared = prepare(&root, &worker, prep)?;
    let clamp = clamp_scene(&prepared.row)?;
    check(deadline)?;
    let gpu = Gpu::new(Gpu::instance(), None).map_err(|e| e.to_string())?;
    // The SAME device/adapter renders all14 captures; no logging-only adapter.
    write(
        &root.join("adapter.txt"),
        format!("{:#?}\n", gpu.adapter.get_info()).as_bytes(),
    )?;
    let mut first = renderer(&root, "first", &gpu, &prepared.infinite, true, 1)?;
    let mut previous = None;
    for (i, step) in INFINITE.into_iter().enumerate() {
        let actual = capture(
            &root,
            &format!("infinite-{i}"),
            &gpu,
            &mut first,
            step,
            deadline,
        )?;
        if i == 2 {
            let identical = previous.as_ref() == Some(&actual);
            write(
                &root.join("same-time.metrics.txt"),
                format!("exact_repeat_identity={identical}\n").as_bytes(),
            )?;
            if !identical {
                return Err("same-time exact capture identity FAIL".into());
            }
        }
        previous = Some(actual);
    }
    let mut finite = renderer(&root, "finite", &gpu, &prepared.finite, true, 1)?;
    for (i, step) in FINITE.into_iter().enumerate() {
        capture(
            &root,
            &format!("finite-{i}"),
            &gpu,
            &mut finite,
            step,
            deadline,
        )?;
    }
    let mut reconnect = renderer(&root, "reconnect", &gpu, &prepared.infinite, true, 1)?;
    // Both output renderers must retain the immutable source after its Scene drops.
    drop(prepared.infinite);
    capture(
        &root,
        "reconnect-first-nonzero",
        &gpu,
        &mut reconnect,
        Step {
            time: 300,
            rgba: BLUE,
            uploads: 2,
        },
        deadline,
    )?;
    capture(
        &root,
        "first-after-other-renderer",
        &gpu,
        &mut first,
        Step {
            time: 10,
            rgba: RED,
            uploads: 5,
        },
        deadline,
    )?;
    let mut repeat = renderer(&root, "row-repeat", &gpu, &prepared.row, false, 1)?;
    let repeat_pixels = capture(
        &root,
        "row-repeat-linear",
        &gpu,
        &mut repeat,
        Step {
            time: 0,
            rgba: ROW_LINEAR,
            uploads: 1,
        },
        deadline,
    )?;
    let mut clamped = renderer(&root, "row-clamp", &gpu, &clamp, false, 1)?;
    let clamp_pixels = capture(
        &root,
        "row-clamp-nearest",
        &gpu,
        &mut clamped,
        Step {
            time: 0,
            rgba: GREEN,
            uploads: 1,
        },
        deadline,
    )?;
    let pair_distance = repeat_pixels[..3]
        .iter()
        .zip(&clamp_pixels[..3])
        .map(|(&a, &b)| a.abs_diff(b))
        .max()
        .unwrap_or(0);
    write(
        &root.join("policy-pair.metrics.txt"),
        format!("actual_rgb_separation={pair_distance} minimum={MIN_NEGATIVE_RGB}\n").as_bytes(),
    )?;
    if pair_distance < MIN_NEGATIVE_RGB {
        return Err("same Arc two sampler policies failed independent separation".into());
    }
    let mut chain = renderer(&root, "chain", &gpu, &prepared.chain, false, 2)?;
    capture(
        &root,
        "raw-base-effect-chain",
        &gpu,
        &mut chain,
        Step {
            time: 0,
            rgba: CHAIN,
            uploads: 2,
        },
        deadline,
    )?;
    worker.verify()?;
    write(&root.join("gpu-success.txt"),b"PASS captures=14 max_rgba_lsb=1 exact_alpha255 source_upload_calls_checked same_adapter\n")
}
