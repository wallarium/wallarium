//! Private creation-request/owned-handle/bind-entry observation; no policy knob.
#[allow(
    dead_code,
    reason = "shared support module: this unit test uses its fixtures, the integration tests use its environment and deadline helpers"
)]
#[path = "../../wlr-content/tests/support/local_multipass_sampling.rs"]
mod sampling;
use super::super::{PreparedPass as DrawPass, SceneRenderer};
use super::*;
use sampling::{Case, Family, Mode};
use std::{
    fs,
    time::{Duration, Instant},
};

#[test]
fn actual_local_capability_admission_refuses_missing_bit_but_nearest_needs_none() {
    let mut image = super::tests::local_image();
    local_targets::validate(&image).unwrap();
    let yes = wgpu::DownlevelFlags::all();
    let no = yes & !wgpu::DownlevelFlags::ANISOTROPIC_FILTERING;
    assert!(local_targets::capabilities_for_flags(&image, yes).is_ok());
    let error = local_targets::capabilities_for_flags(&image, no)
        .unwrap_err()
        .to_string();
    assert!(error.contains("local effect2 draw0 output") && error.contains("no silent downgrade"));
    let nearest = TextureSampling {
        address: TextureAddress::ClampToEdge,
        mag: TextureFilter::Nearest,
        min: TextureFilter::Nearest,
        mip: TextureFilter::Nearest,
    };
    let ImageSource::TextureWithInfo { copy, .. } = &mut image.source else {
        unreachable!()
    };
    copy.info.flags = 3;
    copy.info.sampling = nearest;
    for effect in &mut image.effects {
        let ImageEffect::AuthoredPass(pass) = effect else {
            unreachable!()
        };
        let PassContext::LocalEffect(local) = &mut pass.context else {
            unreachable!()
        };
        local.output_sampling = nearest;
        for resource in pass.textures.values_mut() {
            if let PassTexture::LocalTarget {
                sampling,
                anisotropy,
                ..
            } = resource
            {
                *sampling = nearest;
                *anisotropy = 1;
            }
        }
    }
    local_targets::validate(&image).unwrap();
    assert!(local_targets::capabilities_for_flags(&image, wgpu::DownlevelFlags::empty()).is_ok());
}
#[test]
fn fixed_sampler_binding_inventory_and_request_negatives() {
    let cases = sampling::cases();
    assert_eq!(cases.len(), 6);
    assert_eq!(
        cases
            .iter()
            .map(|case| case.output_side() * case.output_side())
            .sum::<u32>()
            + 64,
        4264
    );
    let linear = TextureSampling {
        address: TextureAddress::ClampToEdge,
        mag: TextureFilter::Linear,
        min: TextureFilter::Linear,
        mip: TextureFilter::Linear,
    };
    let local = local_targets::sampler_descriptor(linear, 8).unwrap();
    assert!(descriptor_matches(&local, false, 8));
    assert!(!descriptor_matches(&local, false, 1));
    assert!(!descriptor_matches(&local, true, 1));
    let ordinary = sampler_descriptor(linear);
    assert!(descriptor_matches(&ordinary, false, 1));
    assert!(!descriptor_matches(&ordinary, false, 8));
}

fn nearest_with_ordinary_asset(fixture: &sampling::Fixture) -> Result<(), String> {
    let path = fixture.root.join("materials/source.tex");
    let mut bytes = fs::read(&path).map_err(|e| e.to_string())?;
    if bytes.get(22..26) != Some(2u32.to_le_bytes().as_slice()) {
        return Err("firstparty flags2 parent changed".into());
    }
    let mut ordinary = bytes.clone(); // Separate immutable fixture file, not an engine pixel clone.
    if ordinary.get(59..63) != Some(1u32.to_le_bytes().as_slice()) {
        return Err("firstparty mip count changed".into());
    }
    ordinary[59..63].copy_from_slice(&2u32.to_le_bytes());
    // The two-mip asset exercises a bound sampler at slot 1.
    for value in [4u32, 4, 64] {
        ordinary.extend_from_slice(&value.to_le_bytes());
    }
    ordinary.extend_from_slice(&[31, 47, 63, 255].repeat(16));
    bytes[22..26].copy_from_slice(&3u32.to_le_bytes());
    fs::write(path, bytes).map_err(|e| e.to_string())?;
    fs::write(fixture.root.join("materials/ordinary.tex"), &ordinary).map_err(|e| e.to_string())?;
    fs::write(
        fixture.root.join("materials/copy.json"),
        br#"{"passes":[{"shader":"copy","blending":"normal","textures":[null,"ordinary"]}]}"#,
    )
    .map_err(|e| e.to_string())?;
    fs::write(fixture.root.join("shaders/copy.frag"),b"uniform sampler2D g_Texture0;uniform sampler2D g_Texture1;varying vec2 probe_uv;void main(){gl_FragColor=0.5*texSample2D(g_Texture0,probe_uv)+0.5*texSample2D(g_Texture1,probe_uv);}").map_err(|e|e.to_string())?;
    Ok(())
}
fn descriptor_matches(
    request: &wgpu::SamplerDescriptor<'_>,
    nearest: bool,
    anisotropy: u16,
) -> bool {
    let filter = if nearest {
        wgpu::FilterMode::Nearest
    } else {
        wgpu::FilterMode::Linear
    };
    let mip = if nearest {
        wgpu::MipmapFilterMode::Nearest
    } else {
        wgpu::MipmapFilterMode::Linear
    };
    request.address_mode_u == wgpu::AddressMode::ClampToEdge
        && request.address_mode_v == wgpu::AddressMode::ClampToEdge
        && request.address_mode_w == wgpu::AddressMode::ClampToEdge
        && request.mag_filter == filter
        && request.min_filter == filter
        && request.mipmap_filter == mip
        && request.lod_min_clamp == 0.
        && request.lod_max_clamp == 32.
        && request.compare.is_none()
        && request.border_color.is_none()
        && request.anisotropy_clamp == anisotropy
}
fn audit(
    renderer: &SceneRenderer,
    scene: &wlr_content::Scene,
    case: Case,
    nearest_case: bool,
) -> Vec<String> {
    let mut errors = Vec::new();
    if renderer.images.len() != 1 || scene.images.len() != 1 {
        return vec!["image inventory mismatch".into()];
    }
    let mut versions = BTreeMap::new();
    let mut current = 0;
    let mut effect_index = 0;
    for prepared in &renderer.images[0].passes {
        let DrawPass::Authored(prepared) = prepared else {
            errors.push("unexpected native draw in fixed audit fixture".into());
            continue;
        };
        if prepared.bound_sampler_requests.is_empty() {
            current = prepared.output;
            continue;
        } // trusted initial copy
        let Some(ImageEffect::AuthoredPass(plan)) = scene.images[0].effects.get(effect_index)
        else {
            errors.push("prepared draw missing its content plan".into());
            continue;
        };
        if let PassContext::LocalEffect(local) = plan.context
            && local.draw == 0
        {
            versions.insert(
                LocalTargetId {
                    scope: local.scope,
                    version: 0,
                },
                current,
            );
        }
        if prepared.bound_sampler_requests.len() != if nearest_case { 2 } else { 1 }
            || prepared.sampler_creation_requests.len() != if nearest_case { 2 } else { 1 }
        {
            errors.push("fixed active sampler inventory mismatch".into());
        }
        for bound in &prepared.bound_sampler_requests {
            let Some(created) = prepared.sampler_creation_requests.get(&bound.slot) else {
                errors.push("missing actual creation request".into());
                continue;
            };
            let expected_version = if bound.slot == 1 {
                None
            } else {
                match (case.mode, effect_index) {
                    (Mode::Linear1, 0) => None,
                    (Mode::Linear1, 1) => Some(LocalTargetId {
                        scope: 1,
                        version: 0,
                    }),
                    (Mode::Local8, 1) => Some(LocalTargetId {
                        scope: 0,
                        version: 1,
                    }),
                    _ => Some(LocalTargetId {
                        scope: 0,
                        version: 0,
                    }),
                }
            };
            let expected_nearest = nearest_case && bound.slot == 0;
            let expected_anisotropy =
                if case.mode == Mode::Local8 && effect_index == 1 && bound.slot == 0 {
                    8
                } else {
                    1
                };
            let expected_label = if expected_version.is_some() {
                "local-version-exact-sampler"
            } else {
                "authored-exact-resource-sampling"
            };
            let request_ok =
                descriptor_matches(&created.request, expected_nearest, expected_anisotropy);
            let same_handle = created.sampler == bound.sampler
                && prepared._samplers.get(&bound.slot) == Some(&bound.sampler);
            let target = match bound.kind {
                "local" => bound
                    .version
                    .and_then(|id| versions.get(&id))
                    .map(|&index| &renderer.targets[index]),
                "current" => Some(&renderer.targets[current]),
                "asset" | "raw" => prepared._textures.get(&bound.slot),
                _ => None,
            };
            let same_texture = target.is_some_and(|target| {
                target.view == bound.texture.view
                    && [target.texture.width(), target.texture.height()] == bound.texture.extent
                    && target.texture.mip_level_count() == bound.texture.mips
            });
            let expected_kind = if bound.slot == 1 {
                "asset"
            } else if expected_version.is_some() {
                "local"
            } else {
                "current"
            };
            let kind_ok = bound.kind == expected_kind
                && bound.version == expected_version
                && (bound.slot == 0 || nearest_case && bound.slot == 1);
            let bindings_ok = bound.binding == 3 + 2 * bound.slot
                && bound.texture.binding == 2 + 2 * bound.slot
                && bound.texture.mips == if bound.kind == "asset" { 2 } else { 1 };
            if !request_ok
                || !same_handle
                || !same_texture
                || !kind_ok
                || !bindings_ok
                || created.request.label != Some(expected_label)
            {
                errors.push(format!(
                    "draw{effect_index} slot{} request/handle/version/binding mismatch",
                    bound.slot
                ));
            }
        }
        if let PassContext::LocalEffect(local) = plan.context {
            versions.insert(local.output().unwrap(), prepared.output);
        }
        current = prepared.output;
        effect_index += 1;
    }
    if effect_index != scene.images[0].effects.len() {
        errors.push("prepared/content draw inventory mismatch".into());
    }
    errors
}

#[test]
#[ignore = "Vulkan GPU and WLR_SHADER_WORKER"]
fn actual_creation_request_owned_sampler_and_exact_texture_slot_bindings() -> Result<(), String> {
    let worker = crate::scene_snapshot_tests::controls::worker()?;
    let dir = tempfile::TempDir::new().map_err(|e| e.to_string())?;
    let mut prepared = Vec::new();
    let mut cases = sampling::cases()
        .into_iter()
        .map(|case| (case, false))
        .collect::<Vec<_>>();
    cases.push((
        Case {
            family: Family::L,
            mode: Mode::Producer,
        },
        true,
    ));
    for (case, nearest) in cases {
        let label = if nearest {
            "nearest-local1-plus-ordinary-asset1".into()
        } else {
            case.label()
        };
        let fixture = sampling::Fixture::at(dir.path().join(label), case)?;
        if nearest {
            nearest_with_ordinary_asset(&fixture)?;
        }
        let scene = fixture
            .load(
                &wlr_shader_worker::ShaderWorkerLauncher::new(&worker),
                Instant::now() + Duration::from_secs(90),
            )
            .map_err(|error| error.to_string())?;
        if !nearest {
            // The helper asserts the loaded pass graph and sampler metadata.
            sampling::verify_scene(case, &scene);
        }
        prepared.push((fixture, scene, nearest));
    }
    let gpu = Gpu::new(Gpu::instance(), None).map_err(|error| error.to_string())?;
    for (fixture, scene, nearest) in prepared {
        let case = fixture.case;
        let mut renderer = SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm)
            .map_err(|error| error.to_string())?;
        let errors = audit(&renderer, &scene, case, nearest);
        if !errors.is_empty() {
            return Err(format!(
                "{} (nearest={nearest}): {}",
                case.label(),
                errors.join("\n")
            ));
        }
        let actual = renderer
            .capture(&gpu, [case.output_side(); 2], Duration::ZERO, 0)
            .map_err(|error| error.to_string())?;
        let expected = case.expected();
        let difference = sampling::difference(&actual, &expected);
        let alpha = actual.as_chunks::<4>().0.iter().all(|p| p[3] == 255);
        let controlled = case.mode != Mode::Local8;
        let bound = if case.mode == Mode::Producer { 0 } else { 1 };
        let uploads = renderer.source_upload_count();
        if !alpha
            || uploads != Some(if nearest { 3 } else { 1 })
            || actual.len() != expected.len()
            || controlled && difference > bound
        {
            return Err(format!(
                "{} (nearest={nearest}): pixel control failed: max diff={difference}, bound={bound}, alpha255={alpha}, uploads={uploads:?}, byte lengths={}/{}",
                case.label(),
                actual.len(),
                expected.len()
            ));
        }
    }
    Ok(())
}
