//! Ignored, bounded production-path proof. Expected values are literal first-party
//! controls, frozen before device creation; this is not the original A44 replay.

use std::path::Path;
use std::time::{Duration, Instant};

use wlr_content::{ImageEffect, PassTexture, Scene, SceneLoadOptions};

use super::{Gpu, PreparedPass, SceneRenderer, readback};

const EXTENT: [u32; 2] = [17, 13];
const MAX_LSB: u8 = 1;
const MIN_NEGATIVE_RGB_LSB: u8 = 8;
const VERTEX: &[u8] = b"attribute vec3 a_Position; attribute vec2 a_TexCoord; uniform mat4 g_ModelViewProjectionMatrix; varying vec2 uv; void main(){gl_Position=mul(vec4(a_Position,1.0),g_ModelViewProjectionMatrix);uv=a_TexCoord;}";
const MIP_COLORS: [[u8; 4]; 4] = [
    [16, 32, 48, 255],
    [80, 96, 112, 192],
    [144, 160, 176, 128],
    [208, 224, 240, 64],
];

struct Control {
    name: &'static str,
    expression: &'static str,
    flags: u32,
    mip_chain: bool,
    expected: [u8; 4],
}

// A constant-color level makes the LOD oracle independent of spatial filtering.
// LOD1.25 linearly mixes levels1/2 by .25, including alpha. At 17x13,
// uv*(17,26) has base-texel derivative lengths8 in both axes: lambda=3.
// The asymmetric3x2 wrap image at UV0 averages corners(0,230,179,255)=166.
const CONTROLS: [Control; 8] = [
    Control {
        name: "hardware-linear-lod1",
        expression: "texSample2DLod(g_Texture1,uv,1.0)",
        flags: 2,
        mip_chain: true,
        expected: [80, 96, 112, 192],
    },
    Control {
        name: "hardware-linear-lod1p25",
        expression: "texSample2DLod(g_Texture1,uv,1.25)",
        flags: 2,
        mip_chain: true,
        expected: [96, 112, 128, 176],
    },
    Control {
        name: "hardware-nearest-lod1p25",
        expression: "texSample2DLod(g_Texture1,uv,1.25)",
        flags: 3,
        mip_chain: true,
        expected: [80, 96, 112, 192],
    },
    Control {
        name: "hardware-implicit-lod3",
        expression: "texSample2D(g_Texture1,uv*vec2(17.0,26.0))",
        flags: 2,
        mip_chain: true,
        expected: [208, 224, 240, 64],
    },
    Control {
        name: "negative-forced-lod0",
        expression: "texSample2DLod(g_Texture1,uv,0.0)",
        flags: 2,
        mip_chain: true,
        expected: MIP_COLORS[0],
    },
    Control {
        name: "one-mip-clamp-uv0",
        expression: "texSample2D(g_Texture1,vec2(0.0,0.0))",
        flags: 2,
        mip_chain: false,
        expected: [0, 0, 0, 255],
    },
    Control {
        name: "one-mip-repeat-uv0",
        expression: "texSample2D(g_Texture1,vec2(0.0,0.0))",
        flags: 0,
        mip_chain: false,
        expected: [166, 0, 0, 255],
    },
    Control {
        name: "one-mip-repeat-negative-periods",
        expression: "texSample2D(g_Texture1,vec2(-1.0,2.0))",
        flags: 0,
        mip_chain: false,
        expected: [166, 0, 0, 255],
    },
];

struct LoadedControl {
    scene: Scene,
    expected: Vec<u8>,
}

pub(super) fn put(path: &Path, bytes: &[u8]) -> Result<(), String> {
    std::fs::write(path, bytes).map_err(|error| format!("write {}: {error}", path.display()))
}

fn rgba_tex(flags: u32, mips: &[([u32; 2], Vec<u8>)]) -> Result<Vec<u8>, String> {
    let Some((extent, _)) = mips.first() else {
        return Err("fixture TEX requires level zero".into());
    };
    let mut bytes = b"TEXV0005\0TEXI0001\0".to_vec();
    for value in [0, flags, extent[0], extent[1], extent[0], extent[1], 0] {
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    bytes.extend_from_slice(b"TEXB0001\0");
    for value in [1, mips.len() as u32] {
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    for (extent, rgba) in mips {
        if rgba.len() != (extent[0] * extent[1] * 4) as usize {
            return Err("first-party mip extent/byte mismatch".into());
        }
        for value in [extent[0], extent[1], rgba.len() as u32] {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        bytes.extend_from_slice(rgba);
    }
    Ok(bytes)
}

fn literal_pixels(color: [u8; 4], extent: [u32; 2]) -> Vec<u8> {
    color.repeat((extent[0] * extent[1]) as usize)
}

fn make_fixture(root: &Path, control: &Control) -> Result<(), String> {
    for name in ["shaders", "materials", "models"] {
        std::fs::create_dir_all(root.join(name)).map_err(|error| error.to_string())?;
    }
    let files: [(&str, &[u8]); 8] = [
        ("project.json", br#"{"type":"scene","title":"First-party production sampling proof","file":"scene.json"}"#),
        ("scene.json", br#"{"general":{"orthogonalprojection":{"width":17,"height":13}},"objects":[{"image":"models/source.json","size":"17 13","effects":[{"file":"effect.json","passes":[{}]}]}]}"#),
        ("models/source.json", br#"{"material":"materials/source.json"}"#),
        ("materials/source.json", br#"{"passes":[{"shader":"genericimage2","textures":["source"],"blending":"normal"}]}"#),
        ("effect.json", br#"{"passes":[{"material":"materials/control.json"}]}"#),
        ("materials/control.json", br#"{"passes":[{"shader":"first-party-sampling","textures":[null,"control"]}]}"#),
        ("shaders/genericimage2.vert", include_bytes!("../../wlr-content/tests/fixtures/genericimage2.vert")),
        ("shaders/genericimage2.frag", include_bytes!("../../wlr-content/tests/fixtures/genericimage2.frag")),
    ];
    for (name, bytes) in files {
        put(&root.join(name), bytes)?;
    }
    put(&root.join("shaders/first-party-sampling.vert"), VERTEX)?;
    let fragment = format!(
        "uniform sampler2D g_Texture1; varying vec2 uv; void main(){{gl_FragColor={};}}\n",
        control.expression
    );
    put(
        &root.join("shaders/first-party-sampling.frag"),
        fragment.as_bytes(),
    )?;
    put(
        &root.join("materials/source.tex"),
        &rgba_tex(2, &[(EXTENT, literal_pixels([43, 85, 129, 255], EXTENT))])?,
    )?;
    let mips = if control.mip_chain {
        [[8, 4], [4, 2], [2, 1], [1, 1]]
            .into_iter()
            .zip(MIP_COLORS)
            .map(|(extent, color)| (extent, literal_pixels(color, extent)))
            .collect()
    } else {
        let pixels = [0, 51, 230, 179, 102, 255]
            .into_iter()
            .flat_map(|red| [red, 0, 0, 255])
            .collect();
        vec![([3, 2], pixels)]
    };
    put(
        &root.join("materials/control.tex"),
        &rgba_tex(control.flags, &mips)?,
    )
}

fn load_controls(
    root: &Path,
    worker: &Path,
    deadline: Instant,
) -> Result<Vec<LoadedControl>, String> {
    let mut loaded = Vec::new();
    for control in &CONTROLS {
        let project = root.join(control.name);
        let expected = literal_pixels(control.expected, EXTENT);
        make_fixture(&project, control)?;
        let metadata = wlr_content::load_project(&project).map_err(|error| error.to_string())?;
        let scene = wlr_content::load_scene_with_options(
            &project,
            None,
            &metadata,
            &SceneLoadOptions {
                shader_host: &wlr_shader_worker::ShaderWorkerLauncher::new(worker),
                deadline,
                cancel: &(|| false),
            },
        )
        .map_err(|error| error.to_string())?;
        let [image] = scene.images.as_slice() else {
            return Err("proof requires one Scene image".into());
        };
        let [ImageEffect::AuthoredPass(pass)] = image.effects.as_slice() else {
            return Err("proof requires one READY authored pass".into());
        };
        let Some(texture) = pass.textures.get(&1).and_then(PassTexture::asset_texture) else {
            return Err("typed Asset slot1 absent".into());
        };
        if pass.output_extent != EXTENT
            || texture.mips.len() != if control.mip_chain { 4 } else { 1 }
            || texture.info.flags != control.flags
        {
            return Err("Scene metadata disagrees with frozen first-party resource policy".into());
        }
        let mask = pass
            .pipeline
            .samplers
            .iter()
            .find(|sampler| sampler.slot == 1)
            .ok_or("slot 1 missing from sampler plan")?;
        let wgsl = &pass.program.fragment.wgsl;
        let module =
            naga::front::wgsl::parse_str(wgsl).map_err(|error| error.emit_to_string(wgsl))?;
        let mut sampled = false;
        for function in module
            .functions
            .iter()
            .map(|(_, function)| function)
            .chain(module.entry_points.iter().map(|entry| &entry.function))
        {
            for (_, expression) in function.expressions.iter() {
                match expression {
                    naga::Expression::ImageLoad { .. } => {
                        return Err(format!(
                            "{}: unexpected image load in fragment WGSL",
                            control.name
                        ));
                    }
                    naga::Expression::ImageSample { image, .. } => {
                        if let naga::Expression::GlobalVariable(handle) =
                            &function.expressions[*image]
                            && module.global_variables[*handle]
                                .binding
                                .is_some_and(|binding| {
                                    binding.group == 0 && binding.binding == mask.texture_binding
                                })
                        {
                            sampled = true;
                        }
                    }
                    _ => {}
                }
            }
        }
        if !sampled {
            return Err(format!(
                "{}: missing hardware sample of slot 1",
                control.name
            ));
        }
        loaded.push(LoadedControl { scene, expected });
    }
    Ok(loaded)
}

#[derive(Default)]
struct Captured {
    raw: Vec<u8>,
    composite: Vec<u8>,
    error: Option<String>,
}

fn capture(gpu: &Gpu, scene: &Scene) -> Captured {
    let internal = gpu.device.push_error_scope(wgpu::ErrorFilter::Internal);
    let memory = gpu.device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
    let validation = gpu.device.push_error_scope(wgpu::ErrorFilter::Validation);
    let mut capture = Captured::default();
    let result = (|| {
        let mut renderer = SceneRenderer::new(gpu, scene, wgpu::TextureFormat::Rgba8Unorm)
            .map_err(|error| error.to_string())?;
        capture.composite = renderer
            .capture(gpu, EXTENT, Duration::ZERO, 0)
            .map_err(|error| error.to_string())?;
        let Some(PreparedPass::Authored(pass)) = renderer.images[0].passes.last() else {
            return Err("production renderer did not prepare the authored pass".to_owned());
        };
        capture.raw = readback(gpu, &renderer.targets[pass.output], EXTENT)
            .map_err(|error| error.to_string())?;
        Ok::<_, String>(())
    })();
    let validation_error = pollster::block_on(validation.pop());
    let memory_error = pollster::block_on(memory.pop());
    let internal_error = pollster::block_on(internal.pop());
    capture.error = result
        .err()
        .or_else(|| validation_error.map(|error| error.to_string()))
        .or_else(|| memory_error.map(|error| error.to_string()))
        .or_else(|| internal_error.map(|error| error.to_string()));
    capture
}

fn max_diff(actual: &[u8], expected: &[u8]) -> Result<[u8; 4], String> {
    if actual.len() != expected.len() || actual.is_empty() || !actual.len().is_multiple_of(4) {
        return Err("capture byte extent mismatch".into());
    }
    let mut maximum = [0; 4];
    for (index, (&actual, &expected)) in actual.iter().zip(expected).enumerate() {
        maximum[index % 4] = maximum[index % 4].max(actual.abs_diff(expected));
    }
    Ok(maximum)
}

fn run(root: &Path, worker: &Path) -> Result<(), String> {
    // Literal expectations and mutation separation are fixed and checked before
    // any device exists. Captures must later satisfy both positive and negative
    // checks; the intentional mismatch is never an ordinary oracle failure.
    for (reference, mutation) in [(1, 4), (5, 6)] {
        let separation = max_diff(&CONTROLS[reference].expected, &CONTROLS[mutation].expected)?;
        if separation[..3].iter().copied().max().unwrap_or(0) < MIN_NEGATIVE_RGB_LSB {
            return Err("frozen literal negative lacks pre-GPU separation".into());
        }
    }
    let loaded = load_controls(root, worker, Instant::now() + Duration::from_secs(90))?;
    if loaded.len() != 8 {
        return Err(format!(
            "expected 8 READY scenes, received {}",
            loaded.len()
        ));
    }
    // Every real public Scene loader and both owned worker phases finished before
    // this point. No compiler/worker process is created after the device exists.
    let gpu = Gpu::new(Gpu::instance(), None).map_err(|error| error.to_string())?;
    let mut raw_captures = Vec::new();
    for (index, control) in loaded.iter().enumerate() {
        let captured = capture(&gpu, &control.scene);
        let raw_diff = max_diff(&captured.raw, &control.expected);
        let composite_diff = max_diff(&captured.composite, &control.expected);
        if let Some(error) = captured.error {
            return Err(format!("case{index}: driver error: {error}"));
        }
        let raw_diff = raw_diff?;
        let composite_diff = composite_diff?;
        if raw_diff
            .into_iter()
            .chain(composite_diff)
            .any(|difference| difference > MAX_LSB)
        {
            return Err(format!(
                "case{index}: literal oracle comparison failed: raw max={raw_diff:?}, composite max={composite_diff:?}"
            ));
        }
        raw_captures.push(captured.raw);
        let pair = match index {
            4 => Some((1, "forced-lod0")),
            6 => Some((5, "wrong-wrap")),
            _ => None,
        };
        if let Some((reference, name)) = pair {
            let difference = max_diff(&raw_captures[index], &raw_captures[reference])?;
            if difference[..3].iter().copied().max().unwrap_or(0) < MIN_NEGATIVE_RGB_LSB {
                return Err(format!(
                    "negative {name}: mutation is not observable: max diff={difference:?}"
                ));
            }
        }
    }
    Ok(())
}

#[test]
#[ignore = "Vulkan GPU and WLR_SHADER_WORKER"]
fn production_worker_scene_renderer_literal_lod_and_wrap() -> Result<(), String> {
    let dir = tempfile::TempDir::new().map_err(|error| error.to_string())?;
    let worker = crate::scene_snapshot_tests::controls::worker()?;
    run(dir.path(), &worker)
}

#[path = "authored_pulse_gpu_tests.rs"]
mod pulse;
