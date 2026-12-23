//! Ignored production-path pulse proof; no native parity or saturation-specific claim.
use std::path::Path;
use std::time::{Duration, Instant};

use wlr_content::{ImageEffect, PassTexture, Scene, SceneLoadOptions};

use super::{max_diff, put, rgba_tex};
use crate::{Gpu, PreparedPass, SceneRenderer, readback};

const EXTENT: [u32; 2] = [2, 2];
const TIMES: [u64; 2] = [0, 7];
const MAX_LSB: u8 = 1;
const MIN_NEGATIVE_RGB_LSB: u8 = 8;
const SOURCE: [u8; 4] = [128, 96, 64, 255];
const NOISE: [u8; 4] = [0, 255, 64, 192];
const MASK: [u8; 4] = [0, 255, 255, 0];

const VERTEX: &str = r#"
// [COMBO] {"material":"audio","combo":"AUDIOPROCESSING","default":2}
attribute vec3 a_Position;
attribute vec2 a_TexCoord;
uniform mat4 g_ModelViewProjectionMatrix;
varying vec2 uv;
#if AUDIOPROCESSING
uniform float g_AudioSpectrum16Left[16];
float audioResponse() { float response=0.0; for(int i=0;i<16;i++){response+=g_AudioSpectrum16Left[i];} return response; }
#endif
void main() {
    gl_Position=mul(vec4(a_Position,1.0),g_ModelViewProjectionMatrix);
    uv=a_TexCoord;
#if AUDIOPROCESSING
    gl_Position.x+=audioResponse();
#endif
}
"#;

// Selected version's non-audio equation, with first-party names and the active
// BLENDMODE=9 expression expanded from common_blending.h: mix(A,min(A+B,1),p).
// Noise motion, pow and final saturation intentionally match the supplied version.
const FRAGMENT: &str = r#"
uniform sampler2D g_Texture0;
uniform sampler2D g_Texture1; // {"default":"pulse-noise"}
#if MASK == 1
uniform sampler2D g_Texture2; // {"default":"pulse-mask"}
#endif
uniform float g_Time;
uniform float speed; // {"material":"speed","default":1.49}
uniform float phase; // {"material":"phase","default":1.13}
uniform float amount; // {"material":"amount","default":1.0}
uniform vec2 bounds; // {"material":"bounds","default":"0.5 1"}
uniform float noiseSpeed; // {"material":"noisespeed","default":0.09}
uniform float noiseAmount; // {"material":"noiseamount","default":0.46}
uniform float power; // {"material":"power","default":0.77}
uniform vec3 lowTint; // {"material":"tintlow","default":"1 0 0"}
uniform vec3 highTint; // {"material":"tinthigh","default":"0.99215686 0.58431373 0.96470588"}
varying vec2 uv;
void main() {
    vec4 sourceSample=texSample2D(g_Texture0,uv);
    vec4 albedo=sourceSample;
    float pulse=smoothstep(bounds.x,bounds.y,sin(g_Time*speed+phase)*0.5+0.5)*amount;
    float noise=texSample2D(g_Texture1,vec2(g_Time,g_Time*0.333)*noiseSpeed).r*noiseAmount;
    pulse=pow(pulse+noise,power);
    vec3 A=albedo.rgb*lowTint;
    vec3 B=albedo.rgb*highTint;
    albedo.rgb=mix(A,min(A+B,vec3(1.0)),pulse);
#if MASK == 1
    albedo=mix(sourceSample,albedo,texSample2D(g_Texture2,uv).r);
#endif
    gl_FragColor=saturate(albedo);
}
"#;

struct Control {
    name: &'static str,
    mask: bool,
    old_motion: bool,
}

const CONTROLS: [Control; 4] = [
    Control {
        name: "actual-mask0",
        mask: false,
        old_motion: false,
    },
    Control {
        name: "actual-mask1",
        mask: true,
        old_motion: false,
    },
    Control {
        name: "negative-old-motion-mask0",
        mask: false,
        old_motion: true,
    },
    Control {
        name: "negative-old-motion-mask1",
        mask: true,
        old_motion: true,
    },
];

struct Loaded {
    scene: Scene,
    expected: [[u8; 16]; 2],
}

// Independent scalar reference, evaluated before Gpu exists.
// Nearest-clamp2x2 and literal fixed times avoid sampling-filter ambiguity.
fn expected(control: &Control, seconds: u64) -> [u8; 16] {
    let time = seconds as f64;
    let (u, v) = if control.old_motion {
        (time * 0.08333333 * 0.09, time * 0.02777777 * 0.09)
    } else {
        (time * 0.09, time * 0.333 * 0.09)
    };
    let x = usize::from(u >= 0.5);
    let y = usize::from(v >= 0.5);
    let noise = f64::from(NOISE[y * 2 + x]) / 255.0;
    let wave = (time * 1.49 + 1.13).sin() * 0.5 + 0.5;
    let t = ((wave - 0.5) / 0.5).clamp(0.0, 1.0);
    let pulse = (t * t * (3.0 - 2.0 * t) + noise * 0.46).powf(0.77);
    let low = [1.0, 0.0, 0.0];
    let high = [0.99215686, 0.58431373, 0.96470588];
    let mut output = [0; 16];
    for (pixel, rgba) in output.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        for (channel, (&low, &high)) in low.iter().zip(&high).enumerate() {
            let source = f64::from(SOURCE[channel]) / 255.0;
            let a = source * low;
            let b = source * high;
            let blended = a + ((a + b).min(1.0) - a) * pulse;
            let mask = if control.mask {
                f64::from(MASK[pixel]) / 255.0
            } else {
                1.0
            };
            let result = source + (blended - source) * mask;
            rgba[channel] = (result.clamp(0.0, 1.0) * 255.0).round() as u8;
        }
        rgba[3] = 255;
    }
    output
}

fn make_fixture(root: &Path, control: &Control) -> Result<(), String> {
    for name in ["shaders", "materials", "models", "effects/pulse"] {
        std::fs::create_dir_all(root.join(name)).map_err(|error| error.to_string())?;
    }
    let scene = format!(
        r#"{{"general":{{"orthogonalprojection":{{"width":2,"height":2}}}},"objects":[{{"image":"models/source.json","size":"2 2","effects":[{{"file":"effects/pulse/effect.json","passes":[{{"combos":{{"AUDIOPROCESSING":0,"MASK":{}}}}}]}}]}}]}}"#,
        u8::from(control.mask),
    );
    for (name, bytes) in [
        ("project.json", br#"{"type":"scene","title":"First-party pulse motion proof","file":"scene.json"}"#.as_slice()),
        ("scene.json", scene.as_bytes()),
        ("models/source.json", br#"{"material":"materials/source.json"}"#),
        ("materials/source.json", br#"{"passes":[{"shader":"genericimage2","textures":["source"]}]}"#),
        ("effects/pulse/effect.json", br#"{"passes":[{"material":"materials/probe.json"}]}"#),
        ("materials/probe.json", br#"{"passes":[{"shader":"renamed-pulse-probe","combos":{"AUDIOPROCESSING":1},"textures":[null,"pulse-noise"]}]}"#),
        ("shaders/genericimage2.vert", include_bytes!("../../wlr-content/src/shader/reference/genericimage2.vert")),
        ("shaders/genericimage2.frag", include_bytes!("../../wlr-content/src/shader/reference/genericimage2.frag")),
        ("shaders/renamed-pulse-probe.vert", VERTEX.as_bytes()),
    ] {
        put(&root.join(name), bytes)?;
    }
    let fragment = if control.old_motion {
        FRAGMENT.replace(
            "vec2(g_Time,g_Time*0.333)",
            "vec2(g_Time*0.08333333,g_Time*0.02777777)",
        )
    } else {
        FRAGMENT.to_owned()
    };
    put(
        &root.join("shaders/renamed-pulse-probe.frag"),
        fragment.as_bytes(),
    )?;
    // TEX header storage4x2, logical2x2, nearest clamp. Padding cannot appear in
    // the output: the production source-copy pass must normalize logical UV.
    let mut source = b"TEXV0005\0TEXI0001\0".to_vec();
    for value in [0u32, 3, 4, 2, 2, 2, 0] {
        source.extend_from_slice(&value.to_le_bytes());
    }
    source.extend_from_slice(b"TEXB0001\0");
    for value in [1u32, 1, 4, 2, 32] {
        source.extend_from_slice(&value.to_le_bytes());
    }
    for _ in 0..2 {
        source.extend_from_slice(&SOURCE.repeat(2));
        source.extend_from_slice(&[255, 0, 255, 255].repeat(2));
    }
    put(&root.join("materials/source.tex"), &source)?;
    for (name, red) in [("pulse-noise", &NOISE), ("pulse-mask", &MASK)] {
        if name == "pulse-mask" && !control.mask {
            continue;
        }
        let pixels = red.iter().flat_map(|&r| [r, 0, 0, 255]).collect();
        put(
            &root.join(format!("materials/{name}.tex")),
            &rgba_tex(3, &[(EXTENT, pixels)])?,
        )?;
    }
    Ok(())
}

fn prepare(root: &Path, worker: &Path, deadline: Instant) -> Result<Vec<Loaded>, String> {
    let mut loaded = Vec::with_capacity(CONTROLS.len());
    for control in &CONTROLS {
        let project = root.join(control.name);
        let expected = TIMES.map(|time| expected(control, time));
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
            return Err("requires one image".into());
        };
        let [ImageEffect::AuthoredPass(pass)] = image.effects.as_slice() else {
            return Err("requires one READY authored pulse".into());
        };
        let wlr_content::ImageSource::TextureWithInfo { copy, .. } = &image.source else {
            return Err("missing padded source-copy".into());
        };
        if pass.output_extent != EXTENT
            || copy.info.storage != [4, 2]
            || copy.info.logical != EXTENT
            || copy.info.flags != 3
            || pass.pipeline.combos.get("AUDIOPROCESSING") != Some(&0)
            || pass.pipeline.combos.get("MASK") != Some(&i32::from(control.mask))
            || pass.pipeline.samplers.len() != if control.mask { 3 } else { 2 }
            || !matches!(pass.textures.get(&0), Some(PassTexture::CurrentImage(_)))
            || pass
                .textures
                .get(&1)
                .and_then(PassTexture::asset_texture)
                .is_none()
            || pass.textures.contains_key(&2) != control.mask
        {
            return Err("prepared pulse contract disagrees with frozen input".into());
        }
        for (slot, texture) in &pass.textures {
            if let Some(texture) = texture.asset_texture()
                && (texture.info.flags != 3
                    || texture.info.storage != EXTENT
                    || texture.mips.len() != 1)
            {
                return Err(format!("slot{slot}: fixture sampler contract changed"));
            }
        }
        loaded.push(Loaded { scene, expected });
    }
    Ok(loaded)
}

// Uses the existing production renderer/readback boundary, with the same device
// for all eight finite captures. Error scopes also cover renderer preparation.
fn capture(gpu: &Gpu, scene: &Scene, time: u64) -> Result<Vec<u8>, String> {
    let internal = gpu.device.push_error_scope(wgpu::ErrorFilter::Internal);
    let memory = gpu.device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
    let validation = gpu.device.push_error_scope(wgpu::ErrorFilter::Validation);
    let result = (|| {
        let mut renderer = SceneRenderer::new(gpu, scene, wgpu::TextureFormat::Rgba8Unorm)
            .map_err(|error| error.to_string())?;
        renderer
            .capture(gpu, EXTENT, Duration::from_secs(time), 0)
            .map_err(|error| error.to_string())?;
        let Some(PreparedPass::Authored(pass)) = renderer.images[0].passes.last() else {
            return Err("production pass was not authored".into());
        };
        readback(gpu, &renderer.targets[pass.output], EXTENT).map_err(|error| error.to_string())
    })();
    let validation_error = pollster::block_on(validation.pop());
    let memory_error = pollster::block_on(memory.pop());
    let internal_error = pollster::block_on(internal.pop());
    if let Some(error) = validation_error.or(memory_error).or(internal_error) {
        return Err(format!(
            "GPU error: {error}; capture_result={:?}",
            result.as_ref().err()
        ));
    }
    result
}

fn run(root: &Path, worker: &Path) -> Result<(), String> {
    let loaded = prepare(root, worker, Instant::now() + Duration::from_secs(90))?;
    for (reference, mutation) in [(0, 2), (1, 3)] {
        let difference = max_diff(
            &loaded[reference].expected[1],
            &loaded[mutation].expected[1],
        )?;
        if difference[..3].iter().copied().max().unwrap_or(0) < MIN_NEGATIVE_RGB_LSB {
            return Err("independent old-motion oracle lacks pre-GPU separation".into());
        }
    }
    let gpu = Gpu::new(Gpu::instance(), None).map_err(|error| error.to_string())?;
    let mut time7 = Vec::with_capacity(CONTROLS.len());
    for (index, control) in loaded.iter().enumerate() {
        for (time_index, &time) in TIMES.iter().enumerate() {
            let raw = capture(&gpu, &control.scene, time)?;
            let difference = max_diff(&raw, &control.expected[time_index])?;
            if difference.into_iter().any(|delta| delta > MAX_LSB)
                || raw.as_chunks::<4>().0.iter().any(|pixel| pixel[3] != 255)
            {
                return Err(format!(
                    "case{index}/time{time}: raw RGBA oracle failed: max diff={difference:?}"
                ));
            }
            if time == 7 {
                time7.push(raw);
            }
        }
        if index >= 2 {
            let reference = index - 2;
            let difference = max_diff(&time7[index], &time7[reference])?;
            if difference[..3].iter().copied().max().unwrap_or(0) < MIN_NEGATIVE_RGB_LSB {
                return Err("actual old-motion GPU mismatch is not observable".into());
            }
        }
    }
    Ok(())
}

#[test]
#[ignore = "Vulkan GPU and WLR_SHADER_WORKER"]
fn production_worker_scene_pulse_motion_mask_and_padded_source_copy() -> Result<(), String> {
    let dir = tempfile::TempDir::new().map_err(|error| error.to_string())?;
    let worker = crate::scene_snapshot_tests::controls::worker()?;
    run(dir.path(), &worker)
}
