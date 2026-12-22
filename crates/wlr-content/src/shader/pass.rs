//! Turns the admitted linked program into immutable upload data outside the frame loop.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::Value;

use super::model::{
    ConstantValue, PipelineInput, SamplerPolicy, SamplingAddress, SamplingFilter, SamplingFormat,
    ValueType,
};
use crate::assets::Assets;
use crate::{
    AuthoredPass, BlendMode, ContentError, LocalPass, MaterialTexture, PassAttribute, PassContext,
    PassGeometry, PassTexture, PreparedUniform, RawImageSource, SceneLoadOptions, SourceCopy,
    invalid, unsupported,
};

pub(crate) fn load_texture(
    assets: &Assets,
    name: &str,
    budget: &mut usize,
    checkpoint: crate::texture::Checkpoint<'_>,
) -> Result<MaterialTexture, ContentError> {
    let path = crate::texture::asset_path(name);
    let bytes = assets.read(&path)?;
    decode_texture_bytes(assets, &bytes, &path, budget, Some(checkpoint))
}

fn decode_texture_bytes(
    assets: &Assets,
    bytes: &[u8],
    path: &str,
    budget: &mut usize,
    checkpoint: Option<crate::texture::Checkpoint<'_>>,
) -> Result<MaterialTexture, ContentError> {
    let mut limits = assets.limits;
    limits.decoded_bytes = limits
        .decoded_bytes
        .min(limits.scene_decoded_bytes.saturating_sub(*budget));
    // Material slots bind a spritesheet's whole first page, as upstream does for
    // every slot other than zero; slot zero is handled by `MaterialRegistry`.
    let texture = crate::texture::decode_material_page(bytes, path, limits, checkpoint)
        .map_err(|error| error.with_scene_budget_context(*budget, assets.limits))?;
    let total = texture.mips.iter().try_fold(*budget, |n, mip| {
        n.checked_add(mip.bytes.len())
            .ok_or_else(|| invalid(path, "scene mip budget overflow"))
    })?;
    if total > limits.scene_decoded_bytes {
        return Err(invalid(path, "scene decoded mip budget exceeded"));
    }
    *budget = total;
    Ok(texture)
}

/// Decodes a spritesheet TEX into a timed raw source and charges its retained
/// frames to the scene budget.
pub(crate) fn decode_animated_source(
    assets: &Assets,
    bytes: &[u8],
    path: &str,
    budget: &mut usize,
    checkpoint: &mut impl FnMut() -> Result<(), ContentError>,
) -> Result<RawImageSource, ContentError> {
    let mut limits = assets.limits;
    limits.decoded_bytes = limits
        .decoded_bytes
        .min(limits.scene_decoded_bytes.saturating_sub(*budget));
    let (image, sampling) = crate::texture::decode_animated_texture(
        bytes, path, limits, checkpoint,
    )
    .map_err(|error| crate::texture::with_scene_budget_context(error, *budget, assets.limits))?;
    let total = budget
        .checked_add(image.decoded_bytes())
        .filter(|total| *total <= limits.scene_decoded_bytes)
        .ok_or_else(|| invalid(path, "scene animated texture budget exceeded"))?;
    *budget = total;
    Ok(RawImageSource::new(image, sampling))
}

/// Every TEX a scene load prepared, shared by the native and authored image
/// paths. Hidden-layer transactions snapshot and restore it whole. Its keys are
/// asset paths: one load sees one content per path.
#[derive(Clone, Default)]
pub(crate) struct MaterialRegistry {
    resources: BTreeMap<String, crate::PreparedMaterialTexture>,
    /// First pages of spritesheets bound outside slot zero, apart from
    /// `resources` because slot zero binds the same TEX as `animated`.
    pages: BTreeMap<String, crate::PreparedMaterialTexture>,
    animated: BTreeMap<String, RawImageSource>,
    /// Distinct scene videos; an entry's id is its registration ordinal.
    videos: BTreeMap<String, crate::VideoTextureBinding>,
    /// Encoded MP4 bytes across `videos`.
    video_bytes: u64,
}
impl MaterialRegistry {
    /// Resolves one material slot. A spritesheet TEX in slot zero becomes timed
    /// full-canvas frames (upstream animates only texture zero); other slots
    /// bind its first page statically.
    pub(crate) fn load(
        &mut self,
        assets: &Assets,
        name: &str,
        slot: u32,
        budget: &mut usize,
        options: &SceneLoadOptions<'_>,
    ) -> Result<PassTexture, ContentError> {
        super::input::validate_path(name).map_err(|error| invalid(name, error.to_string()))?;
        let path = crate::texture::asset_path(name);
        check_preparation(options, &path)?;
        if let Some(loaded) = self.loaded(&path, slot) {
            return Ok(loaded);
        }
        let bytes = assets.read(&path)?;
        check_preparation(options, &path)?;
        // Other slots reach the pixel decoder, which refuses a video TEX.
        if slot == 0
            && crate::texture::video::video_payload(&bytes, &path, assets.limits)?.is_some()
        {
            return self.video(assets, &path).map(PassTexture::Video);
        }
        let spritesheet = crate::texture::is_animated(&bytes);
        if slot == 0 && spritesheet {
            return self.load_animated(assets, &bytes, &path, budget, options);
        }
        if self.resources.len() + self.pages.len() >= 4096 {
            return Err(invalid(
                &path,
                "scene authored material texture count exceeds4096",
            ));
        }
        let mut charged = *budget;
        let texture = decode_texture_bytes(
            assets,
            &bytes,
            &path,
            &mut charged,
            Some(&|| check_preparation(options, &path)),
        )?;
        check_preparation(options, &path)?;
        let texture = crate::PreparedMaterialTexture::new(texture);
        let textures = if spritesheet {
            &mut self.pages
        } else {
            &mut self.resources
        };
        textures.insert(path, texture.clone());
        *budget = charged;
        Ok(PassTexture::SharedAsset(texture))
    }

    /// What `slot` binds of a TEX this load already prepared for such a slot.
    fn loaded(&self, path: &str, slot: u32) -> Option<PassTexture> {
        let shared =
            |texture: &crate::PreparedMaterialTexture| PassTexture::SharedAsset(texture.clone());
        let special = if slot == 0 {
            let video = self.videos.get(path).cloned().map(PassTexture::Video);
            video.or_else(|| self.animated.get(path).cloned().map(PassTexture::Raw))
        } else {
            self.pages.get(path).map(shared)
        };
        special.or_else(|| self.resources.get(path).map(shared))
    }

    /// Registers the MP4 stream of a video TEX once per scene and binds it.
    ///
    /// The TEX is resolved as one media range first and its bytes are read and
    /// validated through that range, so the stream window handed to the host
    /// is a window of the very file that was validated.
    /// # Errors
    /// A TEX that is no longer a valid video, more than
    /// [`crate::MAX_SCENE_VIDEO_TEXTURES`] distinct videos, more than
    /// [`crate::SCENE_VIDEO_BYTES`] of MP4 in all, or a source that changed
    /// or disappeared after dispatch.
    pub(crate) fn video(
        &mut self,
        assets: &Assets,
        path: &str,
    ) -> Result<crate::VideoTextureBinding, ContentError> {
        if let Some(video) = self.videos.get(path) {
            return Ok(video.clone());
        }
        let file = assets
            .media_range_optional(path)?
            .ok_or_else(|| invalid(path, "video texture disappeared after it was read"))?;
        let bytes = file.read_all(assets.limits.asset_bytes)?;
        let payload = crate::texture::video::video_payload(&bytes, path, assets.limits)?
            .ok_or_else(|| invalid(path, "video texture changed after it was read"))?;
        if self.videos.len() >= crate::MAX_SCENE_VIDEO_TEXTURES {
            return Err(unsupported(
                path,
                format!(
                    "more than {} video textures in a scene",
                    crate::MAX_SCENE_VIDEO_TEXTURES
                ),
            ));
        }
        let len = payload.len as u64;
        let total = self
            .video_bytes
            .checked_add(len)
            .filter(|total| *total <= crate::SCENE_VIDEO_BYTES)
            .ok_or_else(|| invalid(path, "scene encoded video exceeds 256 MiB budget"))?;
        let id = u32::try_from(self.videos.len()).expect("at most four videos are registered");
        let video = crate::VideoTextureBinding {
            texture: Arc::new(crate::SceneVideoTexture {
                id: crate::VideoTextureId(id),
                name: path.to_owned(),
                source: file.subrange(payload.offset as u64, len)?,
                extent: payload.logical,
                storage: payload.storage,
            }),
            sampling: payload.sampling,
        };
        self.videos.insert(path.to_owned(), video.clone());
        self.video_bytes = total;
        Ok(video)
    }

    fn load_animated(
        &mut self,
        assets: &Assets,
        bytes: &[u8],
        path: &str,
        budget: &mut usize,
        options: &SceneLoadOptions<'_>,
    ) -> Result<PassTexture, ContentError> {
        if self.animated.len() >= 4096 {
            return Err(invalid(path, "scene animated texture count exceeds 4096"));
        }
        let source = decode_animated_source(assets, bytes, path, budget, &mut || {
            check_preparation(options, path)
        })?;
        self.animated.insert(path.to_owned(), source.clone());
        Ok(PassTexture::Raw(source))
    }
}

/// Base material's original blend is transferred to the final layer operation.
pub(crate) struct LoadedBase {
    pub pass: AuthoredPass,
    pub blend_mode: BlendMode,
}

#[path = "local_pass.rs"]
mod local;
pub(crate) use local::{load_graph_with_texture_resolver, target_anisotropy, target_extent};

#[derive(Clone, Copy, Debug)]
pub(crate) struct ObjectBuiltins {
    pub color4: [f32; 4],
    pub opacity: f32,
}

struct Preparation<'plan> {
    context: PassContext,
    extent: [u32; 2],
    current_extent: [u32; 2],
    // None preserves the Texture-origin Effect packing and final object tint.
    color: Option<ObjectBuiltins>,
    current_sampling: Option<crate::TextureSampling>,
    source_copy: Option<SourceCopy>,
    local: Option<&'plan local::Inputs<'plan>>,
    snapshot: Option<BaseSnapshot>,
    lighting: Option<BaseLighting<'plan>>,
    /// Authored coordinates recorded on scripted constants.
    owner: crate::ScriptOwner,
}

/// Lighting authority of a base pass: the scene's lights and the layer's
/// placement. Every base may read the layer transforms, eye and screen;
/// engine light combos, light arrays and the reflection read apply only to a
/// program whose explicit combos enable `LIGHTING` or `REFLECTION`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct BaseLighting<'a> {
    pub scene: &'a crate::SceneLighting,
    pub frame: crate::LayerFrame,
    pub scene_size: [u32; 2],
}

/// Scene-prefix read of a base pass. A fullscreen layer covers the projection
/// with clip-space geometry; a composition layer instead keeps local pixel
/// geometry and receives the scene-space MVP of its own quad, so its shader's
/// screen coordinates address exactly the prefix region under the layer.
#[derive(Clone, Copy, Debug)]
pub(crate) struct BaseSnapshot {
    pub read: crate::SceneSnapshotRead,
    /// Column-major local-pixel → scene clip transform; None for fullscreen.
    pub screen: Option<[f32; 16]>,
}

/// Host resolver authority stays outside the serializable worker source/plan.
/// Only active, domain-admitted slots reach it, under the shared narrowed deadline.
pub(crate) type TextureResolver<'resolver> = dyn FnMut(u32, &str, &mut usize, &SceneLoadOptions<'_>) -> Result<PassTexture, ContentError>
    + 'resolver;

#[expect(
    clippy::too_many_arguments,
    reason = "base preparation carries explicit host snapshot authority"
)]
pub(crate) fn load_base_with_scene_snapshot(
    base: super::input::BaseSource,
    options: &SceneLoadOptions<'_>,
    extent: [u32; 2],
    object_rgba: ObjectBuiltins,
    budget: &mut usize,
    resolve_texture: &mut TextureResolver<'_>,
    snapshot: Option<BaseSnapshot>,
    lighting: Option<BaseLighting<'_>>,
) -> Result<LoadedBase, ContentError> {
    check_preparation(options, &base.program.label)?;
    let pass = prepare(
        super::input::AuthoredSource {
            program: base.program,
            animations: base.animations,
            media_thumbnails: base.media_thumbnails,
        },
        options,
        Preparation {
            context: PassContext::Base,
            extent,
            current_extent: extent,
            color: Some(object_rgba),
            current_sampling: None,
            source_copy: None,
            local: None,
            snapshot,
            lighting,
            owner: crate::ScriptOwner::Base,
        },
        budget,
        resolve_texture,
    )?;
    Ok(LoadedBase {
        pass,
        blend_mode: base.blend_mode,
    })
}

fn prepare(
    source: super::input::AuthoredSource,
    options: &SceneLoadOptions<'_>,
    preparation: Preparation<'_>,
    budget: &mut usize,
    resolve_texture: &mut TextureResolver<'_>,
) -> Result<AuthoredPass, ContentError> {
    let super::input::AuthoredSource {
        program: mut source,
        animations,
        mut media_thumbnails,
    } = source;
    let asset = source.label.clone();
    // Every base gets its layer frame builtins (genericimage3 reads
    // g_ModelMatrix and g_EyePosition unlit too); light combos, light arrays
    // and the reflection read only a program that enables lighting.
    let lighting = preparation
        .lighting
        .filter(|_| preparation.context == PassContext::Base);
    let lit = match lighting {
        Some(lighting)
            if apply_base_lighting(
                &mut source,
                lighting.scene,
                preparation.snapshot.is_some(),
            )? =>
        {
            Some(lighting)
        }
        _ => None,
    };
    let scripted = source.scripted_constants.clone();
    if preparation.current_extent.contains(&0)
        || preparation.current_extent.iter().any(|side| *side > 8192)
        || preparation.extent.contains(&0)
        || preparation.extent.iter().any(|side| *side > 8192)
        || preparation.color.is_some_and(|color| {
            !color
                .color4
                .iter()
                .chain(std::iter::once(&color.opacity))
                .all(|value| value.is_finite())
        })
    {
        return Err(invalid(&asset, "invalid authored extent or object color"));
    }
    let prepared = super::worker::prepare_owned(source, options)?;
    let options = &SceneLoadOptions {
        shader_host: options.shader_host,
        deadline: options.deadline.min(prepared.deadline()),
        cancel: options.cancel,
    };
    if prepared
        .pipeline()
        .combos
        .get("COPYBG")
        .is_some_and(|value| *value != 0)
    {
        return Err(unsupported(
            &asset,
            "active COPYBG requires a scene-frame producer",
        ));
    }
    let mut textures = BTreeMap::new();
    for sampler in &prepared.pipeline().samplers {
        check_preparation(options, &asset)?;
        let local = preparation
            .local
            .map(|inputs| inputs.resolve(sampler, &asset))
            .transpose()?
            .flatten();
        let scene_read = preparation.snapshot.map(|s| s.read).filter(|_| {
            preparation.context == PassContext::Base
                && sampler.slot == 0
                && sampler.asset.as_deref() == Some("_rt_FullFrameBuffer")
        });
        // A lit base's `_rt_MipMappedFrameBuffer` is the prefix under its own
        // quad; the draw ordinal is fixed with the other prefix reads.
        let reflection_read = lit
            .filter(|_| {
                sampler.slot != 0 && sampler.asset.as_deref() == Some("_rt_MipMappedFrameBuffer")
            })
            .map(|lighting| {
                let mut read = crate::SceneSnapshotRead::new(0, lighting.scene_size);
                read.layer_reflection = true;
                read
            });
        let resource = if let Some(read) = scene_read.or(reflection_read) {
            read.validate()?;
            PassTexture::SceneSnapshot(read)
        } else if let Some(read) = local {
            match read.id {
                local::ReadId::Frame(id) => PassTexture::LocalTarget {
                    id,
                    extent: read.extent,
                    sampling: read.sampling,
                    anisotropy: read.anisotropy,
                },
                local::ReadId::History(id) => PassTexture::LocalHistory {
                    id,
                    extent: read.extent,
                    sampling: read.sampling,
                    anisotropy: read.anisotropy,
                },
            }
        } else {
            match texture_asset(preparation.context, sampler, &asset)? {
                None => PassTexture::CurrentImage(
                    preparation
                        .current_sampling
                        .ok_or_else(|| invalid(&asset, "missing effect sampler policy"))?,
                ),
                Some(name) => {
                    let resource = resolve_texture(sampler.slot, name, budget, options)?;
                    if matches!(
                        resource,
                        PassTexture::LayerOutput(_) if sampler.slot == 0
                    ) || matches!(
                        resource,
                        PassTexture::CurrentImage(_)
                            | PassTexture::LocalTarget { .. }
                            | PassTexture::LocalHistory { .. }
                            | PassTexture::SceneSnapshot(_)
                    ) {
                        return Err(unsupported(
                            &asset,
                            "host texture resolver cannot return preceding target",
                        ));
                    }
                    resource
                }
            }
        };
        textures.insert(sampler.slot, resource);
        check_preparation(options, &asset)?;
    }
    let policies = sampling_policies(
        prepared.pipeline(),
        &textures,
        preparation.current_extent,
        &asset,
    )?;
    let (pipeline, program) = super::worker::compile_prepared_owned(prepared, policies, options)?;
    check_preparation(options, &asset)?;
    let screen = preparation.snapshot.and_then(|s| s.screen);
    let uniforms = uniforms_lit(
        &pipeline,
        Some(&program),
        &textures,
        preparation.current_extent,
        preparation.context,
        preparation.color,
        screen,
        lighting,
        Scripted {
            keys: &scripted,
            owner: preparation.owner,
        },
        &animations,
        &asset,
    )?;
    // Pixel-space positions and their MVP use the same source extent.
    let geometry = geometry(
        &pipeline,
        &textures,
        preparation.current_extent,
        preparation.context,
        screen.is_some(),
        &asset,
    )?;
    check_preparation(options, &asset)?;
    media_thumbnails.retain(|slot, _| textures.contains_key(slot));
    Ok(AuthoredPass {
        context: preparation.context,
        constant_zero_alpha: false,
        pipeline,
        program,
        uniforms,
        textures,
        media_thumbnails,
        geometry,
        output_extent: preparation.extent,
        output_scale: None,
        source_copy: preparation.source_copy,
    })
}

/// Rebuilds the extent-dependent part of a decoded text image's effect chain
/// (decision `scenescript/live-text-canvas-grows`). Asset bindings and shader
/// combos are unchanged. Internal sampled targets use one mip and hardware
/// sampling, whose worker policy uses their extent only for validation.
pub(crate) fn resize_text_effects(
    effects: &mut [crate::ImageEffect],
    extent: [u32; 2],
) -> Result<(), ContentError> {
    use crate::{ImageEffect, LocalTargetId};

    let mut current = extent;
    let mut versions = BTreeMap::new();
    let mut first_outputs = BTreeMap::new();
    let mut ingress = BTreeMap::new();
    for effect in effects {
        match effect {
            ImageEffect::AuthoredPass(pass) => {
                let asset = pass.pipeline.label.as_str();
                if let Some(copy) = &mut pass.source_copy {
                    copy.info.logical = extent;
                    copy.info.storage = extent;
                    copy.info.mip_extents = vec![extent];
                }
                let output = pass.output_scale.map_or(Ok(extent), |scale| {
                    local::target_extent(extent, scale, asset)
                })?;
                if let PassContext::LocalEffect(local) = &mut pass.context {
                    if local.draw == 0 {
                        ingress.insert(local.scope, current);
                        versions.insert(
                            LocalTargetId {
                                scope: local.scope,
                                version: 0,
                            },
                            current,
                        );
                        // History declarations require a copy of the first
                        // draw's output with exactly the same authored scale.
                        first_outputs.insert(local.scope, output);
                    }
                    local.ingress_extent = *ingress
                        .get(&local.scope)
                        .ok_or_else(|| invalid(asset, "missing local scope ingress"))?;
                }
                for texture in pass.textures.values_mut() {
                    match texture {
                        PassTexture::LocalTarget { id, extent, .. } => {
                            *extent = *versions
                                .get(id)
                                .ok_or_else(|| invalid(asset, "missing local target version"))?;
                        }
                        PassTexture::LocalHistory { id, extent, .. } => {
                            *extent = *first_outputs
                                .get(&id.scope)
                                .ok_or_else(|| invalid(asset, "missing local history scope"))?;
                        }
                        _ => {}
                    }
                }
                let policies = sampling_policies(&pass.pipeline, &pass.textures, current, asset)?;
                super::sampling::validate_policies(&pass.pipeline, &policies)
                    .map_err(|message| invalid(asset, message))?;
                let scripted: Vec<_> = pass
                    .uniforms
                    .iter()
                    .flat_map(|uniform| &uniform.scripted)
                    .collect();
                let keys = scripted.iter().map(|item| item.key.clone()).collect();
                let owner = scripted
                    .first()
                    .map_or(crate::ScriptOwner::Base, |item| item.owner);
                let mut uniforms = uniforms_lit(
                    &pass.pipeline,
                    Some(&pass.program),
                    &pass.textures,
                    current,
                    pass.context,
                    None,
                    None,
                    None,
                    Scripted { keys: &keys, owner },
                    &BTreeMap::new(),
                    asset,
                )?;
                // The same pipeline and binding layout are repacked for the new
                // extent. Animated material values are independent of that extent.
                for (uniform, old) in uniforms.iter_mut().zip(&mut pass.uniforms) {
                    uniform.animated = std::mem::take(&mut old.animated);
                }
                pass.uniforms = uniforms;
                pass.geometry = geometry(
                    &pass.pipeline,
                    &pass.textures,
                    current,
                    pass.context,
                    false,
                    asset,
                )?;
                current = output;
                pass.output_extent = output;
                if let PassContext::LocalEffect(local) = pass.context {
                    let id = local
                        .output()
                        .ok_or_else(|| invalid(asset, "local version overflow"))?;
                    versions.insert(id, current);
                }
            }
            ImageEffect::LocalCopy(copy) => {
                copy.local.ingress_extent = *ingress
                    .get(&copy.local.scope)
                    .ok_or_else(|| invalid("live text", "missing history ingress"))?;
                copy.extent = *versions
                    .get(&copy.source)
                    .ok_or_else(|| invalid("live text", "missing local history copy source"))?;
            }
            _ => {}
        }
    }
    Ok(())
}

/// None denotes the existing Effect target, never a synthetic Base texture.
fn texture_asset<'a>(
    context: PassContext,
    sampler: &'a super::model::SamplerBinding,
    asset: &str,
) -> Result<Option<&'a str>, ContentError> {
    match (context, sampler.asset.as_deref(), sampler.slot) {
        (PassContext::Effect | PassContext::LocalEffect(_), None, 0) => Ok(None),
        (PassContext::Effect | PassContext::LocalEffect(_), Some(_), 0) => Err(unsupported(
            asset,
            "texture slot zero overrides preceding pass target",
        )),
        // Another layer's completed output is resolved by the scene host; the
        // pass-local `previous`/named targets were already bound before this.
        (_, Some(name), slot) if slot != 0 && layer_composite_id(name).is_some() => Ok(Some(name)),
        (_, Some(name), _) if is_render_target_name(name) => Err(unsupported(
            asset,
            format!("active framebuffer or alias texture {name} outside the scene render graph"),
        )),
        (_, Some(name), _) => Ok(Some(name)),
        (PassContext::Base, None, 0) => Err(unsupported(
            asset,
            "base sampler zero requires an owned texture asset",
        )),
        (_, None, _) => Err(unsupported(asset, "nonzero sampler without texture")),
    }
}

pub(crate) fn is_render_target_name(name: &str) -> bool {
    name.starts_with("_rt_") || name.starts_with("_alias_")
}

/// Object id named by `_rt_imageLayerComposite_<id>_a|b`. Both ping-pong names
/// address the producer's completed chain output in this port.
pub(crate) fn layer_composite_id(name: &str) -> Option<u64> {
    let rest = name.strip_prefix("_rt_imageLayerComposite_")?;
    let id = rest
        .strip_suffix("_a")
        .or_else(|| rest.strip_suffix("_b"))?;
    if id.is_empty() || id.len() > 19 || !id.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    id.parse().ok()
}

fn check_preparation(options: &SceneLoadOptions<'_>, asset: &str) -> Result<(), ContentError> {
    if (options.cancel)() {
        return Err(invalid(asset, "shader preparation cancelled"));
    }
    if std::time::Instant::now() >= options.deadline {
        return Err(invalid(asset, "shader preparation deadline"));
    }
    Ok(())
}

fn sampling_policies(
    pipeline: &PipelineInput,
    textures: &BTreeMap<u32, PassTexture>,
    extent: [u32; 2],
    asset: &str,
) -> Result<Vec<SamplerPolicy>, ContentError> {
    if textures.len() != pipeline.samplers.len() || textures.len() > 8 {
        return Err(invalid(
            asset,
            "sampling policy texture/plan count mismatch",
        ));
    }
    let filter = |value| match value {
        crate::TextureFilter::Nearest => SamplingFilter::Nearest,
        crate::TextureFilter::Linear => SamplingFilter::Linear,
    };
    let address = |value| match value {
        crate::TextureAddress::ClampToEdge => SamplingAddress::ClampToEdge,
        crate::TextureAddress::Repeat => SamplingAddress::Repeat,
    };
    let mut policies = Vec::new();
    let mut slots = std::collections::BTreeSet::new();
    for sampler in &pipeline.samplers {
        let stages: std::collections::BTreeSet<_> = sampler.stages.iter().copied().collect();
        if sampler.slot >= 8
            || !slots.insert(sampler.slot)
            || sampler.texture_binding != 2 + 2 * sampler.slot
            || sampler.sampler_binding != 3 + 2 * sampler.slot
            || stages.is_empty()
            || stages.len() != sampler.stages.len()
        {
            return Err(invalid(
                asset,
                "sampling policy binding/stage plan mismatch",
            ));
        }
        let (storage, mip_count, sampling) = match textures.get(&sampler.slot) {
            // The renderer resamples the prefix into a layer-sized target.
            Some(PassTexture::SceneSnapshot(read)) if read.layer_reflection => {
                read.validate()?;
                (extent, 1, read.sampling)
            }
            Some(PassTexture::SceneSnapshot(read)) => {
                read.validate()?;
                (read.extent, 1, read.sampling)
            }
            Some(PassTexture::CurrentImage(sampling)) => (extent, 1, *sampling),
            Some(PassTexture::LayerOutput(read)) => (read.extent, 1, read.sampling),
            Some(
                PassTexture::LocalTarget {
                    extent, sampling, ..
                }
                | PassTexture::LocalHistory {
                    extent, sampling, ..
                },
            ) => (*extent, 1, *sampling),
            Some(resource @ (PassTexture::Asset(_) | PassTexture::SharedAsset(_))) => {
                let texture = resource.asset_texture().expect("matched TEX asset");
                let mip_count = u32::try_from(texture.mips.len())
                    .map_err(|_| invalid(asset, "sampling mip count overflow"))?;
                if mip_count == 0
                    || mip_count > 16
                    || texture.info.mip_extents.len() != texture.mips.len()
                    || texture.info.mip_extents.first() != Some(&texture.info.storage)
                {
                    return Err(invalid(
                        asset,
                        "sampling texture metadata/mip count mismatch",
                    ));
                }
                for (level, (mip, metadata)) in texture
                    .mips
                    .iter()
                    .zip(&texture.info.mip_extents)
                    .enumerate()
                {
                    let expected = [
                        (texture.info.storage[0] >> level).max(1),
                        (texture.info.storage[1] >> level).max(1),
                    ];
                    let bytes = texture
                        .texels
                        .level_bytes(expected)
                        .ok_or_else(|| invalid(asset, "sampling mip byte count overflow"))?;
                    if [mip.width, mip.height] != *metadata
                        || *metadata != expected
                        || bytes != mip.bytes.len() as u64
                    {
                        return Err(invalid(
                            asset,
                            "sampling texture mip/upload metadata mismatch",
                        ));
                    }
                }
                (texture.info.storage, mip_count, texture.info.sampling)
            }
            Some(PassTexture::Raw(source)) => {
                let storage = raw_storage(source, asset)?;
                (storage, 1, source.sampling())
            }
            Some(PassTexture::Video(video)) => (video.extent(), 1, video.sampling),
            None => {
                return Err(invalid(
                    asset,
                    "sampling policy missing active texture slot",
                ));
            }
        };
        if storage.contains(&0) || storage.iter().any(|side| *side > 16384) {
            return Err(invalid(asset, "sampling storage extent outside profile"));
        }
        policies.push(SamplerPolicy {
            slot: sampler.slot,
            texture_binding: sampler.texture_binding,
            sampler_binding: sampler.sampler_binding,
            stages: sampler.stages.clone(),
            storage,
            mip_count,
            mag: filter(sampling.mag),
            min: filter(sampling.min),
            mip: filter(sampling.mip),
            address_u: address(sampling.address),
            address_v: address(sampling.address),
            format: SamplingFormat::Rgba8Unorm,
        });
    }
    Ok(policies)
}

// Public RawImage::Static can be malformed even when codec output is bounded.
// Validate all immutable frames before deriving worker sampling/layout metadata.
fn raw_storage(source: &RawImageSource, asset: &str) -> Result<[u32; 2], ContentError> {
    let extent = source.extent();
    if extent.contains(&0)
        || extent.iter().any(|side| *side > 8192)
        || u64::from(extent[0]) * u64::from(extent[1]) > 32_000_000
    {
        return Err(invalid(
            asset,
            "raw binding canvas exceeds renderer profile",
        ));
    }
    let canvas = u64::from(extent[0]) * u64::from(extent[1]) * 4;
    let mut frames = 0usize;
    let mut bytes = 0u64;
    for frame in source.frames() {
        if [frame.width, frame.height] != extent || frame.rgba.len() as u64 != canvas {
            return Err(invalid(
                asset,
                "raw binding frame dimensions/bytes disagree",
            ));
        }
        frames += 1;
        if frames > 512 {
            return Err(invalid(asset, "raw binding frame count exceeds profile"));
        }
        bytes = bytes
            .checked_add(canvas)
            .ok_or_else(|| invalid(asset, "raw binding byte sum overflow"))?;
    }
    if frames == 0 || frames != source.frame_count() || bytes != source.decoded_bytes() as u64 {
        return Err(invalid(
            asset,
            "raw binding frame count/decoded bytes disagree",
        ));
    }
    Ok(extent)
}

fn raw_resolution(name: &str, textures: &BTreeMap<u32, PassTexture>) -> bool {
    name.strip_prefix("g_Texture")
        .and_then(|name| name.strip_suffix("Resolution"))
        .filter(|slot| slot.len() == 1 && slot.bytes().all(|byte| byte.is_ascii_digit()))
        .and_then(|slot| slot.parse::<u32>().ok())
        .is_some_and(|slot| {
            matches!(
                textures.get(&slot),
                Some(PassTexture::Raw(_) | PassTexture::Video(_))
            )
        })
}

#[cfg(test)]
fn uniforms(
    pipeline: &PipelineInput,
    textures: &BTreeMap<u32, PassTexture>,
    extent: [u32; 2],
    context: PassContext,
    color: Option<[f32; 4]>,
    asset: &str,
) -> Result<Vec<PreparedUniform>, ContentError> {
    uniforms_with_plan(
        pipeline,
        None,
        textures,
        extent,
        context,
        color.map(|c| ObjectBuiltins {
            color4: [c[0], c[1], c[2], 1.],
            opacity: c[3],
        }),
        None,
        Scripted::NONE,
        asset,
    )
}

/// Material keys of a pass whose winning constant carries a SceneScript.
#[derive(Clone, Copy)]
pub(crate) struct Scripted<'keys> {
    pub keys: &'keys std::collections::BTreeSet<String>,
    pub owner: crate::ScriptOwner,
}

#[cfg(test)]
static NO_SCRIPTED_KEYS: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();

impl Scripted<'static> {
    #[cfg(test)]
    pub(crate) const NONE: Self = Self {
        keys: &NO_SCRIPTED_KEYS,
        owner: crate::ScriptOwner::Base,
    };
}

#[cfg(test)]
#[expect(
    clippy::too_many_arguments,
    reason = "a composition base adds its host-owned screen MVP to the builtin plan"
)]
fn uniforms_with_plan(
    pipeline: &PipelineInput,
    program: Option<&super::model::CompiledProgram>,
    textures: &BTreeMap<u32, PassTexture>,
    extent: [u32; 2],
    context: PassContext,
    color: Option<ObjectBuiltins>,
    screen: Option<[f32; 16]>,
    scripted: Scripted<'_>,
    asset: &str,
) -> Result<Vec<PreparedUniform>, ContentError> {
    uniforms_lit(
        pipeline,
        program,
        textures,
        extent,
        context,
        color,
        screen,
        None,
        scripted,
        &BTreeMap::new(),
        asset,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "a lit base adds its scene lights and layer frame to the builtin plan"
)]
fn uniforms_lit(
    pipeline: &PipelineInput,
    program: Option<&super::model::CompiledProgram>,
    textures: &BTreeMap<u32, PassTexture>,
    extent: [u32; 2],
    context: PassContext,
    color: Option<ObjectBuiltins>,
    screen: Option<[f32; 16]>,
    lighting: Option<BaseLighting<'_>>,
    scripted: Scripted<'_>,
    animations: &BTreeMap<String, Value>,
    asset: &str,
) -> Result<Vec<PreparedUniform>, ContentError> {
    let mut result = Vec::new();
    let mut animation_fields: BTreeMap<String, Vec<Result<AnimationTarget, &'static str>>> =
        BTreeMap::new();
    for original_block in &pipeline.uniform_blocks {
        // The matched worker checked this plan against exact final WGSL and
        // resource layout. Host additionally binds each name/offset/span to the
        // retained source plan; only proven unread missing fields may stay zero.
        let reflected = if let Some(program) = program {
            let stage = match original_block.stage {
                super::model::Stage::Vertex => &program.vertex,
                super::model::Stage::Fragment => &program.fragment,
            };
            let binding = stage
                .bindings
                .iter()
                .find(|binding| {
                    binding.group == 0
                        && binding.binding == original_block.binding
                        && binding.kind == "uniform"
                })
                .ok_or_else(|| invalid(asset, "missing uniform field plan"))?;
            // Naga's natural struct span may omit final std140 block padding
            // (e.g. a lone float spans4 while the retained upload spans16).
            if !binding
                .min_size
                .is_some_and(|size| size.div_ceil(16) == u64::from(original_block.byte_len) / 16)
                || binding.members.len() != original_block.fields.len()
                || binding
                    .members
                    .iter()
                    .zip(&original_block.fields)
                    .any(|(member, field)| {
                        member.name != field.name || member.offset != field.offset
                    })
            {
                return Err(invalid(
                    asset,
                    "uniform field plan layout/resource identity mismatch",
                ));
            }
            Some(binding)
        } else {
            None
        };
        let mut block = super::model::UniformBlock {
            stage: original_block.stage,
            binding: original_block.binding,
            byte_len: original_block.byte_len,
            fields: Vec::with_capacity(original_block.fields.len()),
        };
        let mut inactive = BTreeMap::new();
        for (index, field) in original_block.fields.iter().enumerate() {
            let unread = reflected.is_some_and(|binding| !binding.members[index].active);
            if !unread || field.value.is_some() {
                block.fields.push(field.clone());
            }
            if unread {
                inactive.insert(field.name.as_str(), ());
            }
        }
        let block = &block;
        let mut builtins = BTreeMap::new();
        let mut time_offsets = Vec::new();
        let mut audio_spectrum = Vec::new();
        let mut host_values = Vec::new();
        let mut script_values = Vec::new();
        let mut raw_host_values = false;
        for field in &block.fields {
            if inactive.contains_key(field.name.as_str()) {
                continue;
            }
            // A constant driven by a SceneScript keeps its authored packed
            // value; the live script host rewrites it (decision `scenescript/constant-script-scene-program`).
            if let Some(key) = field
                .material
                .as_ref()
                .filter(|key| field.value.is_some() && scripted.keys.contains(*key))
            {
                script_values.push(scripted_uniform(
                    field,
                    key,
                    scripted.owner,
                    context,
                    asset,
                )?);
                continue;
            }
            // Engine spectrum arrays are host state on every route. The renderer
            // rewrites the whole array each frame; the packed initial value is silence.
            if let Some((channel, resolution)) = audio_spectrum_channel(field, asset)? {
                audio_spectrum.push(crate::AudioSpectrumUniform {
                    offset: field.offset,
                    channel,
                    resolution,
                });
                if field.value.is_none() {
                    builtins.insert(
                        field.name.clone(),
                        ConstantValue::Floats(vec![0.0; resolution.bands()]),
                    );
                }
                continue;
            }
            // New Raw and Video canvases have no placeholder TEX dimensions. Only their
            // resolution builtin overrides authored defaults in legacy Effects;
            // every TEX/current/color/clock precedence remains unchanged.
            let raw_resolution = raw_resolution(&field.name, textures);
            if let Some(lighting) = lighting
                && let Some((value, kind)) = lit_builtin(field, lighting, textures, asset)?
            {
                if let Some(kind) = kind {
                    host_values.push(crate::HostUniform {
                        offset: field.offset,
                        kind,
                    });
                }
                builtins.insert(field.name.clone(), value);
                continue;
            }
            // Renderer-owned scene state: packed neutral, rewritten by the
            // renderer on every route (texture-origin effects included). A
            // material-keyed field of the same name stays an authored constant.
            if let Some(kind) = host_uniform_kind(field) {
                host_values.push(crate::HostUniform {
                    offset: field.offset,
                    kind,
                });
                builtins.insert(field.name.clone(), neutral_host_value(kind));
                continue;
            }
            // The Texture-origin path preserves authored values for every field,
            // including formerly admitted Color4/UserAlpha and clock defaults.
            if color.is_none() && field.value.is_some() && !raw_resolution {
                continue;
            }
            let host = matches!(
                field.name.as_str(),
                "g_Time"
                    | "g_ModelViewProjectionMatrix"
                    | "g_ModelViewProjectionMatrixInverse"
                    | "g_Color"
                    | "g_Color4"
                    | "g_Alpha"
                    | "g_UserAlpha"
                    | "g_Texture0Rotation"
                    | "g_Texture0Translation"
            ) || field.name.starts_with("g_Texture")
                && field.name.ends_with("Resolution");
            if !host && field.value.is_some() {
                continue;
            }
            // An effect's `g_UserAlpha` bound to a material key (the opacity
            // effect's own "alpha" slider) is an authored constant, not the
            // unconfirmed object UserAlpha builtin of a base material.
            if field.name == "g_UserAlpha"
                && field.material.is_some()
                && field.value.is_some()
                && !matches!(context, PassContext::Base)
            {
                continue;
            }
            if field.array_len != 1 {
                return Err(unsupported(asset, format!("builtin array {}", field.name)));
            }
            let value = match (field.name.as_str(), field.ty) {
                ("g_Time", ValueType::Float) => {
                    time_offsets.push(field.offset);
                    ConstantValue::Float(0.0)
                }
                // Slot zero is always one full canvas here: a spritesheet is
                // pre-cropped into timed frames, so SPRITESHEET shaders sample
                // the identity transform (upstream moves it over the page).
                ("g_Texture0Rotation", ValueType::Vec4) => {
                    ConstantValue::Floats(vec![1.0, 0.0, 0.0, 1.0])
                }
                ("g_Texture0Translation", ValueType::Vec2) => ConstantValue::Floats(vec![0.0, 0.0]),
                ("g_ModelViewProjectionMatrix", ValueType::Mat4) => ConstantValue::Floats(
                    screen
                        .unwrap_or_else(|| projection(context, extent))
                        .to_vec(),
                ),
                // Upstream `glm::inverse` of the same MVP (decision `shaders/mvp-inverse`). A
                // composition layer's MVP follows the camera every frame, so
                // its inverse would go stale: refused there.
                ("g_ModelViewProjectionMatrixInverse", ValueType::Mat4) => {
                    if screen.is_some() {
                        return Err(unsupported(
                            asset,
                            "g_ModelViewProjectionMatrixInverse of a camera-moved MVP",
                        ));
                    }
                    let inverse = invert(&projection(context, extent)).ok_or_else(|| {
                        unsupported(asset, "singular g_ModelViewProjectionMatrix")
                    })?;
                    ConstantValue::Floats(inverse.to_vec())
                }
                ("g_Color", ValueType::Vec3) => match color {
                    Some(color) => ConstantValue::Floats(color.color4[..3].to_vec()),
                    None => return Err(unsupported(asset, "unbound legacy g_Color builtin")),
                },
                ("g_Color4", ValueType::Vec4) => match color {
                    Some(color) => ConstantValue::Floats(color.color4.to_vec()),
                    None => return Err(unsupported(asset, "unbound legacy g_Color4 builtin")),
                },
                ("g_Alpha", ValueType::Float) => match color {
                    Some(color) => ConstantValue::Float(color.opacity),
                    None => return Err(unsupported(asset, "unbound legacy g_Alpha builtin")),
                },
                // A base material's UserAlpha is the object's alpha, exactly as in
                // the engine's own genericimage2 (its only alpha input); the host
                // value wins over the material constant like the colour builtins.
                ("g_UserAlpha", ValueType::Float) if context == PassContext::Base => match color {
                    Some(color) => ConstantValue::Float(color.opacity),
                    None => return Err(unsupported(asset, "unbound base g_UserAlpha")),
                },
                // Effect geometry is already clip space with an identity MVP, so
                // the effect texture projection is identity on every route.
                (
                    "g_EffectTextureProjectionMatrix" | "g_EffectTextureProjectionMatrixInverse",
                    ValueType::Mat4,
                ) => ConstantValue::Floats(IDENTITY.to_vec()),
                (name, ValueType::Vec4)
                    if name.starts_with("g_Texture") && name.ends_with("Resolution") =>
                {
                    let slot = name
                        .strip_prefix("g_Texture")
                        .and_then(|s| s.strip_suffix("Resolution"))
                        .filter(|s| s.len() == 1 && s.bytes().all(|b| b.is_ascii_digit()))
                        .and_then(|s| s.parse::<u32>().ok())
                        .ok_or_else(|| unsupported(asset, format!("builtin {name}")))?;
                    let (storage, logical) = match textures.get(&slot) {
                        Some(PassTexture::SceneSnapshot(read)) if read.layer_reflection => {
                            (extent, extent)
                        }
                        Some(PassTexture::SceneSnapshot(read)) => (read.extent, read.extent),
                        Some(PassTexture::LayerOutput(read)) => (read.extent, read.extent),
                        Some(PassTexture::CurrentImage(_)) => (extent, extent),
                        Some(
                            PassTexture::LocalTarget { extent, .. }
                            | PassTexture::LocalHistory { extent, .. },
                        ) => (*extent, *extent),
                        Some(resource @ (PassTexture::Asset(_) | PassTexture::SharedAsset(_))) => {
                            let texture = resource.asset_texture().expect("matched TEX asset");
                            (texture.info.storage, texture.info.logical)
                        }
                        Some(PassTexture::Raw(source)) => {
                            let canvas = raw_storage(source, asset)?;
                            (canvas, canvas)
                        }
                        // The host frame fills a canvas of the logical extent.
                        Some(PassTexture::Video(video)) => (video.extent(), video.extent()),
                        // The frontend fixed the GL default zero for the slot of a
                        // combo-inert sampler; that value is packed as authored.
                        None if field.value.is_some() => continue,
                        None => {
                            return Err(unsupported(
                                asset,
                                format!("resolution for missing texture slot {slot}"),
                            ));
                        }
                    };
                    ConstantValue::Floats(vec![
                        storage[0] as f32,
                        storage[1] as f32,
                        logical[0] as f32,
                        logical[1] as f32,
                    ])
                }
                _ => {
                    return Err(unsupported(
                        asset,
                        format!("unbound or wrong-type builtin {}", field.name),
                    ));
                }
            };
            raw_host_values |= raw_resolution;
            builtins.insert(field.name.clone(), value);
        }
        let bytes = if color.is_some() || raw_host_values {
            super::frontend::pack_uniform_block_with_host_values(block, &builtins)
        } else {
            super::frontend::pack_uniform_block(block, &builtins)
        }
        .map_err(|e| unsupported(asset, e.to_string()))?;
        if !animations.is_empty() {
            for field in &original_block.fields {
                let Some(key) = field
                    .material
                    .as_deref()
                    .filter(|key| animations.contains_key(*key))
                else {
                    continue;
                };
                let targets = animation_fields.entry(key.to_owned()).or_default();
                if inactive.contains_key(field.name.as_str()) {
                    continue;
                }
                let host_owned = builtins.contains_key(&field.name)
                    || time_offsets.contains(&field.offset)
                    || audio_spectrum
                        .iter()
                        .any(|slot| slot.offset == field.offset)
                    || host_values.iter().any(|slot| slot.offset == field.offset)
                    || script_values.iter().any(|slot| slot.offset == field.offset);
                let target = if host_owned {
                    Err("engine owns the uniform")
                } else {
                    AnimationTarget::from_field(field, result.len(), &bytes)
                        .ok_or("uniform must have a packed float or vec2/vec3/vec4 value")
                };
                targets.push(target);
            }
        }
        result.push(PreparedUniform {
            binding: block.binding,
            bytes,
            time_offsets,
            audio_spectrum,
            host_values,
            scripted: script_values,
            animated: Vec::new(),
        });
    }
    for (key, animation) in animations {
        let path = format!("constantshadervalues.{key}");
        let warn = |reason| {
            crate::warning::warn(
                asset,
                format!("{path}: {reason}; keyframe animation ignored"),
            );
        };
        let Some(targets) = animation_fields.remove(key.as_str()) else {
            warn("selected shader variant has no uniform for this material key");
            continue;
        };
        let targets = match targets.into_iter().collect::<Result<Vec<_>, _>>() {
            Ok(targets) => targets,
            Err(reason) => {
                warn(reason);
                continue;
            }
        };
        let Some(first) = targets.first() else {
            warn("selected shader variant does not read the uniform");
            continue;
        };
        let components = usize::from(first.components);
        let base = &first.base[..components];
        if targets.iter().any(|target| {
            target.components != first.components || &target.base[..components] != base
        }) {
            warn("uniform bindings for this key have different component counts or base values");
            continue;
        }
        if let Some(animation) = crate::PropertyAnimation::from_json(animation, base, asset, &path)
        {
            let animation = Arc::new(animation);
            for target in targets {
                result[target.uniform]
                    .animated
                    .push(crate::AnimatedUniform {
                        offset: target.offset,
                        components: target.components,
                        key: key.clone(),
                        animation: Arc::clone(&animation),
                    });
            }
        }
    }
    Ok(result)
}

struct AnimationTarget {
    uniform: usize,
    offset: u32,
    components: u8,
    base: [f32; 4],
}

impl AnimationTarget {
    fn from_field(
        field: &super::model::UniformField,
        uniform: usize,
        bytes: &[u8],
    ) -> Option<Self> {
        let components = plain_float_components(field)?;
        field.value.as_ref()?;
        let start = field.offset as usize;
        let end = start.checked_add(usize::from(components) * 4)?;
        let (words, _) = bytes.get(start..end)?.as_chunks::<4>();
        let mut base = [0.0; 4];
        for (component, word) in base.iter_mut().zip(words) {
            *component = f32::from_le_bytes(*word);
        }
        Some(Self {
            uniform,
            offset: field.offset,
            components,
            base,
        })
    }
}

fn plain_float_components(field: &super::model::UniformField) -> Option<u8> {
    match (field.ty, field.array_len) {
        (ValueType::Float, 1) => Some(1),
        (ValueType::Vec2, 1) => Some(2),
        (ValueType::Vec3, 1) => Some(3),
        (ValueType::Vec4, 1) => Some(4),
        _ => None,
    }
}

/// Only plain float/vecN constants take a script value; a host builtin of the
/// same name would be overwritten by the object state.
fn scripted_uniform(
    field: &super::model::UniformField,
    key: &str,
    owner: crate::ScriptOwner,
    context: PassContext,
    asset: &str,
) -> Result<crate::ScriptedUniform, ContentError> {
    let components = plain_float_components(field).ok_or_else(|| {
        unsupported(
            asset,
            format!(
                "constant_script {key}: uniform {} is not float/vec2/vec3/vec4",
                field.name
            ),
        )
    })?;
    // An effect's material-keyed `g_UserAlpha` is an authored constant (the
    // opacity effect's own slider, decision `shaders/user-alpha-host-priority`), so a script may drive it
    // (decision `shaders/script-drives-effect-user-alpha`); in a base material it is the object alpha the host owns.
    let authored_user_alpha = field.name == "g_UserAlpha" && context != PassContext::Base;
    if matches!(
        field.name.as_str(),
        "g_Color" | "g_Color4" | "g_Alpha" | "g_UserAlpha" | "g_Time"
    ) && !authored_user_alpha
    {
        return Err(unsupported(
            asset,
            format!("constant_script {key} on host builtin {}", field.name),
        ));
    }
    Ok(crate::ScriptedUniform {
        offset: field.offset,
        components,
        key: key.to_owned(),
        owner,
    })
}

const IDENTITY: [f32; 16] = [
    1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
];

/// Applies the engine's winning combos to a lit base's Prepare request.
pub(crate) fn apply_base_lighting(
    source: &mut super::model::SourceProgram,
    lighting: &crate::SceneLighting,
    reads_prefix: bool,
) -> Result<bool, ContentError> {
    if !lit_program(source) {
        return Ok(false);
    }
    if reads_prefix {
        return Err(unsupported(&source.label, "lit composition layer"));
    }
    source.override_combos = super::input::effective_combos(
        source
            .override_combos
            .iter()
            .map(|(name, &value)| (name, value)),
    );
    source.override_combos.extend(lighting.shader_combos());
    Ok(true)
}

/// True when the program's explicit combos enable `LIGHTING` or `REFLECTION`.
fn lit_program(source: &super::model::SourceProgram) -> bool {
    let combos = super::input::effective_combos(
        source.material_combos.iter().chain(&source.override_combos),
    );
    ["LIGHTING", "REFLECTION"]
        .iter()
        .any(|name| combos.get(*name).is_some_and(|&&value| value != 0))
}

/// Engine value of a lit base's builtin: light arrays, layer transforms
/// (renderer-owned, rewritten when lights or the layer change), the ortho eye,
/// `g_Screen` and the reflection read's mip info. `None` leaves the field to
/// the ordinary builtin plan; material-keyed fields are authored constants.
fn lit_builtin(
    field: &super::model::UniformField,
    lighting: BaseLighting<'_>,
    textures: &BTreeMap<u32, PassTexture>,
    asset: &str,
) -> Result<Option<(ConstantValue, Option<crate::HostUniformKind>)>, ContentError> {
    use crate::HostUniformKind as Host;
    if field.material.is_some() {
        return Ok(None);
    }
    if let Some(light) = crate::LightField::from_uniform(
        &field.name,
        field.ty,
        field.array_len,
        lighting.scene.counts,
    ) {
        let light = light.map_err(|detail| unsupported(asset, detail))?;
        let len = u8::try_from(field.array_len)
            .map_err(|_| unsupported(asset, "light uniform array too long"))?;
        return Ok(Some((
            ConstantValue::Floats(lighting.scene.pack(light, field.array_len)),
            Some(Host::Light(crate::LightUniform { field: light, len })),
        )));
    }
    if field.array_len != 1 {
        return Ok(None);
    }
    let matrices = lighting.frame.matrices();
    let [width, height] = lighting.scene_size.map(|side| side as f32);
    Ok(match (field.name.as_str(), field.ty) {
        ("g_ModelMatrix", ValueType::Mat4) => Some((
            ConstantValue::Floats(matrices.model.to_vec()),
            Some(Host::ModelMatrix),
        )),
        ("g_NormalModelMatrix", ValueType::Mat3) => Some((
            ConstantValue::Floats(matrices.normal.to_vec()),
            Some(Host::NormalModelMatrix),
        )),
        ("g_ViewProjectionMatrix", ValueType::Mat4) => Some((
            ConstantValue::Floats(matrices.view_projection.to_vec()),
            Some(Host::ViewProjectionMatrix),
        )),
        // Ortho scenes define SCENE_ORTHO, so lit shaders take the view vector
        // as +Z; the eye only feeds that unread varying.
        ("g_EyePosition", ValueType::Vec3) => Some((
            ConstantValue::Floats(vec![width * 0.5, height * 0.5, height]),
            None,
        )),
        ("g_Screen", ValueType::Vec3) => Some((
            ConstantValue::Floats(vec![width, height, width / height]),
            None,
        )),
        (name, ValueType::Float)
            if name.starts_with("g_Texture") && name.ends_with("MipMapInfo") =>
        {
            let slot = name
                .strip_prefix("g_Texture")
                .and_then(|s| s.strip_suffix("MipMapInfo"))
                .and_then(|s| s.parse::<u32>().ok());
            match slot.and_then(|slot| textures.get(&slot)) {
                // The resampled reflection target has one level.
                Some(PassTexture::SceneSnapshot(read)) if read.layer_reflection => {
                    Some((ConstantValue::Float(0.0), None))
                }
                _ => None,
            }
        }
        _ => None,
    })
}

/// Scene-state builtins the renderer rewrites. Only the exact name and type
/// without a material key qualify; anything else keeps its usual path.
fn host_uniform_kind(field: &super::model::UniformField) -> Option<crate::HostUniformKind> {
    if field.array_len != 1 || field.material.is_some() {
        return None;
    }
    match (field.name.as_str(), field.ty) {
        ("g_ParallaxPosition", ValueType::Vec2) => Some(crate::HostUniformKind::ParallaxPosition),
        ("g_LayerModelMatrix", ValueType::Mat4) => Some(crate::HostUniformKind::LayerModelMatrix),
        ("g_PointerPosition", ValueType::Vec2) => Some(crate::HostUniformKind::PointerPosition),
        ("g_TexelSize", ValueType::Vec2) => Some(crate::HostUniformKind::TexelSize),
        ("g_TexelSizeHalf", ValueType::Vec2) => Some(crate::HostUniformKind::TexelSizeHalf),
        _ => None,
    }
}

fn neutral_host_value(kind: crate::HostUniformKind) -> ConstantValue {
    match kind {
        crate::HostUniformKind::ParallaxPosition | crate::HostUniformKind::PointerPosition => {
            ConstantValue::Floats(vec![0.5, 0.5])
        }
        crate::HostUniformKind::LayerModelMatrix
        | crate::HostUniformKind::ModelMatrix
        | crate::HostUniformKind::ViewProjectionMatrix => ConstantValue::Floats(IDENTITY.to_vec()),
        crate::HostUniformKind::NormalModelMatrix => {
            ConstantValue::Floats(vec![1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0])
        }
        crate::HostUniformKind::Light(light) => {
            ConstantValue::Floats(vec![
                0.0;
                light.field.value_type().components()
                    * usize::from(light.len)
            ])
        }
        // The renderer writes the scene texel before the first frame.
        crate::HostUniformKind::TexelSize | crate::HostUniformKind::TexelSizeHalf => {
            ConstantValue::Floats(vec![0.0, 0.0])
        }
    }
}

/// Recognizes engine spectrum uniforms by their reserved WE names:
/// `g_AudioSpectrum{16,32,64}{Left,Right}` declared as `float[N]`.
fn audio_spectrum_channel(
    field: &super::model::UniformField,
    asset: &str,
) -> Result<Option<(crate::AudioChannel, crate::AudioResolution)>, ContentError> {
    let Some(rest) = field.name.strip_prefix("g_AudioSpectrum") else {
        return Ok(None);
    };
    let (bands, channel) = if let Some(bands) = rest.strip_suffix("Left") {
        (bands, crate::AudioChannel::Left)
    } else if let Some(bands) = rest.strip_suffix("Right") {
        (bands, crate::AudioChannel::Right)
    } else {
        return Err(unsupported(
            asset,
            format!("unknown audio spectrum {}", field.name),
        ));
    };
    let Some(resolution) = bands
        .parse()
        .ok()
        .and_then(crate::AudioResolution::from_bands)
    else {
        return Err(unsupported(
            asset,
            format!(
                "audio spectrum {}: only 16, 32 and 64 bands are analyzed",
                field.name
            ),
        ));
    };
    if field.ty != ValueType::Float || field.array_len as usize != resolution.bands() {
        return Err(unsupported(
            asset,
            format!("wrong-type builtin {}", field.name),
        ));
    }
    Ok(Some((channel, resolution)))
}

/// Inverse of a column-major 4×4 matrix by Gauss–Jordan elimination with
/// partial pivoting in f64; None when singular or not finite.
fn invert(matrix: &[f32; 16]) -> Option<[f32; 16]> {
    // Row-major working copy: a[row][col], column-major input m[col*4+row].
    let mut a = [[0f64; 8]; 4];
    for (row, line) in a.iter_mut().enumerate() {
        for col in 0..4 {
            line[col] = f64::from(matrix[col * 4 + row]);
        }
        line[4 + row] = 1.0;
    }
    for col in 0..4 {
        let pivot = (col..4).max_by(|&x, &y| a[x][col].abs().total_cmp(&a[y][col].abs()))?;
        if !a[pivot][col].is_finite() || a[pivot][col].abs() < 1e-12 {
            return None;
        }
        a.swap(col, pivot);
        let scale = a[col][col];
        for value in &mut a[col] {
            *value /= scale;
        }
        for row in 0..4 {
            if row != col {
                let factor = a[row][col];
                let pivot_row = a[col];
                for (value, pivot_value) in a[row].iter_mut().zip(pivot_row) {
                    *value -= factor * pivot_value;
                }
            }
        }
    }
    let mut inverse = [0f32; 16];
    for (row, line) in a.iter().enumerate() {
        for col in 0..4 {
            let value = line[4 + col] as f32;
            if !value.is_finite() {
                return None;
            }
            inverse[col * 4 + row] = value;
        }
    }
    Some(inverse)
}

fn projection(context: PassContext, extent: [u32; 2]) -> [f32; 16] {
    match context {
        PassContext::Base => [
            2.0 / extent[0] as f32,
            0.0,
            0.0,
            0.0,
            0.0,
            2.0 / extent[1] as f32,
            0.0,
            0.0,
            0.0,
            0.0,
            -1.0,
            0.0,
            -1.0,
            -1.0,
            0.0,
            1.0,
        ],
        // Vertex modes move single-pass effect quads by pixels around the
        // layer center (decision `scene/single-pass-effect-quad`). This MVP
        // maps the source pixel bounds onto the whole target.
        PassContext::Effect
        | PassContext::LocalEffect(LocalPass {
            pixel_quad: true, ..
        }) => [
            2.0 / extent[0] as f32,
            0.0,
            0.0,
            0.0,
            0.0,
            2.0 / extent[1] as f32,
            0.0,
            0.0,
            0.0,
            0.0,
            1.0,
            0.0,
            0.0,
            0.0,
            0.0,
            1.0,
        ],
        // Passes of a multi-pass graph keep clip-space positions: several
        // engine shaders there write `gl_Position = vec4(a_Position, 1)`.
        PassContext::LocalEffect(_) => IDENTITY,
    }
}

fn geometry(
    pipeline: &PipelineInput,
    textures: &BTreeMap<u32, PassTexture>,
    extent: [u32; 2],
    context: PassContext,
    screen_mvp: bool,
    asset: &str,
) -> Result<PassGeometry, ContentError> {
    // These are engine vertex semantics, never shader/program identity dispatch.
    let mut attributes = Vec::new();
    let mut stride = 0u64;
    for field in &pipeline.attributes {
        let components = match (field.name.as_str(), field.ty, field.array_len) {
            ("a_Position", ValueType::Vec3, 1) => 3,
            ("a_TexCoord", ValueType::Vec2, 1) => 2,
            _ => {
                return Err(unsupported(
                    asset,
                    format!("vertex semantic {}", field.name),
                ));
            }
        };
        attributes.push(PassAttribute {
            location: field.location,
            components,
            offset: stride,
        });
        stride += u64::from(components) * 4;
    }
    if stride == 0 {
        return Err(unsupported(asset, "authored vertex input is empty"));
    }
    let uv_scale = match (context, textures.get(&0)) {
        (PassContext::Effect | PassContext::LocalEffect(_), Some(PassTexture::Raw(_))) => {
            return Err(unsupported(
                asset,
                "effect cannot replace preceding target slot zero with raw pixels",
            ));
        }
        (PassContext::Effect | PassContext::LocalEffect(_), Some(PassTexture::Video(_))) => {
            return Err(unsupported(asset, crate::texture::VIDEO_SLOT_ZERO_ONLY));
        }
        (PassContext::Base, Some(PassTexture::Raw(source))) => {
            raw_storage(source, asset)?;
            [1.0, 1.0]
        }
        // The canvas is the logical extent, sampled over full UV.
        (PassContext::Base, Some(PassTexture::Video(_))) => [1.0, 1.0],
        (
            PassContext::Base,
            Some(resource @ (PassTexture::Asset(_) | PassTexture::SharedAsset(_))),
        ) => {
            let texture = resource.asset_texture().expect("matched TEX asset");
            let info = &texture.info;
            if info.storage.contains(&0)
                || info.logical.contains(&0)
                || info.logical[0] > info.storage[0]
                || info.logical[1] > info.storage[1]
            {
                return Err(invalid(asset, "invalid base logical/storage UV extent"));
            }
            [
                info.logical[0] as f32 / info.storage[0] as f32,
                info.logical[1] as f32 / info.storage[1] as f32,
            ]
        }
        (
            PassContext::Base,
            Some(
                PassTexture::CurrentImage(_)
                | PassTexture::LocalTarget { .. }
                | PassTexture::LocalHistory { .. },
            ),
        ) => {
            return Err(unsupported(asset, "base cannot sample a preceding target"));
        }
        _ => [1.0, 1.0],
    };
    // Pixel-space effect quads only for a vertex stage that reads the MVP: a
    // shader writing `gl_Position = vec4(a_Position, 1)` assumes clip space.
    let pixel_effect = matches!(
        context,
        PassContext::Effect
            | PassContext::LocalEffect(LocalPass {
                pixel_quad: true,
                ..
            })
    ) && pipeline.uniform_blocks.iter().any(|block| {
        block.stage == super::model::Stage::Vertex
            && block
                .fields
                .iter()
                .any(|field| field.name == "g_ModelViewProjectionMatrix")
    });
    let mut bytes = Vec::new();
    for (clip, unit_uv) in [
        ([-1.0f32, 1.0, 0.0], [0.0f32, 0.0]),
        ([-1.0, -1.0, 0.0], [0.0, 1.0]),
        ([1.0, 1.0, 0.0], [1.0, 0.0]),
        ([1.0, 1.0, 0.0], [1.0, 0.0]),
        ([-1.0, -1.0, 0.0], [0.0, 1.0]),
        ([1.0, -1.0, 0.0], [1.0, 1.0]),
    ] {
        let position = match context {
            PassContext::Base
                if !screen_mvp
                    && matches!(textures.get(&0), Some(PassTexture::SceneSnapshot(_))) =>
            {
                clip
            }
            PassContext::Base => [
                (clip[0] + 1.0) * 0.5 * extent[0] as f32,
                (clip[1] + 1.0) * 0.5 * extent[1] as f32,
                0.0,
            ],
            PassContext::Effect | PassContext::LocalEffect(_) if pixel_effect => [
                clip[0] * 0.5 * extent[0] as f32,
                clip[1] * 0.5 * extent[1] as f32,
                0.0,
            ],
            PassContext::Effect | PassContext::LocalEffect(_) => clip,
        };
        // A screen-space base positions its target from a_TexCoord; the D3D
        // orientation WE compiles it for (HLSL) flips that axis, as the screen
        // MVP flips v_ScreenCoord, so the target keeps top-row-first content.
        let unit_uv = if screen_mvp {
            [unit_uv[0], 1.0 - unit_uv[1]]
        } else {
            unit_uv
        };
        let uv = [unit_uv[0] * uv_scale[0], unit_uv[1] * uv_scale[1]];
        for field in &pipeline.attributes {
            let values: &[f32] = if field.name == "a_Position" {
                &position
            } else {
                &uv
            };
            for value in values {
                bytes.extend_from_slice(&value.to_le_bytes());
            }
        }
    }
    Ok(PassGeometry {
        bytes,
        stride,
        vertex_count: 6,
        attributes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shader::model::*;

    fn pipeline() -> PipelineInput {
        super::super::frontend::prepare(&SourceProgram{
            label:"original upload geometry".into(),
            vertex:"attribute vec3 a_Position; attribute vec2 a_TexCoord; varying vec2 uv;void main(){gl_Position=vec4(a_Position,1.0);uv=a_TexCoord;}".into(),
            fragment:"varying vec2 uv;void main(){gl_FragColor=vec4(uv,0.5,1.0);}".into(),
            material_constants:BTreeMap::new(),override_constants:BTreeMap::new(),material_combos:BTreeMap::new(),override_combos:BTreeMap::new(),material_textures:BTreeMap::new(),override_textures:BTreeMap::new(),closure:Vec::new(),scripted_constants:Default::default(),
        }).unwrap()
    }

    fn texture(levels: u32, filter: crate::TextureFilter) -> MaterialTexture {
        let side = 1u32 << (levels - 1);
        let mips: Vec<_> = (0..levels)
            .map(|level| {
                let side = (side >> level).max(1);
                crate::MaterialLevel {
                    width: side,
                    height: side,
                    bytes: vec![83; (side * side * 4) as usize],
                }
            })
            .collect();
        MaterialTexture {
            texels: crate::TexelLayout::Rgba8,
            info: crate::TextureInfo {
                storage: [side, side],
                logical: [side, side],
                flags: 2,
                sampling: crate::TextureSampling {
                    address: crate::TextureAddress::ClampToEdge,
                    mag: filter,
                    min: filter,
                    mip: filter,
                },
                mip_extents: mips.iter().map(|m| [m.width, m.height]).collect(),
            },
            mips,
        }
    }

    #[test]
    fn native_r8_material_charges_one_byte_per_texel_and_passes_sampler_validation() {
        let mut data = b"TEXV0005\0TEXI0001\0".to_vec();
        for word in [9u32, 2, 2, 2, 2, 2, 0] {
            data.extend_from_slice(&word.to_le_bytes());
        }
        data.extend_from_slice(b"TEXB0001\0");
        for word in [1u32, 1, 2, 2, 4] {
            data.extend_from_slice(&word.to_le_bytes());
        }
        data.extend_from_slice(&[8, 41, 127, 191]);
        let limits = crate::Limits {
            scene_decoded_bytes: 13,
            ..crate::Limits::default()
        };
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let assets = Assets::open(root, None, limits).unwrap();
        let mut budget = 10;
        assert!(decode_texture_bytes(&assets, &data, "mask.tex", &mut budget, None).is_err());
        assert_eq!(budget, 10, "refused texture leaves the budget unchanged");
        budget = 9;
        let texture = decode_texture_bytes(&assets, &data, "mask.tex", &mut budget, None).unwrap();
        assert_eq!(budget, 13);
        assert_eq!(texture.texels, crate::TexelLayout::R8);

        let mut pipeline = pipeline();
        pipeline.samplers = vec![SamplerBinding {
            slot: 1,
            texture_binding: 4,
            sampler_binding: 5,
            stages: vec![Stage::Fragment],
            asset: Some("mask".into()),
        }];
        let textures = BTreeMap::from([(1, PassTexture::Asset(texture))]);
        let policies = sampling_policies(&pipeline, &textures, [2, 2], "mask.tex").unwrap();
        assert_eq!(policies[0].storage, [2, 2]);
    }

    #[test]
    fn typed_policies_preserve_current_image_and_six_or_seven_mip_asset_levels() {
        let mut pipeline = pipeline();
        pipeline.samplers = vec![
            SamplerBinding {
                slot: 0,
                texture_binding: 2,
                sampler_binding: 3,
                stages: vec![Stage::Fragment],
                asset: None,
            },
            SamplerBinding {
                slot: 3,
                texture_binding: 8,
                sampler_binding: 9,
                stages: vec![Stage::Fragment],
                asset: Some("first-party-chain".into()),
            },
        ];
        for levels in [6, 7] {
            let asset = texture(levels, crate::TextureFilter::Linear);
            let sampling = asset.info.sampling;
            let textures = BTreeMap::from([
                (0, PassTexture::CurrentImage(sampling)),
                (3, PassTexture::Asset(asset)),
            ]);
            let policies = sampling_policies(&pipeline, &textures, [17, 13], "test").unwrap();
            assert_eq!(policies[0].mip_count, 1);
            assert_eq!(policies[1].mip_count, levels);
            assert_eq!(policies[1].storage, [1 << (levels - 1); 2]);
            let PassTexture::Asset(asset) = &textures[&3] else {
                unreachable!()
            };
            assert_eq!(asset.mips.len(), levels as usize);
            assert_eq!(asset.info.mip_extents.last(), Some(&[1, 1]));
        }
    }

    #[test]
    fn typed_one_mip_asset_keeps_filter_and_exact_sparse_binding_plan() {
        let mut pipeline = pipeline();
        pipeline.samplers = vec![SamplerBinding {
            slot: 3,
            texture_binding: 8,
            sampler_binding: 9,
            stages: vec![Stage::Fragment],
            asset: Some("first-party-mask".into()),
        }];
        for (texture_filter, expected) in [
            (crate::TextureFilter::Linear, SamplingFilter::Linear),
            (crate::TextureFilter::Nearest, SamplingFilter::Nearest),
        ] {
            let textures = BTreeMap::from([(3, PassTexture::Asset(texture(1, texture_filter)))]);
            let policies = sampling_policies(&pipeline, &textures, [17, 13], "test").unwrap();
            let policy = &policies[0];
            assert_eq!((policy.texture_binding, policy.sampler_binding), (8, 9));
            assert_eq!(policy.mip_count, 1);
            assert_eq!(
                (policy.mag, policy.min, policy.mip),
                (expected, expected, expected)
            );
        }
        let textures = BTreeMap::from([(
            3,
            PassTexture::Asset(texture(1, crate::TextureFilter::Linear)),
        )]);
        pipeline.samplers[0].texture_binding = 2;
        assert!(sampling_policies(&pipeline, &textures, [17, 13], "test").is_err());
    }

    #[test]
    fn explicit_geometry_is_top_left_uv_and_unknown_vertex_semantics_refuse() {
        let mut pipeline = pipeline();
        let geometry = geometry(
            &pipeline,
            &BTreeMap::new(),
            [17, 13],
            PassContext::Effect,
            false,
            "test",
        )
        .unwrap();
        assert_eq!(geometry.vertex_count, 6);
        let uv = pipeline
            .attributes
            .iter()
            .find(|f| f.name == "a_TexCoord")
            .unwrap();
        let uv = geometry
            .attributes
            .iter()
            .find(|f| f.location == uv.location)
            .unwrap();
        assert_eq!(
            &geometry.bytes[uv.offset as usize..uv.offset as usize + 8],
            &[0; 8]
        );
        assert_eq!(geometry.bytes.len() as u64, geometry.stride * 6);
        pipeline.attributes[0].name = "unsupported_extra_attribute".into();
        assert!(matches!(
            super::geometry(
                &pipeline,
                &BTreeMap::new(),
                [17, 13],
                PassContext::Effect,
                false,
                "test"
            ),
            Err(ContentError::Unsupported { .. })
        ));
    }

    #[test]
    fn builtin_uploads_are_typed_and_runtime_time_offsets_are_explicit() {
        let mut pipeline = pipeline();
        pipeline.uniform_blocks = vec![UniformBlock {
            stage: Stage::Fragment,
            binding: 1,
            byte_len: 32,
            fields: vec![
                UniformField {
                    name: "g_Time".into(),
                    ty: ValueType::Float,
                    array_len: 1,
                    offset: 0,
                    material: None,
                    value: None,
                },
                UniformField {
                    name: "g_Texture0Resolution".into(),
                    ty: ValueType::Vec4,
                    array_len: 1,
                    offset: 16,
                    material: None,
                    value: None,
                },
            ],
        }];
        let sampling = crate::TextureSampling {
            address: crate::TextureAddress::Repeat,
            mag: crate::TextureFilter::Nearest,
            min: crate::TextureFilter::Nearest,
            mip: crate::TextureFilter::Nearest,
        };
        let textures = BTreeMap::from([(0, PassTexture::CurrentImage(sampling))]);
        let uploads = uniforms(
            &pipeline,
            &textures,
            [17, 13],
            PassContext::Effect,
            None,
            "test",
        )
        .unwrap();
        assert_eq!(uploads[0].time_offsets, [0]);
        let resolution: Vec<f32> = uploads[0].bytes[16..32]
            .as_chunks::<4>()
            .0
            .iter()
            .map(|v| f32::from_le_bytes(*v))
            .collect();
        assert_eq!(resolution, [17.0, 13.0, 17.0, 13.0]);
        pipeline.uniform_blocks[0].fields[0].ty = ValueType::Vec4;
        assert!(matches!(
            uniforms(
                &pipeline,
                &textures,
                [17, 13],
                PassContext::Effect,
                None,
                "test"
            ),
            Err(ContentError::Unsupported { .. })
        ));
    }

    #[test]
    fn effect_user_alpha_slider_is_authored_but_unbound_user_alpha_stays_refused() {
        let mut pipeline = pipeline();
        pipeline.uniform_blocks = vec![UniformBlock {
            stage: Stage::Fragment,
            binding: 1,
            byte_len: 16,
            fields: vec![UniformField {
                name: "g_UserAlpha".into(),
                ty: ValueType::Float,
                array_len: 1,
                offset: 0,
                material: Some("alpha".into()),
                value: Some(ConstantValue::Float(0.375)),
            }],
        }];
        let host = Some([1.0, 1.0, 1.0, 0.5]);
        let uploads = uniforms(
            &pipeline,
            &BTreeMap::new(),
            [4, 4],
            PassContext::Effect,
            host,
            "t",
        )
        .unwrap();
        assert_eq!(uploads[0].bytes[..4], 0.375f32.to_le_bytes());
        // Without a material key it is the unconfirmed object builtin: refused.
        pipeline.uniform_blocks[0].fields[0].material = None;
        assert!(
            uniforms(
                &pipeline,
                &BTreeMap::new(),
                [4, 4],
                PassContext::Effect,
                host,
                "t"
            )
            .is_err()
        );
    }

    fn single_field(
        ty: ValueType,
        name: &str,
        material: Option<&str>,
        value: Option<ConstantValue>,
    ) -> PipelineInput {
        let mut pipeline = pipeline();
        pipeline.uniform_blocks = vec![UniformBlock {
            stage: Stage::Vertex,
            binding: 1,
            byte_len: 64,
            fields: vec![UniformField {
                name: name.into(),
                ty,
                array_len: 1,
                offset: 0,
                material: material.map(Into::into),
                value,
            }],
        }];
        pipeline
    }

    fn floats(bytes: &[u8]) -> Vec<f32> {
        bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|chunk| f32::from_le_bytes(*chunk))
            .collect()
    }

    #[test]
    fn base_user_alpha_is_object_alpha_over_material_constant() {
        // Decision `shaders/user-alpha-host-priority`: like the engine's genericimage2, base UserAlpha carries
        // the object's alpha; the material constant does not override it.
        let pipeline = single_field(
            ValueType::Float,
            "g_UserAlpha",
            Some("Alpha"),
            Some(ConstantValue::Float(0.52)),
        );
        let host = Some([1.0, 1.0, 1.0, 0.25]);
        let uploads = uniforms(
            &pipeline,
            &BTreeMap::new(),
            [4, 4],
            PassContext::Base,
            host,
            "t",
        )
        .unwrap();
        assert_eq!(uploads[0].bytes[..4], 0.25f32.to_le_bytes());
        assert!(uploads[0].host_values.is_empty());
        // Without a material key the base builtin binds the same object alpha.
        let pipeline = single_field(ValueType::Float, "g_UserAlpha", None, None);
        let uploads = uniforms(
            &pipeline,
            &BTreeMap::new(),
            [4, 4],
            PassContext::Base,
            host,
            "t",
        )
        .unwrap();
        assert_eq!(uploads[0].bytes[..4], 0.25f32.to_le_bytes());
        // A wrong type stays an explicit refusal.
        let pipeline = single_field(ValueType::Vec2, "g_UserAlpha", None, None);
        assert!(
            uniforms(
                &pipeline,
                &BTreeMap::new(),
                [4, 4],
                PassContext::Base,
                host,
                "t"
            )
            .is_err()
        );
    }

    #[test]
    fn parallax_position_is_a_renderer_owned_vec2_packed_at_centre() {
        for (context, host) in [
            (PassContext::Effect, None),
            (PassContext::Effect, Some([1.0; 4])),
            (PassContext::Base, Some([1.0; 4])),
        ] {
            let pipeline = single_field(ValueType::Vec2, "g_ParallaxPosition", None, None);
            let uploads =
                uniforms(&pipeline, &BTreeMap::new(), [4, 4], context, host, "t").unwrap();
            assert_eq!(floats(&uploads[0].bytes[..8]), [0.5, 0.5]);
            assert_eq!(
                uploads[0].host_values,
                [crate::HostUniform {
                    offset: 0,
                    kind: crate::HostUniformKind::ParallaxPosition,
                }]
            );
        }
        // A material-keyed field of the same name is an authored constant.
        let pipeline = single_field(
            ValueType::Vec2,
            "g_ParallaxPosition",
            Some("p"),
            Some(ConstantValue::Floats(vec![0.25, 0.75])),
        );
        let uploads = uniforms(
            &pipeline,
            &BTreeMap::new(),
            [4, 4],
            PassContext::Effect,
            None,
            "t",
        )
        .unwrap();
        assert_eq!(floats(&uploads[0].bytes[..8]), [0.25, 0.75]);
        assert!(uploads[0].host_values.is_empty());
        // A wrong type is refused, never silently zero.
        let pipeline = single_field(ValueType::Vec3, "g_ParallaxPosition", None, None);
        assert!(
            uniforms(
                &pipeline,
                &BTreeMap::new(),
                [4, 4],
                PassContext::Effect,
                None,
                "t"
            )
            .is_err()
        );
    }

    /// 2866203962 shape: the opacity effect's `alpha` slider (`g_UserAlpha`
    /// with a material key) driven by a script; a base `g_UserAlpha` stays host.
    #[test]
    fn script_drives_an_effect_user_alpha_constant_but_not_a_base_one() {
        let pipeline = single_field(
            ValueType::Float,
            "g_UserAlpha",
            Some("alpha"),
            Some(ConstantValue::Float(1.0)),
        );
        let field = &pipeline.uniform_blocks[0].fields[0];
        let owner = crate::ScriptOwner::Effect { effect: 0, pass: 0 };
        let scripted = scripted_uniform(field, "alpha", owner, PassContext::Effect, "t").unwrap();
        assert_eq!((scripted.offset, scripted.components), (0, 1));
        assert!(scripted_uniform(field, "alpha", owner, PassContext::Base, "t").is_err());
        let color = single_field(
            ValueType::Float,
            "g_Alpha",
            Some("a"),
            Some(ConstantValue::Float(1.0)),
        );
        assert!(
            scripted_uniform(
                &color.uniform_blocks[0].fields[0],
                "a",
                owner,
                PassContext::Effect,
                "t"
            )
            .is_err()
        );
    }

    #[test]
    fn mvp_inverse_inverts_the_prepared_projection() {
        let base = projection(PassContext::Base, [8, 4]);
        let inverse = invert(&base).unwrap();
        // Column-major product inverse·base is the identity.
        for row in 0..4 {
            for col in 0..4 {
                let value: f32 = (0..4)
                    .map(|k| inverse[k * 4 + row] * base[col * 4 + k])
                    .sum();
                let expected = if row == col { 1.0 } else { 0.0 };
                assert!((value - expected).abs() < 1e-6, "{row},{col}: {value}");
            }
        }
        assert_eq!(invert(&IDENTITY), Some(IDENTITY));
        assert_eq!(invert(&[0.0; 16]), None);
        let pipeline = single_field(
            ValueType::Mat4,
            "g_ModelViewProjectionMatrixInverse",
            None,
            None,
        );
        let uploads = uniforms(
            &pipeline,
            &BTreeMap::new(),
            [4, 4],
            PassContext::Effect,
            None,
            "t",
        )
        .unwrap();
        // The effect MVP maps source pixels to clip (decision `scene/single-pass-effect-quad`); its
        // inverse maps clip back to pixels.
        assert_eq!(
            floats(&uploads[0].bytes[..64]),
            [
                2., 0., 0., 0., 0., 2., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1.
            ]
        );
    }

    #[test]
    fn texel_size_builtins_are_renderer_owned_vec2() {
        for (name, kind) in [
            ("g_PointerPosition", crate::HostUniformKind::PointerPosition),
            ("g_TexelSize", crate::HostUniformKind::TexelSize),
            ("g_TexelSizeHalf", crate::HostUniformKind::TexelSizeHalf),
        ] {
            let pipeline = single_field(ValueType::Vec2, name, None, None);
            let uploads = uniforms(
                &pipeline,
                &BTreeMap::new(),
                [4, 4],
                PassContext::Effect,
                None,
                "t",
            )
            .unwrap();
            assert_eq!(
                uploads[0].host_values,
                [crate::HostUniform { offset: 0, kind }]
            );
            let wrong = single_field(ValueType::Vec4, name, None, None);
            assert!(
                uniforms(
                    &wrong,
                    &BTreeMap::new(),
                    [4, 4],
                    PassContext::Effect,
                    None,
                    "t"
                )
                .is_err()
            );
        }
    }

    #[test]
    fn layer_model_matrix_is_a_renderer_owned_mat4_packed_as_identity() {
        let pipeline = single_field(ValueType::Mat4, "g_LayerModelMatrix", None, None);
        let uploads = uniforms(
            &pipeline,
            &BTreeMap::new(),
            [4, 4],
            PassContext::Effect,
            None,
            "t",
        )
        .unwrap();
        assert_eq!(floats(&uploads[0].bytes[..64]), IDENTITY);
        assert_eq!(
            uploads[0].host_values,
            [crate::HostUniform {
                offset: 0,
                kind: crate::HostUniformKind::LayerModelMatrix,
            }]
        );
        let pipeline = single_field(ValueType::Mat3, "g_LayerModelMatrix", None, None);
        assert!(
            uniforms(
                &pipeline,
                &BTreeMap::new(),
                [4, 4],
                PassContext::Effect,
                None,
                "t"
            )
            .is_err()
        );
    }

    #[test]
    fn effect_texture_projection_matrices_are_identity() {
        for name in [
            "g_EffectTextureProjectionMatrix",
            "g_EffectTextureProjectionMatrixInverse",
        ] {
            let pipeline = single_field(ValueType::Mat4, name, None, None);
            let uploads = uniforms(
                &pipeline,
                &BTreeMap::new(),
                [4, 4],
                PassContext::Effect,
                None,
                "t",
            )
            .unwrap();
            assert_eq!(floats(&uploads[0].bytes[..64]), IDENTITY);
            assert!(uploads[0].host_values.is_empty());
        }
    }

    fn raw() -> RawImageSource {
        RawImageSource::new(
            crate::RawImage::Static(crate::DecodedImage {
                width: 3,
                height: 2,
                rgba: vec![83; 24],
            }),
            crate::TextureSampling {
                address: crate::TextureAddress::Repeat,
                mag: crate::TextureFilter::Linear,
                min: crate::TextureFilter::Linear,
                mip: crate::TextureFilter::Linear,
            },
        )
    }

    #[test]
    fn raw_binding_policy_uses_actual_canvas_one_mip_full_base_uv_and_refuses_effect_slot_zero() {
        let mut plan = pipeline();
        plan.samplers = vec![SamplerBinding {
            slot: 3,
            texture_binding: 8,
            sampler_binding: 9,
            stages: vec![Stage::Fragment],
            asset: Some("a-renamed-first-party-resource".into()),
        }];
        let source = raw();
        // Independent binding ownership shares immutable pixels, not texture policy.
        let mut textures = BTreeMap::from([(3, PassTexture::Raw(source.clone()))]);
        let policy = sampling_policies(&plan, &textures, [17, 13], "raw")
            .unwrap()
            .remove(0);
        assert_eq!(policy.storage, [3, 2]);
        assert_eq!(policy.mip_count, 1);
        assert_eq!(policy.address_u, SamplingAddress::Repeat);
        assert_eq!(policy.address_v, SamplingAddress::Repeat);
        let nearest = source.with_sampling(crate::TextureSampling {
            address: crate::TextureAddress::ClampToEdge,
            mag: crate::TextureFilter::Nearest,
            min: crate::TextureFilter::Nearest,
            mip: crate::TextureFilter::Nearest,
        });
        textures.insert(3, PassTexture::Raw(nearest));
        let policy = sampling_policies(&plan, &textures, [17, 13], "raw")
            .unwrap()
            .remove(0);
        assert_eq!(policy.mag, SamplingFilter::Nearest);
        assert_eq!(policy.address_u, SamplingAddress::ClampToEdge);
        let textures = BTreeMap::from([(0, PassTexture::Raw(source))]);
        let data = geometry(&plan, &textures, [17, 13], PassContext::Base, false, "raw").unwrap();
        let location = plan
            .attributes
            .iter()
            .find(|field| field.name == "a_TexCoord")
            .unwrap()
            .location;
        let offset = data
            .attributes
            .iter()
            .find(|field| field.location == location)
            .unwrap()
            .offset as usize;
        for (vertex, expected) in [[0., 0.], [0., 1.], [1., 0.], [1., 0.], [0., 1.], [1., 1.]]
            .iter()
            .enumerate()
        {
            let start = vertex * data.stride as usize + offset;
            let uv: Vec<_> = data.bytes[start..start + 8]
                .as_chunks::<4>()
                .0
                .iter()
                .map(|value| f32::from_le_bytes(*value))
                .collect();
            assert_eq!(
                uv, *expected,
                "raw Base vertex {vertex} uses full actualcanvas UV"
            );
        }
        assert!(
            geometry(
                &plan,
                &textures,
                [17, 13],
                PassContext::Effect,
                false,
                "raw"
            )
            .is_err()
        );
        let malformed = RawImageSource::new(
            crate::RawImage::Static(crate::DecodedImage {
                width: 3,
                height: 2,
                rgba: vec![0; 23],
            }),
            raw().sampling(),
        );
        assert!(raw_storage(&malformed, "raw").is_err());
    }

    #[test]
    fn only_raw_resource_resolution_overrides_legacy_authored_defaults_not_clock_tex_or_current() {
        let mut plan = pipeline();
        plan.uniform_blocks = vec![UniformBlock {
            stage: Stage::Fragment,
            binding: 1,
            byte_len: 32,
            fields: vec![
                UniformField {
                    name: "g_Time".into(),
                    ty: ValueType::Float,
                    array_len: 1,
                    offset: 0,
                    material: None,
                    value: Some(ConstantValue::Float(0.75)),
                },
                UniformField {
                    name: "g_Texture3Resolution".into(),
                    ty: ValueType::Vec4,
                    array_len: 1,
                    offset: 16,
                    material: None,
                    value: Some(ConstantValue::Floats(vec![999.; 4])),
                },
            ],
        }];
        let sampling = raw().sampling();
        for (resource, expected) in [
            (PassTexture::Raw(raw()), [3., 2., 3., 2.]),
            (
                PassTexture::Asset(texture(1, crate::TextureFilter::Linear)),
                [999.; 4],
            ),
            (PassTexture::CurrentImage(sampling), [999.; 4]),
        ] {
            let textures = BTreeMap::from([(3, resource)]);
            let values =
                uniforms(&plan, &textures, [17, 13], PassContext::Effect, None, "raw").unwrap();
            assert_eq!(
                values[0].time_offsets,
                Vec::<u32>::new(),
                "legacy authored clock upload policy"
            );
            assert_eq!(
                f32::from_le_bytes(values[0].bytes[..4].try_into().unwrap()),
                0.75
            );
            let actual: Vec<_> = values[0].bytes[16..32]
                .as_chunks::<4>()
                .0
                .iter()
                .map(|v| f32::from_le_bytes(*v))
                .collect();
            assert_eq!(actual, expected);
        }
    }
    #[test]
    fn local_reads_use_each_version_extent_and_preserve_explicit_legacy_defaults() {
        let mut plan = pipeline();
        plan.samplers = [0, 2]
            .into_iter()
            .map(|slot| SamplerBinding {
                slot,
                texture_binding: 2 + slot * 2,
                sampler_binding: 3 + slot * 2,
                stages: vec![Stage::Fragment],
                asset: Some("local-definition-binding".into()),
            })
            .collect();
        plan.uniform_blocks = vec![UniformBlock {
            stage: Stage::Fragment,
            binding: 1,
            byte_len: 32,
            fields: [0, 2]
                .into_iter()
                .enumerate()
                .map(|(i, slot)| UniformField {
                    name: format!("g_Texture{slot}Resolution"),
                    ty: ValueType::Vec4,
                    array_len: 1,
                    offset: i as u32 * 16,
                    material: None,
                    value: None,
                })
                .collect(),
        }];
        let sampling = raw().sampling();
        let textures = BTreeMap::from([
            (
                0,
                PassTexture::LocalTarget {
                    id: crate::LocalTargetId {
                        scope: 1,
                        version: 3,
                    },
                    extent: [2, 1],
                    sampling,
                    anisotropy: 8,
                },
            ),
            (
                2,
                PassTexture::LocalTarget {
                    id: crate::LocalTargetId {
                        scope: 1,
                        version: 0,
                    },
                    extent: [7, 5],
                    sampling,
                    anisotropy: 1,
                },
            ),
        ]);
        let context = PassContext::LocalEffect(LocalPass {
            scope: 1,
            draw: 3,
            ingress_extent: [7, 5],
            output_sampling: sampling,
            pixel_quad: false,
        });
        let policies = sampling_policies(&plan, &textures, [4, 4], "effect pass3").unwrap();
        assert_eq!(policies[0].storage, [2, 1]);
        assert_eq!(policies[1].storage, [7, 5]);
        assert!(policies.iter().all(|policy| policy.mip_count == 1));
        let values = uniforms(&plan, &textures, [4, 4], context, None, "effect pass3").unwrap();
        let read = |values: &[PreparedUniform]| {
            values[0]
                .bytes
                .as_chunks::<4>()
                .0
                .iter()
                .map(|v| f32::from_le_bytes(*v))
                .collect::<Vec<_>>()
        };
        assert_eq!(read(&values), [2., 1., 2., 1., 7., 5., 7., 5.]);
        plan.uniform_blocks[0].fields[0].value = Some(ConstantValue::Floats(vec![999.; 4]));
        let values = uniforms(&plan, &textures, [4, 4], context, None, "effect pass3").unwrap();
        assert_eq!(
            read(&values),
            [999., 999., 999., 999., 7., 5., 7., 5.],
            "no blanket rewrite of legacy material defaults"
        );
    }
}

#[cfg(test)]
#[path = "base_tests.rs"]
mod base_tests;

#[cfg(test)]
#[path = "unlit_tests.rs"]
mod unlit_tests;

#[cfg(test)]
#[path = "compat_tests.rs"]
mod compat_tests;
