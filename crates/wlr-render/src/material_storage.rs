//! One immutable preparation plan for actual upload format and exact byte charge.
use crate::{RenderError, authored};
use std::collections::{BTreeMap, BTreeSet};
use wlr_content::{AuthoredPass, ImageEffect, PassTexture, SceneImage};
#[cfg(test)]
use wlr_content::{ImageSource, Scene};

// A resized canvas rebuilds these passes at new addresses. Keep the scene's
// format decisions by effect index and slot, including shared-owner vetoes.
pub(super) type EffectRedSlots = BTreeSet<(usize, u32)>;

fn effect_passes(image: &SceneImage) -> impl Iterator<Item = (usize, &AuthoredPass)> {
    image
        .effects
        .iter()
        .enumerate()
        .filter_map(|(index, effect)| match effect {
            ImageEffect::AuthoredPass(pass) => Some((index, pass.as_ref())),
            _ => None,
        })
}

struct Use {
    pass: usize,
    slot: u32,
    owner: Option<usize>,
    safe: bool,
    savings: u64,
}
#[derive(Default)]
pub(super) struct Plan {
    bc: bool,
    red: BTreeSet<(usize, u32)>,
    saved: BTreeMap<usize, u64>,
}
impl Plan {
    #[cfg(test)]
    pub fn new(scene: &Scene, bc: bool) -> Result<Self, RenderError> {
        Self::for_images(&scene.images, bc)
    }

    pub fn for_images(images: &[SceneImage], bc: bool) -> Result<Self, RenderError> {
        let passes = images
            .iter()
            .flat_map(crate::image_authored_passes)
            .map(|pass| (None, pass));
        Self::build(passes, bc, None)
    }

    pub fn for_canvas(
        image: &SceneImage,
        bc: bool,
        original: &EffectRedSlots,
    ) -> Result<Self, RenderError> {
        let passes = effect_passes(image).map(|(effect, pass)| (Some(effect), pass));
        Self::build(passes, bc, Some(original))
    }

    pub fn effect_red_slots(&self, image: &SceneImage) -> EffectRedSlots {
        effect_passes(image)
            .flat_map(|(effect, pass)| {
                pass.textures
                    .keys()
                    .copied()
                    .filter(move |&slot| self.red(pass, slot))
                    .map(move |slot| (effect, slot))
            })
            .collect()
    }

    fn build<'a>(
        passes: impl Iterator<Item = (Option<usize>, &'a AuthoredPass)>,
        bc: bool,
        original: Option<&EffectRedSlots>,
    ) -> Result<Self, RenderError> {
        let mut uses = Vec::new();
        for (effect, pass) in passes {
            let bindings = wlr_content::shader::compiler::red_only_texture_bindings(&pass.program);
            for (&slot, resource) in &pass.textures {
                let Some(texture) = resource.asset_texture() else {
                    continue;
                };
                let bytes = authored::material_bytes(texture, bc)?;
                let extent = texture.info.storage;
                if authored::upload_texels(texture.texels, extent, true, bc)
                    == authored::upload_texels(texture.texels, extent, false, bc)
                {
                    continue;
                }
                let safe = original.is_none_or(|slots| {
                    effect.is_some_and(|effect| slots.contains(&(effect, slot)))
                }) && pass
                    .pipeline
                    .samplers
                    .iter()
                    .find(|sampler| sampler.slot == slot)
                    .is_some_and(|sampler| bindings.contains(&sampler.texture_binding));
                let owner = matches!(resource, PassTexture::SharedAsset(_))
                    .then_some(std::ptr::from_ref(texture) as usize);
                let savings = if safe {
                    bytes - authored::material_upload_bytes(texture, true, bc)?
                } else {
                    0
                };
                uses.push(Use {
                    pass: std::ptr::from_ref(pass) as usize,
                    slot,
                    owner,
                    safe,
                    savings,
                });
            }
        }
        Self::from_uses(uses, bc)
    }
    fn from_uses(uses: Vec<Use>, bc: bool) -> Result<Self, RenderError> {
        let mut shared = BTreeMap::new();
        for usage in &uses {
            if let Some(owner) = usage.owner {
                *shared.entry(owner).or_insert(true) &= usage.safe;
            }
        }
        let mut plan = Self {
            bc,
            ..Self::default()
        };
        for Use {
            pass,
            slot,
            owner,
            safe,
            savings,
        } in uses
        {
            if safe && owner.is_none_or(|owner| shared[&owner]) {
                plan.red.insert((pass, slot));
                let saved = plan.saved.entry(pass).or_insert(0u64);
                *saved = saved
                    .checked_add(savings)
                    .ok_or_else(|| RenderError::Input("material storage saving overflow".into()))?;
            }
        }
        Ok(plan)
    }
    pub fn bc_textures(&self) -> bool {
        self.bc
    }
    pub fn red(&self, pass: &AuthoredPass, slot: u32) -> bool {
        self.red
            .contains(&(std::ptr::from_ref(pass) as usize, slot))
    }
    pub fn saved(&self, pass: &AuthoredPass) -> u64 {
        self.saved
            .get(&(std::ptr::from_ref(pass) as usize))
            .copied()
            .unwrap_or(0)
    }
    pub fn reserve(&self, pass: &AuthoredPass) -> Result<u64, RenderError> {
        authored::reserve(pass, self.bc)?
            .checked_sub(self.saved(pass))
            .ok_or_else(|| RenderError::Input("material storage reservation underflow".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn one_unsafe_shared_owner_use_preserves_rgba_for_every_binding() {
        let make = |pass, owner, safe| Use {
            pass,
            slot: 1,
            owner: Some(owner),
            safe,
            savings: 126,
        };
        let plan = Plan::from_uses(
            vec![
                make(1, 42, true),
                make(2, 42, false),
                make(3, 43, true),
                make(4, 43, true),
            ],
            false,
        )
        .unwrap();
        assert!(!plan.red.contains(&(1, 1)));
        assert!(!plan.red.contains(&(2, 1)));
        assert_eq!(plan.saved.get(&3), Some(&126));
        assert_eq!(plan.saved.get(&4), Some(&126));
        assert_eq!(plan.red.len(), 2);
    }

    /// Diagnostic only: central driver pins inputs/ledger/worker before and after.
    /// No GPU, allocator copy, shader source dump or project path is emitted.
    #[test]
    #[ignore = "central CPU-only appointment: private inputs, matched worker and historical ledger pins"]
    fn actual_resolved_physical_storage_coverage() {
        use serde_json::json;
        use std::{
            fs,
            io::Write,
            path::PathBuf,
            time::{Duration, Instant},
        };
        fn path(name: &str) -> PathBuf {
            let path = PathBuf::from(std::env::var_os(name).expect(name));
            assert!(path.is_absolute(), "{name} must be absolute");
            path
        }
        fn pin(name: &str) -> String {
            let value = std::env::var(name).expect(name);
            assert!(
                value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit()),
                "{name}"
            );
            value
        }
        // A bounded diagnostic content identity, NOT a security/cryptographic pin.
        // The driver SHA256-pins the matched worker, source and complete JSON.
        fn wgsl_fnv1a64(source: &str) -> String {
            assert!(source.len() <= 8 * 1024 * 1024);
            let mut hash = 0xcbf29ce484222325u64;
            for byte in source.bytes() {
                hash = (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3);
            }
            format!("{hash:016x}")
        }
        let project = path("WLR_PHYSICAL_PROJECT");
        let assets = path("WLR_PHYSICAL_ASSETS");
        let worker = path("WLR_SHADER_WORKER");
        assert!(fs::symlink_metadata(&worker).unwrap().file_type().is_file());
        let output = path("WLR_PHYSICAL_COVERAGE_OUTPUT");
        let fingerprint = pin("WLR_PHYSICAL_INPUT_FINGERPRINT");
        let ledger_pin = pin("WLR_PHYSICAL_LEDGER_SHA256");
        let ledger_path = path("WLR_PHYSICAL_LEDGER");
        assert!(
            fs::symlink_metadata(&ledger_path)
                .unwrap()
                .file_type()
                .is_file()
        );
        assert!(fs::metadata(&ledger_path).unwrap().len() <= 64 * 1024);
        let ledger = fs::read_to_string(ledger_path).unwrap();
        assert!(ledger.contains("requested 600050100, limit 536870912"));
        assert!(ledger.contains("source_copy_mip0: 113092824"));
        assert!(ledger.contains("non-copy uploads 216514580"));
        // Historical base only, explicitly bound by the central driver's SHA256.
        // Do not duplicate SceneRenderer's full reservation algorithm here.
        let historical_retained = 600_050_100u64;
        let resolved = wlr_content::resolve_project(&project, &BTreeMap::new()).unwrap();
        let options = wlr_content::SceneLoadOptions {
            shader_host: &wlr_shader_worker::ShaderWorkerLauncher::new(&worker),
            deadline: Instant::now() + Duration::from_secs(30),
            cancel: &(|| false),
        };
        let scene = wlr_content::load_scene_from_resolved_with_budget(
            &resolved,
            Some(&assets),
            wlr_content::SceneCpuBudget::from_mib(512).unwrap(),
            Some(&options),
        )
        .unwrap();
        assert_eq!(
            [scene.width, scene.height],
            [5120, 2160],
            "historical ledger scope"
        );
        assert_eq!([scene.images.len(), scene.particles.len()], [17, 7]);
        // The projection uses the historical RGBA refusal ledger as its baseline.
        let bc = false;
        let plan = Plan::new(&scene, bc).unwrap();
        let mut owners = BTreeMap::new();
        let mut rows = Vec::new();
        let mut copies = Vec::new();
        let mut savings = 0u64;
        let mut retired = 0u64;
        let mut initialization_extra = 0u64;
        let mut red_bindings = 0usize;
        for (image_index, image) in scene.images.iter().enumerate() {
            let base = match &image.source {
                ImageSource::AuthoredBase(pass) => Some(pass.as_ref()),
                _ => None,
            };
            for (pass_index, pass) in base
                .into_iter()
                .chain(image.effects.iter().filter_map(|effect| match effect {
                    ImageEffect::AuthoredPass(pass) => Some(pass.as_ref()),
                    _ => None,
                }))
                .enumerate()
            {
                savings = savings.checked_add(plan.saved(pass)).unwrap();
                for (&slot, resource) in &pass.textures {
                    let Some(texture) = resource.asset_texture() else {
                        continue;
                    };
                    assert!(rows.len() < 4096, "coverage metadata row cap");
                    let owner = if matches!(resource, PassTexture::SharedAsset(_)) {
                        let next = owners.len();
                        Some(
                            *owners
                                .entry(std::ptr::from_ref(texture) as usize)
                                .or_insert(next),
                        )
                    } else {
                        None
                    };
                    let red = plan.red(pass, slot);
                    let layout =
                        authored::upload_texels(texture.texels, texture.info.storage, red, bc);
                    let physical = authored::material_upload_bytes(texture, red, bc).unwrap();
                    let rgba: u64 = texture
                        .info
                        .mip_extents
                        .iter()
                        .map(|&extent| authored::rgba_bytes(extent).unwrap())
                        .sum();
                    red_bindings += usize::from(red);
                    rows.push(json!({
                        "image":image_index,"pass":pass_index,"slot":slot,"shared_owner":owner,
                        "texture_binding":pass.pipeline.samplers.iter().find(|s| s.slot==slot).map(|s|s.texture_binding),
                        "source_sha256":pass.pipeline.source_sha256,
                        "vertex_wgsl_fnv1a64":wgsl_fnv1a64(&pass.program.vertex.wgsl),
                        "fragment_wgsl_fnv1a64":wgsl_fnv1a64(&pass.program.fragment.wgsl),
                        "storage":texture.info.storage,"mips":texture.mips.len(),
                        "rgba_bytes":rgba,"physical_bytes":physical,
                        "physical_format":format!("{:?}", authored::texture_format(layout))
                    }));
                }
            }
            let copy = authored::initial_copy(image).unwrap();
            let scratch = authored::ScratchPlan::new(image, copy).unwrap();
            let immutable = matches!(
                &image.source,
                ImageSource::Texture(_) | ImageSource::TextureWithInfo { .. }
            );
            let eligible = copy.is_some()
                && immutable
                && scratch
                    .as_ref()
                    .is_some_and(authored::ScratchPlan::copy_retained);
            let bytes = if let (true, Some(copy)) = (immutable, copy) {
                let level = authored::source_level(&image.source, copy).unwrap();
                authored::source_upload_bytes(level, copy, bc).unwrap()
            } else {
                0
            };
            if eligible {
                let temporary = bytes.checked_add(16).unwrap();
                retired = retired.checked_add(temporary).unwrap();
                initialization_extra = initialization_extra.max(temporary);
            }
            copies.push(json!({"image":image_index,"eligible":eligible,"source_mip0_bytes":bytes}));
        }
        let retained = historical_retained
            .checked_sub(savings)
            .unwrap()
            .checked_sub(retired)
            .unwrap();
        let peak = retained.checked_add(initialization_extra).unwrap();
        let output_bytes = u64::from(scene.width)
            .checked_mul(u64::from(scene.height))
            .unwrap()
            .checked_mul(4)
            .unwrap();
        let readback_bytes =
            (u64::from(scene.width) * 4).div_ceil(256) * 256 * u64::from(scene.height);
        let capture = retained
            .checked_add(output_bytes)
            .unwrap()
            .checked_add(readback_bytes)
            .unwrap();
        let report = json!({
            "status":"CPU_ONLY_COMPLETE","gpu_created":false,
            "input_fingerprint_driver_verified":fingerprint,
            "historical_ledger_sha256_driver_verified":ledger_pin,
            "price_basis":"historical LOD0 ledger600050100 minus actual planned upload/COPY retirements; not a fresh full reservation/allocation",
            "historical_retained_bytes":historical_retained,
            "red_binding_count":red_bindings,"red_saved_bytes":savings,
            "retired_source_and_copy_uniform_bytes":retired,
            "projected_retained_bytes":retained,"projected_initialization_peak_bytes":peak,
            "capture_output_bytes":output_bytes,"capture_readback_bytes":readback_bytes,
            "projected_capture_bytes":capture,"limit_bytes":536_870_912u64,
            "within_profile":peak<=536_870_912 && capture<=536_870_912,
            "bindings":rows,"copies":copies
        });
        let bytes = serde_json::to_vec_pretty(&report).unwrap();
        assert!(bytes.len() <= 2 * 1024 * 1024, "coverage output byte cap");
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(output)
            .unwrap()
            .write_all(&bytes)
            .unwrap();
        println!(
            "CPU_ONLY_COMPLETE red_bindings={red_bindings} saved={savings} retired={retired} retained={retained} initialization_peak={peak} capture={capture}"
        );
    }
}
