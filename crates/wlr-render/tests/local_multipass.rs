//! Fixed all-pixel public-loader graph proof. Exact synthetic bytes, not real blur/shine parity.
#![cfg(target_os = "linux")]
#[path = "../../wlr-content/tests/support/local_multipass.rs"]
pub mod controls;
use std::{
    path::PathBuf,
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
    directory: PathBuf,
}
struct Suite {
    root: PathBuf,
    cases: Vec<Prepared>,
    budget: Scene,
    deadline: Instant,
}
fn plan(scene: &Scene) -> String {
    let mut text = String::new();
    for (image_index, image) in scene.images.iter().enumerate() {
        text.push_str(&format!("image{image_index} size={:?}\n", image.size));
        for (draw_index, effect) in image.effects.iter().enumerate() {
            let ImageEffect::AuthoredPass(pass) = effect else {
                continue;
            };
            text.push_str(&format!(
                "draw{draw_index} context={:?} output={:?} copy={:?} closure={:?}\n",
                pass.context,
                pass.output_extent,
                pass.source_copy
                    .as_ref()
                    .map(|copy| (&copy.info.storage, &copy.info.logical)),
                pass.pipeline.closure
            ));
            for (slot, texture) in &pass.textures {
                match texture {
                    PassTexture::SceneSnapshot(read) => text.push_str(&format!("slot{slot} sceneSnapshot={read:?}\n")),
                    PassTexture::LayerOutput(read) => text.push_str(&format!("slot{slot} layerOutput={read:?}\n")),
                    PassTexture::LocalTarget {
                        id,
                        extent,
                        sampling,
                        anisotropy,
                    } => text.push_str(&format!(
                        "slot{slot} local={id:?} extent={extent:?} sampling={sampling:?} anisotropy={anisotropy}\n"
                    )),
                    PassTexture::LocalHistory { id, extent, sampling, anisotropy } => text.push_str(&format!("slot{slot} history={id:?} extent={extent:?} sampling={sampling:?} anisotropy={anisotropy}\n")),
                    PassTexture::CurrentImage(sampling) => {
                        text.push_str(&format!("slot{slot} legacyCurrent sampling={sampling:?}\n"))
                    }
                    asset @ (PassTexture::Asset(_) | PassTexture::SharedAsset(_)) => {
                        let texture = asset.asset_texture().expect("matched TEX asset");
                        text.push_str(&format!("slot{slot} asset={:?}\n", texture.info))
                    }
                    PassTexture::Raw(source) => {
                        text.push_str(&format!("slot{slot} raw={:?}\n", source.extent()))
                    }
                }
            }
        }
    }
    text
}
fn prepare() -> Result<Suite, String> {
    controls::literals()?;
    let root = PathBuf::from(
        std::env::var_os("WLR_LOCAL_MULTIPASS_OUT")
            .ok_or("WLR_LOCAL_MULTIPASS_OUT new absolute evidence directory required")?,
    );
    if !root.is_absolute() {
        return Err("evidence path must be absolute".into());
    }
    controls::directory(&root)?;
    let deadline = Instant::now() + Duration::from_secs(100);
    controls::write_new(&root.join("oracle-pin.txt"),format!("{}\nobservation=public Scene final RGBA8 capture; opaque full-viewport pixels equal final graph target\ncore_bound_allRGBA_LSB=0\nlinear8_actual_not_covered=true\nfixed_cases=20 fixed_captures=40 times_active_ms=0,375\n",controls::ORACLE_PIN).as_bytes())?;
    // Every expected file is written before the FIRST candidate loader or GPU call.
    let mut inputs = Vec::new();
    for kind in controls::KINDS {
        let case = controls::Case::new(kind);
        let fixture = controls::Fixture::at(root.join(case.label), &case)?;
        controls::write_new(&fixture.root().join("expected.rgba"), &case.expected)?;
        controls::write_new(
            &fixture.root().join("expected.sha256"),
            format!("{}\n", case.expected_sha256()).as_bytes(),
        )?;
        inputs.push((case, fixture));
    }
    let worker = controls::worker()?;
    let mut cases = Vec::new();
    for (case, fixture) in inputs {
        controls::check(deadline)?;
        let result = fixture.load(
            &wlr_shader_worker::ShaderWorkerLauncher::new(&worker),
            deadline,
        );
        let directory = fixture.preserve(); // Retain first-party inputs even on the first failure.
        let scene = match result {
            Ok(scene) => scene,
            Err(error) => {
                controls::write_new(
                    &directory.join("load-error.txt"),
                    error.to_string().as_bytes(),
                )?;
                return Err(error.to_string());
            }
        };
        controls::write_new(
            &directory.join("prepared-plan.txt"),
            plan(&scene).as_bytes(),
        )?;
        cases.push(Prepared {
            case,
            scene,
            directory,
        });
    }
    // A zero-sampler base avoids allocating large CPU images. The image chains
    // fill the GPU profile with RGBA8 outputs before geometry and uniforms.
    let budget_case = controls::Case::new(controls::Kind::PQ);
    let fixture = controls::Fixture::at(root.join("budget"), &budget_case)?;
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
    let result = fixture.load(
        &wlr_shader_worker::ShaderWorkerLauncher::new(&worker),
        deadline,
    );
    let directory = fixture.preserve();
    let budget = match result {
        Ok(scene) => scene,
        Err(error) => {
            controls::write_new(
                &directory.join("load-error.txt"),
                error.to_string().as_bytes(),
            )?;
            return Err(error.to_string());
        }
    };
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
    controls::write_new(
        &directory.join("reservation.txt"),
        format!(
            "side={BUDGET_SIDE} images={BUDGET_IMAGES} effect_draws_per_image={BUDGET_DRAWS} \
             rgba_outputs_per_image={BUDGET_OUTPUTS} output_bytes_per_image={BUDGET_IMAGE_OUTPUT_BYTES} \
             metadata_bytes_per_image={BUDGET_IMAGE_METADATA_BYTES} \
             output_bytes={BUDGET_OUTPUT_BYTES} metadata_bytes={BUDGET_METADATA_BYTES} \
             expected_bytes={EXPECTED_RESERVATION} actual_descriptor_bytes={reserved} \
             limit_bytes={SCENE_GPU_PROFILE_BYTES} gpu_allocations=NOT_RUN\n"
        )
        .as_bytes(),
    )?;
    controls::write_new(
        &directory.join("prepared-plan.txt"),
        plan(&budget).as_bytes(),
    )?;
    Ok(Suite {
        root,
        cases,
        budget,
        deadline,
    })
}

#[test]
fn local_multipass_literals_and_wrong_counterparts_are_frozen() {
    controls::literals().unwrap();
}

#[test]
#[ignore = "CPU-only: explicit WLR_SHADER_WORKER and fresh WLR_LOCAL_MULTIPASS_OUT required; no GPU"]
fn freeze_local_multipass_literals_and_prepare_public_scenes_cpu_only() -> Result<(), String> {
    let suite = prepare()?;
    controls::check(suite.deadline)?;
    controls::write_new(&suite.root.join("cpu-only.txt"),b"20 literal scenes and budget Scene loaded before GPU. GPU NOT_RUN; no formula/corpus rendering proof.\n")?;
    assert_eq!(suite.cases.len(), 20);
    Ok(())
}

#[test]
#[ignore = "Root/ENV explicit GPU appointment: fresh roles/worker, external120s wall+bounded cleanup+sampled2GiB guard; no desktop"]
fn public_loader_local_versions_metadata_crop_and_scope_all_pixels() -> Result<(), String> {
    let suite = prepare()?;
    controls::check(suite.deadline)?;
    let gpu = match Gpu::new(Gpu::instance(), None) {
        Ok(gpu) => gpu,
        Err(error) => {
            controls::write_new(
                &suite.root.join("driver-error.txt"),
                error.to_string().as_bytes(),
            )?;
            return Err(error.to_string());
        }
    };
    controls::write_new(
        &suite.root.join("adapter.txt"),
        format!("{:#?}\n", gpu.adapter.get_info()).as_bytes(),
    )?;
    let mut captures = 0;
    for prepared in &suite.cases {
        controls::check(suite.deadline)?;
        let mut renderer =
            match SceneRenderer::new(&gpu, &prepared.scene, wgpu::TextureFormat::Rgba8Unorm) {
                Ok(renderer) => renderer,
                Err(error) => {
                    controls::write_new(
                        &prepared.directory.join("driver-prepare-error.txt"),
                        error.to_string().as_bytes(),
                    )?;
                    return Err(error.to_string());
                }
            };
        let mut previous: Option<Vec<u8>> = None;
        for time in controls::TIMES {
            controls::check(suite.deadline)?;
            let actual = match renderer.capture(&gpu, prepared.case.extent, time, 0) {
                Ok(actual) => actual,
                Err(error) => {
                    controls::write_new(
                        &prepared
                            .directory
                            .join(format!("driver-error-{}.txt", time.as_millis())),
                        error.to_string().as_bytes(),
                    )?;
                    return Err(error.to_string());
                }
            };
            controls::write_new(
                &prepared
                    .directory
                    .join(format!("capture-{}.rgba", time.as_millis())),
                &actual,
            )?;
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
            controls::write_new(&prepared.directory.join(format!("metrics-{}.txt",time.as_millis())),format!("observation=public-final-RGBA8,target-equivalent-opaque\nmax_allRGBA_LSB={difference} bound=0\nstatic_repeat_exact={exact_repeat}\nactual_source_uploads={uploads:?} expected={expected_uploads}\nwrong_vs_correct_gap={negative_gap:?} required_gt1=true\nactive_ms={} animated={}\n",time.as_millis(),renderer.has_animated_images()).as_bytes())?;
            if difference != 0
                || !exact_repeat
                || uploads != Some(expected_uploads)
                || renderer.has_animated_images()
                || negative_gap.is_some_and(|gap| gap <= 1)
            {
                return Err(format!(
                    "{} literal admission failed; capture retained",
                    prepared.case.label
                ));
            }
            previous = Some(actual);
            captures += 1;
        }
    }
    // Existing public renderer budget boundary; Gpu already exists. This is not
    // a claim that no driver/target allocation has happened before this error.
    controls::check(suite.deadline)?;
    match SceneRenderer::new(&gpu, &suite.budget, wgpu::TextureFormat::Rgba8Unorm) {
        Err(RenderError::Input(reason))
            if reason.contains(&format!("{SCENE_GPU_PROFILE_MIB} MiB GPU profile")) =>
        {
            controls::write_new(&suite.root.join("budget-error.txt"), reason.as_bytes())?;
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
    controls::write_new(&suite.root.join("complete.txt"),b"40 captures matched preregistered exact synthetic literals; no actual blur/shine parity claim.\n")?;
    Ok(())
}
