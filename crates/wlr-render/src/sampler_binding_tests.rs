//! Private creation-request/owned-handle/bind-entry observation; no policy knob.
#[path = "../../wlr-content/tests/support/local_multipass_sampling.rs"]
pub mod controls;
use super::super::{PreparedPass as DrawPass, SceneRenderer};
use super::*;
use controls::{Case, Family, Mode};
use std::{
    fs,
    os::unix::fs::MetadataExt,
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
    let cases = controls::cases();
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

fn worker_identity(path: &std::path::Path) -> Result<(u64, u64, u64, i64, i64), String> {
    let metadata = fs::metadata(path).map_err(|e| e.to_string())?;
    Ok((
        metadata.dev(),
        metadata.ino(),
        metadata.len(),
        metadata.mtime(),
        metadata.mtime_nsec(),
    ))
}
fn nearest_with_ordinary_asset(fixture: &controls::Fixture) -> Result<(), String> {
    let path = fixture.root.join("materials/source.tex");
    let mut bytes = fs::read(&path).map_err(|e| e.to_string())?;
    if bytes.get(22..26) != Some(2u32.to_le_bytes().as_slice()) {
        return Err("firstparty flags2 parent changed".into());
    }
    let mut ordinary = bytes.clone(); // Separate immutable fixture file, not an engine pixel clone.
    if ordinary.get(55..59) != Some(1u32.to_le_bytes().as_slice()) {
        return Err("firstparty mip count changed".into());
    }
    ordinary[55..59].copy_from_slice(&2u32.to_le_bytes());
    // The two-mip asset exercises a bound sampler at slot 1.
    for value in [4u32, 4, 64] {
        ordinary.extend_from_slice(&value.to_le_bytes());
    }
    ordinary.extend_from_slice(&[31, 47, 63, 255].repeat(16));
    bytes[22..26].copy_from_slice(&3u32.to_le_bytes());
    fs::write(path, bytes).map_err(|e| e.to_string())?;
    controls::write_new(&fixture.root.join("materials/ordinary.tex"), &ordinary)?;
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
) -> (String, Vec<String>) {
    let mut text = String::new();
    let mut errors = Vec::new();
    if renderer.images.len() != 1 || scene.images.len() != 1 {
        return (
            "one image required by fixed proof".into(),
            vec!["image inventory mismatch".into()],
        );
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
            text.push_str(&format!("draw{effect_index} slot{} version{:?} kind{} sampler_binding{} texture_binding{} extent{:?} mips{} view_request_base0_count_all_texture_levels\nrequest={:#?}\ncreation_handle={:?}\nbound_handle={:?}\nsame_creation_owned_bound_handle={same_handle} same_actual_texture_view={same_texture} fixed_descriptor={request_ok} fixed_kind={kind_ok} fixed_bindings={bindings_ok}\n",bound.slot,bound.version,bound.kind,bound.binding,bound.texture.binding,bound.texture.extent,bound.texture.mips,created.request,created.sampler,bound.sampler));
            text.push_str(&format!(
                "actual_bound_texture_view={:?}\nexpected_version_texture_view={:?}\n",
                bound.texture.view,
                target.map(|target| &target.view)
            ));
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
    (text, errors)
}

#[test]
#[ignore = "Root/ENV GPU appointment only; exact trusted WLR_SHADER_WORKER held path, fresh WLR_MULTIPASS_SAMPLING_OUT, external120s/sampled2GiB;7captures/22worker requests; no author execution"]
fn actual_creation_request_owned_sampler_and_exact_texture_slot_bindings() -> Result<(), String> {
    let (worker, root) = controls::environment()?;
    controls::directory(&root)?;
    let start = Instant::now();
    let preparation_deadline = start + Duration::from_secs(90);
    let deadline = controls::deadline().min(start + Duration::from_secs(100));
    let identity = worker_identity(&worker)?;
    controls::write_new(&root.join("worker-binding.txt"),format!("path={worker:?}\nidentity={identity:?}\nexternal_ENV_SHA_ELF_binding_required=true\npath_executed_verbatim_no_PATH_or_sibling_search\n").as_bytes())?;
    let mut prepared = Vec::new();
    let mut cases = controls::cases()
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
        controls::check(preparation_deadline)?;
        let label = if nearest {
            "nearest-local1-plus-ordinary-asset1".into()
        } else {
            case.label()
        };
        let fixture = controls::Fixture::at(root.join(label), case)?;
        if nearest {
            nearest_with_ordinary_asset(&fixture)?;
        }
        controls::write_new(
            &fixture.root.join("expected-before-load.rgba"),
            &case.expected(),
        )?;
        if worker_identity(&worker)? != identity {
            return Err("trusted worker changed before load".into());
        }
        let scene = match fixture.load(
            &wlr_shader_worker::ShaderWorkerLauncher::new(&worker),
            preparation_deadline,
        ) {
            Ok(scene) => scene,
            Err(error) => {
                controls::write_new(
                    &fixture.root.join("first-load-failure.txt"),
                    error.to_string().as_bytes(),
                )?;
                return Err(error.to_string());
            }
        };
        if worker_identity(&worker)? != identity {
            return Err("trusted worker changed during load".into());
        }
        if !nearest {
            let plan = controls::verify_scene(case, &scene);
            controls::write_new(
                &fixture.root.join("public-loaded-plan.txt"),
                plan.as_bytes(),
            )?;
        }
        prepared.push((fixture, scene, nearest));
    }
    let gpu = match Gpu::new(Gpu::instance(), None) {
        Ok(gpu) => gpu,
        Err(error) => {
            controls::write_new(
                &root.join("first-driver-init-failure.txt"),
                error.to_string().as_bytes(),
            )?;
            return Err(error.to_string());
        }
    };
    controls::write_new(&root.join("adapter-before-captures.txt"),format!("adapter={:#?}\ndownlevel={:#?}\nactual_creation_request_observation_NOT_driver_introspection\n",gpu.adapter.get_info(),gpu.adapter.get_downlevel_capabilities()).as_bytes())?;
    for (fixture, scene, nearest) in prepared {
        controls::check(deadline)?;
        let mut renderer = match SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm) {
            Ok(renderer) => renderer,
            Err(error) => {
                controls::write_new(
                    &fixture.root.join("first-driver-prepare-failure.txt"),
                    error.to_string().as_bytes(),
                )?;
                return Err(error.to_string());
            }
        };
        let (trace, errors) = audit(&renderer, &scene, fixture.case, nearest);
        controls::write_new(
            &fixture.root.join("actual-created-owned-bound-samplers.txt"),
            trace.as_bytes(),
        )?;
        if !errors.is_empty() {
            controls::write_new(
                &fixture.root.join("first-binding-failure.txt"),
                errors.join("\n").as_bytes(),
            )?;
            return Err(errors[0].clone());
        }
        let case = fixture.case;
        let actual = match renderer.capture(&gpu, [case.output_side(); 2], Duration::ZERO, 0) {
            Ok(actual) => actual,
            Err(error) => {
                controls::write_new(
                    &fixture.root.join("first-capture-failure.txt"),
                    error.to_string().as_bytes(),
                )?;
                return Err(error.to_string());
            }
        };
        controls::write_new(&fixture.root.join("actual.rgba"), &actual)?;
        let difference = controls::difference(&actual, &case.expected());
        let alpha = actual.as_chunks::<4>().0.iter().all(|p| p[3] == 255);
        let controlled = case.mode != Mode::Local8;
        let bound = if case.mode == Mode::Producer { 0 } else { 1 };
        controls::write_new(&fixture.root.join("metrics.txt"),format!("nearest_case={nearest}\ncontrolled={controlled}\nmax_difference={difference}\nbound={bound}\nalpha255={alpha}\nsource_upload_count={:?}\nlocal8_quality_gate=NONE\n",renderer.source_upload_count()).as_bytes())?;
        if !alpha
            || renderer.source_upload_count() != Some(if nearest { 3 } else { 1 })
            || actual.len() != case.expected().len()
            || controlled && difference > bound
        {
            return Err("fixed pixel control failed after saving actual/metrics".into());
        }
    }
    controls::write_new(&root.join("complete.txt"),b"Seven same-device captures; exact sampler creation requests linked to the same owned/bound sampler and actual texture slot/version/view. Nearest1/ordinary1/local8 distinguished. No driver sampler introspection or vendor eight-tap quality claim.\n")
}
