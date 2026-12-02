//! Fixed all-pixel public-loader graph proof. Exact synthetic bytes, not real blur/shine parity.
#![cfg(target_os = "linux")]
#[path = "../../wlr-content/tests/support/local_multipass.rs"]
pub mod controls;
use std::{
    path::Path,
    time::{Duration, Instant},
};
use wlr_content::{ImageEffect, PassContext, PassTexture, Scene};
use wlr_render::{Gpu, RenderError, SCENE_GPU_PROFILE_BYTES, SCENE_GPU_PROFILE_MIB, SceneRenderer};

const BUDGET_SIDE: u32 = 4096;
const BUDGET_TARGET_PIXELS: u64 = (BUDGET_SIDE as u64).pow(2);
const BUDGET_TARGET_BYTES: u64 = BUDGET_TARGET_PIXELS * 4;
const BUDGET_FINAL_SAMPLERS: u32 = 7;
const BUDGET_DRAWS: usize = BUDGET_FINAL_SAMPLERS as usize;
const BUDGET_OUTPUTS: usize = BUDGET_DRAWS + 1;
const BUDGET_IMAGE_OUTPUT_BYTES: u64 = BUDGET_OUTPUTS as u64 * BUDGET_TARGET_BYTES;
const BUDGET_IMAGES: usize = (SCENE_GPU_PROFILE_BYTES / BUDGET_IMAGE_OUTPUT_BYTES) as usize;
const BUDGET_OUTPUT_BYTES: u64 = BUDGET_IMAGES as u64 * BUDGET_IMAGE_OUTPUT_BYTES;
const BASE_GEOMETRY_BYTES: usize = 72;
const BASE_UNIFORM_BYTES: usize = 64;
const EFFECT_GEOMETRY_BYTES: usize = 120;
const FINAL_PARAMS_BYTES: u64 = 256;
const BUDGET_IMAGE_METADATA_BYTES: u64 = FINAL_PARAMS_BYTES
    + (BASE_GEOMETRY_BYTES + BASE_UNIFORM_BYTES + BUDGET_DRAWS * EFFECT_GEOMETRY_BYTES) as u64;
const BUDGET_METADATA_BYTES: u64 = BUDGET_IMAGES as u64 * BUDGET_IMAGE_METADATA_BYTES;
const EXPECTED_RESERVATION: u64 =
    BUDGET_IMAGES as u64 * (BUDGET_IMAGE_OUTPUT_BYTES + BUDGET_IMAGE_METADATA_BYTES);
const _: () = {
    assert!(
        BUDGET_IMAGES >= 1,
        "budget fixture needs at least one image"
    );
    assert!(
        BUDGET_OUTPUT_BYTES == SCENE_GPU_PROFILE_BYTES,
        "GPU profile must fit a whole number of image chains"
    );
    assert!(
        BUDGET_SIDE <= 8192,
        "budget target exceeds the sampling side limit"
    );
    assert!(
        BUDGET_TARGET_PIXELS <= 32_000_000,
        "budget target exceeds the sampling pixel limit"
    );
    assert!(
        BUDGET_FINAL_SAMPLERS <= 8,
        "budget draw exceeds the sampling slot limit"
    );
};

struct Prepared {
    case: controls::Case,
    scene: Scene,
    _fixture: controls::Fixture,
}
struct Suite {
    cases: Vec<Prepared>,
    budget: Scene,
}

fn prepare(dir: &Path, worker: &Path) -> Result<Suite, String> {
    let mut cases = Vec::new();
    for kind in controls::KINDS {
        let case = controls::Case::new(kind);
        let fixture = controls::Fixture::at(dir.join(case.label), &case)?;
        let scene = fixture
            .load(
                &wlr_shader_worker::ShaderWorkerLauncher::new(worker),
                Instant::now() + Duration::from_secs(90),
            )
            .map_err(|error| format!("{}: {error}", case.label))?;
        cases.push(Prepared {
            case,
            scene,
            _fixture: fixture,
        });
    }
    // A zero-sampler base avoids allocating large CPU images. The image chains
    // fill the GPU profile with RGBA8 outputs before geometry and uniforms.
    let budget_case = controls::Case::new(controls::Kind::PQ);
    let fixture = controls::Fixture::at(dir.join("budget"), &budget_case)?;
    fixture.write(
        "materials/source0.json",
        br#"{"passes":[{"shader":"budget_base"}]}"#,
    )?;
    fixture.write("shaders/budget_base.vert",b"attribute vec3 a_Position;uniform mat4 g_ModelViewProjectionMatrix;void main(){gl_Position=g_ModelViewProjectionMatrix*vec4(a_Position,1.0);}")?;
    fixture.write(
        "shaders/budget_base.frag",
        b"void main(){gl_FragColor=vec4(0.1,0.2,0.3,1.0);}",
    )?;
    // The final draw reads every named output and the base output while writing
    // its own target, keeping all outputs live together.
    let named_targets = BUDGET_FINAL_SAMPLERS - 1;
    let fbos: Vec<_> = (0..named_targets)
        .map(|index| serde_json::json!({"name":format!("live{index}"),"scale":1,"format":"rgba8888"}))
        .collect();
    let mut draws: Vec<_> = (0..named_targets)
        .map(|index| serde_json::json!({"material":"materials/p.json","target":format!("live{index}")}))
        .collect();
    let mut reads: Vec<_> = (0..named_targets)
        .map(|index| serde_json::json!({"name":format!("live{index}"),"index":index}))
        .collect();
    reads.push(serde_json::json!({"name":"previous","index":named_targets}));
    draws.push(serde_json::json!({"material":"materials/budget_keep.json","bind":reads}));
    fixture.write(
        "effects/local/effect.json",
        &serde_json::to_vec(&serde_json::json!({"fbos":fbos,"passes":draws}))
            .map_err(|e| e.to_string())?,
    )?;
    fixture.write(
        "materials/budget_keep.json",
        br#"{"passes":[{"shader":"budget_keep"}]}"#,
    )?;
    fixture.write("shaders/budget_keep.vert",b"attribute vec3 a_Position;attribute vec2 a_TexCoord;varying vec2 uv;void main(){uv=a_TexCoord;gl_Position=vec4(a_Position,1.0);}")?;
    let declarations = (0..BUDGET_FINAL_SAMPLERS)
        .map(|slot| format!("uniform sampler2D g_Texture{slot};"))
        .collect::<String>();
    let samples = (0..BUDGET_FINAL_SAMPLERS)
        .map(|slot| format!("texSample2D(g_Texture{slot},uv)"))
        .collect::<Vec<_>>()
        .join("+");
    fixture.write(
        "shaders/budget_keep.frag",
        format!(
            "{declarations}varying vec2 uv;void main(){{gl_FragColor=({samples})/{BUDGET_FINAL_SAMPLERS}.0;}}"
        )
        .as_bytes(),
    )?;
    let budget_object = serde_json::json!({
        "image": "models/source0.json",
        "size": [BUDGET_SIDE, BUDGET_SIDE],
        "effects": [{
            "file": "effects/local/effect.json",
            "passes": vec![serde_json::json!({}); BUDGET_DRAWS],
        }],
    });
    let budget_scene = serde_json::json!({
        "general": {"orthogonalprojection": {"width": BUDGET_SIDE, "height": BUDGET_SIDE}},
        "objects": vec![budget_object; BUDGET_IMAGES],
    });
    fixture.write(
        "scene.json",
        &serde_json::to_vec(&budget_scene).map_err(|e| e.to_string())?,
    )?;
    let budget = fixture
        .load(
            &wlr_shader_worker::ShaderWorkerLauncher::new(worker),
            Instant::now() + Duration::from_secs(90),
        )
        .map_err(|error| format!("budget: {error}"))?;
    // Count each image's outputs, geometry, uniforms, and final composite Params.
    assert_eq!(
        budget.images.len(),
        BUDGET_IMAGES,
        "budget fixture must retain every image chain"
    );
    let mut reserved = 0;
    for (image_index, image) in budget.images.iter().enumerate() {
        let wlr_content::ImageSource::AuthoredBase(base) = &image.source else {
            return Err(format!(
                "budget image {image_index} requires a zero-sampler authored base"
            ));
        };
        assert!(base.pipeline.samplers.is_empty());
        assert!(base.textures.is_empty());
        assert_eq!(image.effects.len(), BUDGET_DRAWS);
        reserved += FINAL_PARAMS_BYTES;
        for (index, pass) in std::iter::once(base.as_ref())
            .chain(image.effects.iter().map(|effect| {
                let ImageEffect::AuthoredPass(pass) = effect else {
                    panic!("budget image {image_index} requires authored draws");
                };
                pass.as_ref()
            }))
            .enumerate()
        {
            assert_eq!(pass.output_extent, [BUDGET_SIDE; 2]);
            assert!(pass.source_copy.is_none());
            assert!(
                pass.textures
                    .values()
                    .all(|texture| matches!(texture, PassTexture::LocalTarget { .. }))
            );
            let geometry_bytes = pass.geometry.bytes.len();
            let uniform_bytes = pass
                .uniforms
                .iter()
                .map(|uniform| uniform.bytes.len())
                .sum::<usize>();
            if index == 0 {
                assert_eq!(geometry_bytes, BASE_GEOMETRY_BYTES);
                assert_eq!(uniform_bytes, BASE_UNIFORM_BYTES);
            } else {
                assert_eq!(geometry_bytes, EFFECT_GEOMETRY_BYTES);
                assert!(pass.uniforms.is_empty());
            }
            if index == BUDGET_DRAWS {
                let PassContext::LocalEffect(local) = pass.context else {
                    panic!("budget image {image_index} requires a local final draw");
                };
                assert_eq!(pass.textures.len(), BUDGET_DRAWS);
                let versions = (1..BUDGET_FINAL_SAMPLERS).chain([0]);
                for (slot, version) in (0..BUDGET_FINAL_SAMPLERS).zip(versions) {
                    assert!(
                        matches!(
                            pass.textures.get(&slot),
                            Some(PassTexture::LocalTarget { id, .. })
                                if id.scope == local.scope && id.version == version
                        ),
                        "budget image {image_index} final draw must keep local version {version} live"
                    );
                }
            }
            reserved += BUDGET_TARGET_BYTES + geometry_bytes as u64 + uniform_bytes as u64;
        }
    }
    assert!(
        budget.bloom.is_none() && budget.particles.is_empty() && budget.particle_atlases.is_empty()
    );
    assert_eq!(reserved, EXPECTED_RESERVATION);
    assert_eq!(reserved - BUDGET_METADATA_BYTES, SCENE_GPU_PROFILE_BYTES);
    assert!(reserved > SCENE_GPU_PROFILE_BYTES);
    assert!(reserved - BUDGET_TARGET_BYTES < SCENE_GPU_PROFILE_BYTES);
    Ok(Suite { cases, budget })
}

#[test]
fn local_multipass_literals_and_wrong_counterparts_are_frozen() {
    controls::literals().unwrap();
}

#[test]
#[ignore = "Vulkan GPU and WLR_SHADER_WORKER"]
fn public_loader_local_versions_metadata_crop_and_scope_all_pixels() -> Result<(), String> {
    controls::literals()?;
    let worker = controls::worker()?;
    let dir = tempfile::TempDir::new().map_err(|error| error.to_string())?;
    let suite = prepare(dir.path(), &worker)?;
    assert_eq!(suite.cases.len(), 20);
    let gpu = Gpu::new(Gpu::instance(), None).map_err(|error| error.to_string())?;
    let mut captures = 0;
    for prepared in &suite.cases {
        let label = prepared.case.label;
        let mut renderer =
            SceneRenderer::new(&gpu, &prepared.scene, wgpu::TextureFormat::Rgba8Unorm)
                .map_err(|error| format!("{label}: {error}"))?;
        let mut previous: Option<Vec<u8>> = None;
        for time in controls::TIMES {
            let time_ms = time.as_millis();
            let actual = renderer
                .capture(&gpu, prepared.case.extent, time, 0)
                .map_err(|error| format!("{label} at {time_ms} ms: {error}"))?;
            let difference = controls::difference(&actual, &prepared.case.expected);
            let exact_repeat = previous.as_ref().is_none_or(|previous| previous == &actual);
            let uploads = renderer.source_upload_count();
            let expected_uploads = prepared.scene.images.len() as u64;
            let negative_gap = prepared.case.wrong_of.map(|reference| {
                let expected = &suite
                    .cases
                    .iter()
                    .find(|case| case.case.label == reference)
                    .expect("preregistered positive counterpart")
                    .case
                    .expected;
                controls::difference(&actual, expected)
            });
            let animated = renderer.has_animated_images();
            if difference != 0
                || !exact_repeat
                || uploads != Some(expected_uploads)
                || animated
                || negative_gap.is_some_and(|gap| gap <= 1)
            {
                return Err(format!(
                    "{label} at {time_ms} ms: RGBA difference={difference}, exact repeat={exact_repeat}, \
                     source uploads={uploads:?} (expected {expected_uploads}), animated={animated}, \
                     wrong-vs-correct gap={negative_gap:?}"
                ));
            }
            previous = Some(actual);
            captures += 1;
        }
    }
    // Existing public renderer budget boundary; Gpu already exists. This is not
    // a claim that no driver/target allocation has happened before this error.
    match SceneRenderer::new(&gpu, &suite.budget, wgpu::TextureFormat::Rgba8Unorm) {
        Err(RenderError::Input(reason))
            if reason.contains(&format!("{SCENE_GPU_PROFILE_MIB} MiB GPU profile")) =>
        {
            assert!(
                reason.contains(&format!(
                    "requested {EXPECTED_RESERVATION}, limit {SCENE_GPU_PROFILE_BYTES}"
                )),
                "unexpected budget diagnostic: {reason}"
            );
        }
        Err(error) => return Err(format!("wrong resource-budget error: {error}")),
        Ok(_) => return Err("oversized graph unexpectedly admitted".into()),
    }
    assert_eq!(captures, 40);
    Ok(())
}
