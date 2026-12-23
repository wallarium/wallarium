//! Prepared authored WGSL passes. Source normalization/compilation belongs to the
//! content worker; frame execution only uploads prepared clock offsets and draws.

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
};

use wlr_content::{
    AuthoredPass, DecodedImage, ImageEffect, ImageSource, LocalHistoryId, LocalTargetId,
    MaterialLevel, MaterialTexture, MediaThumbnailKind, PassAttribute, PassContext, PassTexture,
    RawImageSource, SceneImage, SourceCopy, TexelLayout, TextureAddress, TextureFilter,
    TextureInfo, TextureSampling,
    shader::{
        compiler,
        model::{
            CompiledProgram, CompiledStage, CompilerRoute, ReflectedBinding, ReflectedMember,
            Stage, ValueType,
        },
    },
};

use super::{
    EntryPoint, Gpu, ImageTarget, Pipeline, RenderError, begin_timed_pass, effect_cache,
    pipeline_builds::{Builds, BuiltPipeline},
    preparation::buffer_init,
    scene_thumbnails, timed_image,
};

#[path = "scratch_targets.rs"]
mod scratch_targets;
pub(super) use scratch_targets::Plan as ScratchPlan;

/// The preparation stage errors of authored passes are reported under.
pub(super) const STAGE: &str = "authored";

fn input(reason: impl Into<String>) -> RenderError {
    RenderError::Input(reason.into())
}

fn add(total: &mut u64, bytes: u64) -> Result<(), RenderError> {
    *total = total
        .checked_add(bytes)
        .ok_or_else(|| input("authored resource reservation overflow"))?;
    Ok(())
}

fn pixel_count(size: [u32; 2]) -> Result<u64, RenderError> {
    if size.contains(&0) || size.iter().any(|side| *side > super::MAX_TEXTURE_SIDE) {
        return Err(input("authored texture extent exceeds renderer profile"));
    }
    Ok(u64::from(size[0]) * u64::from(size[1]))
}

pub(super) fn rgba_bytes(size: [u32; 2]) -> Result<u64, RenderError> {
    Ok(pixel_count(size)? * 4)
}

pub(super) fn texture_level_bytes(
    format: wgpu::TextureFormat,
    size: [u32; 2],
) -> Result<u64, RenderError> {
    pixel_count(size)?;
    let (block_width, block_height) = format.block_dimensions();
    let block_bytes = format
        .block_copy_size(None)
        .ok_or_else(|| input("cannot size a texture level with no single color block size"))?;
    Ok(u64::from(size[0].div_ceil(block_width))
        * u64::from(size[1].div_ceil(block_height))
        * u64::from(block_bytes))
}

fn rgba_level(image: &DecodedImage) -> ([u32; 2], &[u8]) {
    ([image.width, image.height], &image.rgba)
}

pub(super) fn material_level(mip: &MaterialLevel) -> ([u32; 2], &[u8]) {
    ([mip.width, mip.height], &mip.bytes)
}

pub(super) fn material_bytes(texture: &MaterialTexture, bc: bool) -> Result<u64, RenderError> {
    material_upload_bytes(texture, false, bc)
}

pub(super) fn material_upload_bytes(
    texture: &MaterialTexture,
    red_only: bool,
    bc: bool,
) -> Result<u64, RenderError> {
    mip_chain_bytes(
        &texture.info,
        texture.mips.iter().map(material_level),
        texture.texels,
        red_only,
        bc,
    )
}

/// Particle atlas pages and normals are decoded as RGBA8.
pub(super) fn rgba_material_bytes(texture: &MaterialTexture) -> Result<u64, RenderError> {
    if texture.texels != TexelLayout::Rgba8 {
        return Err(input("expected RGBA8 material mip layout"));
    }
    material_bytes(texture, false)
}

fn mip_chain_bytes<'a>(
    info: &TextureInfo,
    levels: impl Iterator<Item = ([u32; 2], &'a [u8])>,
    texels: TexelLayout,
    red_only: bool,
    bc: bool,
) -> Result<u64, RenderError> {
    pixel_count(info.storage)?;
    if info.logical.contains(&0)
        || info.logical[0] > info.storage[0]
        || info.logical[1] > info.storage[1]
        || info.mip_extents.is_empty()
        || info.mip_extents.len() > 16
    {
        return Err(input("invalid authored logical/storage/mip metadata"));
    }
    let mut bytes = 0;
    let mut count = 0;
    let upload_layout = upload_texels(texels, info.storage, red_only, bc);
    for (level, (extent, pixels)) in levels.enumerate() {
        let expected = [
            (info.storage[0] >> level).max(1),
            (info.storage[1] >> level).max(1),
        ];
        if level >= info.mip_extents.len()
            || info.mip_extents[level] != expected
            || extent != expected
            || Some(pixels.len() as u64) != texels.level_bytes(expected)
        {
            return Err(input(
                "authored mip bytes/extents disagree with exact upload metadata",
            ));
        }
        let level_bytes = upload_layout
            .level_bytes(expected)
            .ok_or_else(|| input("authored upload byte count overflow"))?;
        add(&mut bytes, level_bytes)?;
        count += 1;
    }
    let full_chain = 32 - info.storage[0].max(info.storage[1]).leading_zeros();
    if count != info.mip_extents.len() || count > full_chain as usize {
        return Err(input("authored mip count disagrees with uploaded chain"));
    }
    Ok(bytes)
}

fn rgba_source_level<'a>(
    image: &'a DecodedImage,
    copy: &SourceCopy,
) -> Result<([u32; 2], &'a [u8]), RenderError> {
    if copy.texels != TexelLayout::Rgba8 {
        return Err(input("decoded source copy requires RGBA8 mip layout"));
    }
    Ok(rgba_level(image))
}

pub(super) fn source_level<'a>(
    source: &'a ImageSource,
    copy: &SourceCopy,
) -> Result<([u32; 2], &'a [u8]), RenderError> {
    match source {
        ImageSource::Texture(image) => rgba_source_level(image, copy),
        ImageSource::TextureWithInfo { image, .. } => Ok(material_level(image)),
        ImageSource::Raw(_) | ImageSource::AuthoredBase(_) | ImageSource::Video(_) => {
            Err(input("source copy requires an immutable texture"))
        }
    }
}

pub(super) fn source_bytes(
    level: ([u32; 2], &[u8]),
    copy: &SourceCopy,
    bc: bool,
) -> Result<u64, RenderError> {
    mip_chain_bytes(
        &copy.info,
        std::iter::once(level).chain(copy.additional_mips.iter().map(material_level)),
        copy.texels,
        false,
        bc,
    )
}

/// Initial source sampling uses explicit LOD0. Validate all retained CPU levels
/// and charge only the level sampled by the layer.
pub(super) fn source_upload_bytes(
    level: ([u32; 2], &[u8]),
    copy: &SourceCopy,
    bc: bool,
) -> Result<u64, RenderError> {
    Ok(source_upload_sizes(level, copy, bc)?.1)
}

fn source_upload_sizes(
    level: ([u32; 2], &[u8]),
    copy: &SourceCopy,
    bc: bool,
) -> Result<(u64, u64), RenderError> {
    let full = source_bytes(level, copy, bc)?;
    let mip0 = upload_texels(copy.texels, copy.info.storage, false, bc)
        .level_bytes(level.0)
        .ok_or_else(|| input("authored source upload byte count overflow"))?;
    Ok((full, mip0))
}

const COPY_UNIFORM_BYTES: u64 = std::mem::size_of::<[f32; 4]>() as u64;

pub(super) fn copy_bytes(copy: &SourceCopy) -> Result<u64, RenderError> {
    // One logical target plus the aligned crop-scale uniform.
    rgba_bytes(copy.info.logical)?
        .checked_add(COPY_UNIFORM_BYTES)
        .ok_or_else(|| input("copy reservation overflow"))
}

/// Layout metadata for a native source that already matches its logical canvas.
pub(super) fn identity_source(image: &SceneImage) -> Option<&SourceCopy> {
    match &image.source {
        ImageSource::TextureWithInfo { copy, .. }
            if copy.info.logical == copy.info.storage && copy.additional_mips.is_empty() =>
        {
            Some(copy)
        }
        _ => None,
    }
}

/// Only an immutable native BC source with no readers before compositing can
/// supply the final draw directly. Clamp is relative to its logical extent.
pub(super) fn direct_composite(image: &SceneImage, consumed: bool, bc: bool) -> bool {
    let ImageSource::TextureWithInfo { copy, .. } = &image.source else {
        return false;
    };
    identity_source(image).is_none()
        && !consumed
        && image.puppet.is_none()
        && copy.info.sampling.address == TextureAddress::ClampToEdge
        && upload_texels(copy.texels, copy.info.storage, false, bc).is_block_compressed()
        && image
            .effects
            .iter()
            .all(|effect| matches!(effect, ImageEffect::Tint(tint) if !tint.enabled))
}

pub(super) struct ImagePlan<'a> {
    pub scratch: Option<ScratchPlan>,
    pub source: Option<SourcePath<'a>>,
}

impl<'a> ImagePlan<'a> {
    pub fn new(image: &'a SceneImage, consumed: bool, bc: bool) -> Result<Self, RenderError> {
        let copy = initial_copy(image)?;
        let direct = direct_composite(image, consumed, bc);
        let scratch = ScratchPlan::new(image, copy.filter(|_| !direct))?;
        let source = if let Some(copy) = identity_source(image) {
            Some(SourcePath::Identity(copy))
        } else {
            copy.map(|copy| {
                if direct {
                    SourcePath::Direct(copy)
                } else {
                    SourcePath::Normalize {
                        copy,
                        initialize: matches!(
                            &image.source,
                            ImageSource::Texture(_) | ImageSource::TextureWithInfo { .. }
                        ) && scratch.as_ref().is_some_and(ScratchPlan::copy_retained),
                    }
                }
            })
        };
        Ok(Self { scratch, source })
    }
}

#[derive(Clone, Copy)]
pub(super) enum SourcePath<'a> {
    Identity(&'a SourceCopy),
    Direct(&'a SourceCopy),
    Normalize {
        copy: &'a SourceCopy,
        initialize: bool,
    },
}

impl<'a> SourcePath<'a> {
    pub fn metadata(self) -> &'a SourceCopy {
        match self {
            Self::Identity(copy) | Self::Direct(copy) | Self::Normalize { copy, .. } => copy,
        }
    }

    pub fn reservation(
        self,
        source: &ImageSource,
        bc: bool,
    ) -> Result<SourceReservation, RenderError> {
        let copy = self.metadata();
        let (full, mip0) = source_upload_sizes(source_level(source, copy)?, copy, bc)?;
        let mut bytes = SourceReservation {
            upload: mip0,
            unused_mips: full - mip0,
            ..Default::default()
        };
        if let Self::Normalize { copy, initialize } = self {
            bytes.target = copy_bytes(copy)? - COPY_UNIFORM_BYTES;
            if initialize {
                bytes.upload = 0;
                bytes.retired_upload = mip0;
            } else {
                bytes.copy_uniform = COPY_UNIFORM_BYTES;
            }
        }
        Ok(bytes)
    }
}

/// Storage charged before scratch reuse, with a separate one-shot COPY peak.
#[derive(Default)]
pub(super) struct SourceReservation {
    pub upload: u64,
    pub target: u64,
    pub retired_upload: u64,
    pub unused_mips: u64,
    copy_uniform: u64,
}

impl SourceReservation {
    pub fn retained_bytes(&self) -> u64 {
        self.upload + self.target + self.copy_uniform
    }

    pub fn initialization_extra(&self) -> u64 {
        // The COPY uniform retires along with the upload after initialization.
        if self.retired_upload == 0 {
            0
        } else {
            self.retired_upload + COPY_UNIFORM_BYTES
        }
    }
}

#[path = "local_targets.rs"]
mod local_targets;
#[cfg(test)]
pub(super) use local_targets::without_anisotropic_filtering;
pub(super) use local_targets::{
    LocalTargets, capabilities as local_capabilities, new_sampler as new_local_sampler,
    output_anisotropy,
};

/// Resample target of a lit base's reflection read plus its native params.
pub(super) fn reflection_bytes(extent: [u32; 2]) -> Result<u64, RenderError> {
    rgba_bytes(extent)?
        .checked_add(std::mem::size_of::<super::Params>() as u64)
        .ok_or_else(|| input("reflection reservation overflow"))
}

/// True when a base reads the prefix resampled under its own quad.
pub(super) fn reads_reflection(pass: &AuthoredPass) -> bool {
    pass.textures
        .values()
        .any(|t| matches!(t, PassTexture::SceneSnapshot(read) if read.layer_reflection))
}

pub(super) fn initial_copy(image: &SceneImage) -> Result<Option<&SourceCopy>, RenderError> {
    local_targets::validate(image)?;
    let mut first = None;
    let identity = identity_source(image);
    let logical_extent = match &image.source {
        ImageSource::Raw(source) => Some(source.extent()),
        ImageSource::Video(binding) => Some(binding.extent()),
        _ => identity.map(|copy| copy.info.logical),
    };
    let has_base = match &image.source {
        ImageSource::Texture(_) | ImageSource::Raw(_) | ImageSource::Video(_) => false,
        ImageSource::TextureWithInfo { copy, .. } => {
            if identity.is_none() {
                first = Some(copy);
            }
            false
        }
        ImageSource::AuthoredBase(base) => {
            if base.context != PassContext::Base || base.source_copy.is_some() {
                return Err(input(
                    "invalid authored base resource context or source reset",
                ));
            }
            true
        }
    };
    let mut seen_authored = has_base;
    for effect in &image.effects {
        if matches!(effect, ImageEffect::Tint(tint) if !tint.enabled) {
            continue;
        }
        let ImageEffect::AuthoredPass(pass) = effect else {
            continue;
        };
        if !matches!(
            pass.context,
            PassContext::Effect | PassContext::LocalEffect(_)
        ) {
            return Err(input(
                "ordered image effect requires Effect resource context",
            ));
        }
        if logical_extent.is_some() && pass.source_copy.is_some() {
            let reason = if identity.is_some() {
                "initial source metadata must not be copied twice"
            } else {
                "raw image is already logical; source copy would reset/crop it"
            };
            return Err(input(reason));
        }
        if !seen_authored {
            // A late-attached SourceCopy is initial preparation metadata, not
            // an operation at this effect's position. The caller inserts this
            // normalization before every native/authored effect exactly once.
            let copy = match (first, pass.source_copy.as_ref()) {
                (Some(_), Some(_)) => {
                    return Err(input("initial source metadata must not be copied twice"));
                }
                (Some(copy), None) | (None, Some(copy)) => copy,
                (None, None) if logical_extent == Some(ingress_extent(pass)) => {
                    seen_authored = true;
                    continue;
                }
                (None, None) => {
                    return Err(input(
                        "initial authored pass lacks explicit source metadata",
                    ));
                }
            };
            if copy.info.logical != ingress_extent(pass) {
                return Err(input(
                    "initial authored ingress must match logical source extent",
                ));
            }
            first = Some(copy);
        } else if pass.source_copy.is_some() {
            return Err(input(
                "a later authored pass must not reset the preceding target",
            ));
        }
        seen_authored = true;
    }
    Ok(first)
}

fn ingress_extent(pass: &AuthoredPass) -> [u32; 2] {
    match pass.context {
        PassContext::LocalEffect(local) => local.ingress_extent,
        _ => pass.output_extent,
    }
}

fn vertex_format(attribute: &PassAttribute) -> Result<wgpu::VertexFormat, RenderError> {
    Ok(match attribute.components {
        1 => wgpu::VertexFormat::Float32,
        2 => wgpu::VertexFormat::Float32x2,
        3 => wgpu::VertexFormat::Float32x3,
        4 => wgpu::VertexFormat::Float32x4,
        _ => return Err(input("authored geometry admits f32 scalars/vectors only")),
    })
}

fn active_stage_bindings(stage: &CompiledStage) -> impl Iterator<Item = &ReflectedBinding> {
    stage.bindings.iter().filter(|binding| binding.active)
}

fn bindings(
    program: &CompiledProgram,
) -> Result<Vec<(&ReflectedBinding, wgpu::ShaderStages)>, RenderError> {
    let mut linked: BTreeMap<u32, (&ReflectedBinding, wgpu::ShaderStages)> = BTreeMap::new();
    for stage in [&program.vertex, &program.fragment] {
        let visibility = match stage.stage {
            Stage::Vertex => wgpu::ShaderStages::VERTEX,
            Stage::Fragment => wgpu::ShaderStages::FRAGMENT,
        };
        for binding in active_stage_bindings(stage) {
            if binding.group != 0 || binding.binding > 65 {
                return Err(input("authored resources require group0/bindings0..65"));
            }
            if let Some((prior, stages)) = linked.get_mut(&binding.binding) {
                if prior.kind != binding.kind
                    || prior.min_size != binding.min_size
                    || prior.members != binding.members
                {
                    return Err(input("authored stage resource layouts disagree"));
                }
                *stages |= visibility;
            } else {
                linked.insert(binding.binding, (binding, visibility));
            }
        }
    }
    Ok(linked.into_values().collect())
}

fn slot_for(pass: &AuthoredPass, binding: &ReflectedBinding) -> Result<u32, RenderError> {
    pass.pipeline
        .samplers
        .iter()
        .find(|slot| match binding.kind.as_str() {
            "texture_2d_float" => slot.texture_binding == binding.binding,
            "sampler_filtering" => slot.sampler_binding == binding.binding,
            _ => false,
        })
        .map(|slot| slot.slot)
        .ok_or_else(|| input("active authored resource absent from sparse slot plan"))
}

pub(super) enum TextureSlotRead {
    Extent,
    Pixels,
}

/// Classifies the active read of a slot across both compiled stages.
pub(super) fn texture_slot_read(pass: &AuthoredPass, slot: u32) -> Option<TextureSlotRead> {
    let mut read = None;
    for binding in [&pass.program.vertex, &pass.program.fragment]
        .into_iter()
        .flat_map(active_stage_bindings)
        .filter(|binding| binding.group == 0)
    {
        match binding.kind.as_str() {
            "texture_2d_float" if slot_for(pass, binding).is_ok_and(|bound| bound == slot) => {
                return Some(TextureSlotRead::Pixels);
            }
            "uniform"
                if binding
                    .members
                    .iter()
                    .any(|member| texture_resolution_slot(member) == Some(slot)) =>
            {
                read = Some(TextureSlotRead::Extent);
            }
            _ => {}
        }
    }
    read
}

fn texture_resolution_slot(member: &ReflectedMember) -> Option<u32> {
    if !member.active || member.ty != "vec4" {
        return None;
    }
    let slot = member
        .name
        .strip_prefix("g_Texture")?
        .strip_suffix("Resolution")?;
    match slot.as_bytes() {
        [digit @ b'0'..=b'9'] => Some(u32::from(*digit - b'0')),
        _ => None,
    }
}

/// Driver-free validation and reservation, called for the whole scene before
/// any renderer resource is allocated. No shader frontend is invoked here.
pub(super) fn reserve(pass: &AuthoredPass, bc: bool) -> Result<u64, RenderError> {
    if pass.context == PassContext::Base && pass.source_copy.is_some() {
        return Err(input("authored base must not copy a preceding target"));
    }
    if pass.program.route != CompilerRoute::NagaGlsl {
        return Err(input("production authored renderer admits routeA only"));
    }
    compiler::admit_gpu(&pass.program).map_err(|error| input(error.to_string()))?;
    let mut bytes = rgba_bytes(pass.output_extent)?;
    let geometry = &pass.geometry;
    if geometry.vertex_count == 0
        || geometry.vertex_count > 4096
        || !geometry.vertex_count.is_multiple_of(3)
        || geometry.stride == 0
        || geometry.stride > 256
        || !geometry.stride.is_multiple_of(4)
        || geometry.attributes.len() > 16
        || geometry
            .stride
            .checked_mul(u64::from(geometry.vertex_count))
            != Some(geometry.bytes.len() as u64)
    {
        return Err(input(
            "authored triangle-list geometry exceeds profile or byte layout",
        ));
    }
    let mut attributes = BTreeMap::new();
    for attribute in &geometry.attributes {
        vertex_format(attribute)?;
        if attribute.location >= 16
            || !attribute.offset.is_multiple_of(4)
            || attribute
                .offset
                .checked_add(u64::from(attribute.components) * 4)
                .is_none_or(|end| end > geometry.stride)
            || attributes.insert(attribute.location, attribute).is_some()
        {
            return Err(input(
                "invalid authored vertex attribute range/alignment/location",
            ));
        }
    }
    for required in &pass.program.vertex.inputs {
        let attribute = attributes
            .get(&required.location)
            .ok_or_else(|| input("missing authored vertex location"))?;
        let ty = if attribute.components == 1 {
            "float".to_owned()
        } else {
            format!("vec{}", attribute.components)
        };
        if ty != required.ty {
            return Err(input(
                "authored vertex type disagrees with prepared float geometry",
            ));
        }
    }
    if pass.program.fragment.outputs.len() != 1
        || pass.program.fragment.outputs[0].location != 0
        || pass.program.fragment.outputs[0].ty != "vec4"
    {
        return Err(input(
            "authored target requires one vec4 fragment output at location0",
        ));
    }
    add(&mut bytes, geometry.bytes.len() as u64)?;
    let mut uniforms = BTreeMap::new();
    if pass.uniforms.len() > 2 || pass.textures.len() > 16 {
        return Err(input("authored resource count exceeds stage profile"));
    }
    for uniform in &pass.uniforms {
        let planned = pass
            .pipeline
            .uniform_blocks
            .iter()
            .find(|block| block.binding == uniform.binding)
            .ok_or_else(|| input("packed authored block absent from source plan"))?;
        if uniform.bytes.is_empty()
            || uniform.bytes.len() > 65536
            || !uniform.bytes.len().is_multiple_of(16)
            || uniform.bytes.len() != planned.byte_len as usize
            || uniforms.insert(uniform.binding, uniform).is_some()
        {
            return Err(input(
                "invalid authored uniform size/alignment/duplicate binding",
            ));
        }
        let mut offsets = BTreeSet::new();
        for &offset in &uniform.time_offsets {
            if !offset.is_multiple_of(4)
                || (offset as usize)
                    .checked_add(4)
                    .is_none_or(|end| end > uniform.bytes.len())
                || !offsets.insert(offset)
            {
                return Err(input("invalid prepared authored clock offset"));
            }
        }
        // Spectrum arrays are disjoint 16-byte-aligned spans, never overlapping a clock.
        let mut spans = BTreeMap::new();
        for audio in &uniform.audio_spectrum {
            let start = audio.offset;
            let end = start.checked_add(audio.bytes());
            if !start.is_multiple_of(wlr_content::AudioSpectrumUniform::STRIDE)
                || end.is_none_or(|end| end as usize > uniform.bytes.len())
                || spans.insert(start, audio.bytes()).is_some()
            {
                return Err(input("invalid prepared authored audio spectrum span"));
            }
        }
        let mut previous_end = 0;
        for (&start, &bytes) in &spans {
            if start < previous_end {
                return Err(input("overlapping prepared authored audio spectrum spans"));
            }
            previous_end = start + bytes;
        }
        if offsets.iter().any(|&offset| {
            spans
                .iter()
                .any(|(&start, &bytes)| (start..start + bytes).contains(&offset))
        }) {
            return Err(input(
                "authored clock offset overlaps an audio spectrum span",
            ));
        }
        // Host scene values: aligned in-bounds spans, disjoint from each other,
        // from every clock scalar and from every spectrum array.
        let mut host_spans = Vec::with_capacity(uniform.host_values.len());
        for host in &uniform.host_values {
            let len = host.kind.bytes();
            let align = if len >= 16 { 16 } else { 8 };
            let start = host.offset;
            let end = start.checked_add(len);
            if !start.is_multiple_of(align)
                || end.is_none_or(|end| end as usize > uniform.bytes.len())
            {
                return Err(input("invalid prepared authored host value span"));
            }
            host_spans.push(start..start + len);
        }
        // Script-driven constants: aligned to their type, same disjointness.
        for scripted in &uniform.scripted {
            let start = scripted.offset;
            let end = start.checked_add(scripted.bytes());
            if !(1..=4).contains(&scripted.components)
                || !start.is_multiple_of(scripted.alignment())
                || end.is_none_or(|end| end as usize > uniform.bytes.len())
            {
                return Err(input("invalid prepared scripted constant span"));
            }
            host_spans.push(start..start + scripted.bytes());
        }
        for animated in &uniform.animated {
            let alignment = match animated.components {
                1 => 4,
                2 => 8,
                3 | 4 => 16,
                _ => return Err(input("invalid prepared animated constant span")),
            };
            let start = animated.offset;
            let len = u32::from(animated.components) * 4;
            let end = start.checked_add(len);
            if !start.is_multiple_of(alignment)
                || end.is_none_or(|end| end as usize > uniform.bytes.len())
            {
                return Err(input("invalid prepared animated constant span"));
            }
            host_spans.push(start..start + len);
        }
        let overlaps =
            |a: &std::ops::Range<u32>, b: &std::ops::Range<u32>| a.start < b.end && b.start < a.end;
        for (index, span) in host_spans.iter().enumerate() {
            if host_spans[..index]
                .iter()
                .any(|other| overlaps(span, other))
                || offsets
                    .iter()
                    .any(|&offset| overlaps(span, &(offset..offset + 4)))
                || spans
                    .iter()
                    .any(|(&start, &bytes)| overlaps(span, &(start..start + bytes)))
            {
                return Err(input("overlapping prepared authored host value span"));
            }
        }
        add(&mut bytes, uniform.bytes.len() as u64)?;
    }
    let mut plan_slots = BTreeSet::new();
    let mut plan_bindings = BTreeSet::new();
    for slot in &pass.pipeline.samplers {
        if slot.slot > 31
            || slot.texture_binding != 2 + slot.slot * 2
            || slot.sampler_binding != 3 + slot.slot * 2
            || !plan_slots.insert(slot.slot)
            || !plan_bindings.insert(slot.texture_binding)
            || !plan_bindings.insert(slot.sampler_binding)
        {
            return Err(input(
                "authored sparse texture plan has inconsistent bindings",
            ));
        }
    }
    for (&slot, texture) in &pass.textures {
        if !plan_slots.contains(&slot) {
            return Err(input("authored texture slot absent from source plan"));
        }
        match texture {
            PassTexture::SceneSnapshot(read) => {
                read.validate().map_err(|e| input(e.to_string()))?;
                // The prefix itself is base slot 0; a lit reflection read is
                // another base slot and owns its layer-sized resample target.
                if pass.context != PassContext::Base || (slot == 0) == read.layer_reflection {
                    return Err(input("scene snapshot outside base slot0"));
                }
                if read.layer_reflection {
                    add(&mut bytes, reflection_bytes(pass.output_extent)?)?;
                }
            }
            PassTexture::CurrentImage(_) if pass.context == PassContext::Base => {
                return Err(input("authored base cannot bind a preceding target"));
            }
            // The producer owns and reserves the storage; this is one more read edge.
            PassTexture::LayerOutput(read) => {
                if slot == 0 {
                    return Err(input("layer output read at slot zero"));
                }
                rgba_bytes(read.extent)?;
            }
            PassTexture::CurrentImage(_) => {}
            PassTexture::LocalHistory {
                id,
                extent,
                sampling,
                anisotropy,
            } => {
                local_targets::sampler_descriptor(*sampling, *anisotropy)?;
                if !matches!(pass.context, PassContext::LocalEffect(local) if local.scope == id.scope && local.draw < 32)
                    || id.target >= 16
                {
                    return Err(input("history outside matching local effect"));
                }
                rgba_bytes(*extent)?;
            }
            PassTexture::LocalTarget {
                id,
                extent,
                sampling,
                anisotropy,
            } => {
                local_targets::sampler_descriptor(*sampling, *anisotropy)?;
                let PassContext::LocalEffect(local) = pass.context else {
                    return Err(input("local target read outside a local effect"));
                };
                if local.draw >= 32 || id.scope != local.scope || id.version > local.draw {
                    return Err(input(
                        "local target read is forward, cross-instance or feedback",
                    ));
                }
                rgba_bytes(*extent)?;
            }
            PassTexture::Asset(_)
            | PassTexture::SharedAsset(_)
            | PassTexture::Raw(_)
            | PassTexture::Video(_)
                if matches!(
                    pass.context,
                    PassContext::Effect | PassContext::LocalEffect(_)
                ) && slot == 0 =>
            {
                return Err(input(
                    "authored effect cannot override preceding target slot zero",
                ));
            }
            asset @ (PassTexture::Asset(_) | PassTexture::SharedAsset(_)) => {
                let texture = asset.asset_texture().expect("matched TEX asset");
                add(&mut bytes, material_bytes(texture, bc)?)?;
            }
            PassTexture::Raw(source) => add(&mut bytes, timed_image::reservation(source)?)?,
            PassTexture::Video(binding) => {
                add(&mut bytes, timed_image::video_reservation(binding)?)?;
            }
        }
    }
    if pass
        .media_thumbnails
        .keys()
        .any(|slot| !pass.textures.contains_key(slot))
    {
        return Err(input("media thumbnail slot has no prepared fallback"));
    }
    for (binding, _) in bindings(&pass.program)? {
        match binding.kind.as_str() {
            "uniform" => {
                let uniform = uniforms
                    .get(&binding.binding)
                    .ok_or_else(|| input("active authored block has no packed bytes"))?;
                if (uniform.bytes.len() as u64) < binding.min_size.unwrap_or(0) {
                    return Err(input("packed authored block shorter than reflected layout"));
                }
            }
            "texture_2d_float" | "sampler_filtering" => {
                if !pass.textures.contains_key(&slot_for(pass, binding)?) {
                    return Err(input("missing active authored sparse texture slot"));
                }
            }
            _ => return Err(input("unsupported active authored resource type")),
        }
    }
    Ok(bytes)
}

fn filter(value: TextureFilter) -> wgpu::FilterMode {
    match value {
        TextureFilter::Nearest => wgpu::FilterMode::Nearest,
        TextureFilter::Linear => wgpu::FilterMode::Linear,
    }
}

pub(super) fn new_sampler(
    gpu: &Gpu,
    sampling: TextureSampling,
) -> Result<wgpu::Sampler, RenderError> {
    checked(gpu, || Ok(sampler(gpu, sampling)))
}

fn sampler(gpu: &Gpu, sampling: TextureSampling) -> wgpu::Sampler {
    sampler_with_request(gpu, sampling).0
}
fn sampler_with_request(
    gpu: &Gpu,
    sampling: TextureSampling,
) -> (wgpu::Sampler, wgpu::SamplerDescriptor<'static>) {
    let request = sampler_descriptor(sampling);
    (gpu.device.create_sampler(&request), request)
}

pub(super) fn sampler_descriptor(sampling: TextureSampling) -> wgpu::SamplerDescriptor<'static> {
    let address = match sampling.address {
        TextureAddress::ClampToEdge => wgpu::AddressMode::ClampToEdge,
        TextureAddress::Repeat => wgpu::AddressMode::Repeat,
    };
    wgpu::SamplerDescriptor {
        label: Some("authored-exact-resource-sampling"),
        address_mode_u: address,
        address_mode_v: address,
        mag_filter: filter(sampling.mag),
        min_filter: filter(sampling.min),
        mipmap_filter: match sampling.mip {
            TextureFilter::Nearest => wgpu::MipmapFilterMode::Nearest,
            TextureFilter::Linear => wgpu::MipmapFilterMode::Linear,
        },
        ..Default::default()
    }
}

pub(super) fn checked<T>(
    gpu: &Gpu,
    prepare: impl FnOnce() -> Result<T, RenderError>,
) -> Result<T, RenderError> {
    crate::preparation::checked(gpu, STAGE, prepare)
}

#[cfg(test)]
fn finish_preparation<T>(
    result: Result<T, RenderError>,
    captured: Option<RenderError>,
) -> Result<T, RenderError> {
    crate::preparation::finish(result, captured)
}

pub(super) fn new_target(gpu: &Gpu, size: [u32; 2]) -> Result<ImageTarget, RenderError> {
    checked(gpu, || {
        ImageTarget::new_scene(gpu, size[0], size[1], wgpu::TextureFormat::Rgba8Unorm)
    })
}

pub(super) fn upload_raw(gpu: &Gpu, source: &RawImageSource) -> Result<ImageTarget, RenderError> {
    timed_image::reservation(source)?;
    checked(gpu, || {
        ImageTarget::upload(gpu, source.frame_at(std::time::Duration::ZERO))
    })
}

pub(super) fn upload_texels(
    texels: TexelLayout,
    storage: [u32; 2],
    red_only: bool,
    bc: bool,
) -> TexelLayout {
    // wgpu requires whole blocks at allocation; smaller mips pad only the copy.
    if texels.is_block_compressed() && bc && storage.into_iter().all(|side| side.is_multiple_of(4))
    {
        return texels;
    }
    match texels {
        TexelLayout::Rgba8 | TexelLayout::Bc1 | TexelLayout::Bc2 | TexelLayout::Bc3 if red_only => {
            TexelLayout::R8
        }
        TexelLayout::Bc1 | TexelLayout::Bc2 | TexelLayout::Bc3 => TexelLayout::Rgba8,
        TexelLayout::Rgba8 | TexelLayout::R8 | TexelLayout::Rg8 => texels,
    }
}

pub(super) fn texture_format(upload_layout: TexelLayout) -> wgpu::TextureFormat {
    match upload_layout {
        TexelLayout::Rgba8 => wgpu::TextureFormat::Rgba8Unorm,
        TexelLayout::R8 => wgpu::TextureFormat::R8Unorm,
        TexelLayout::Rg8 => wgpu::TextureFormat::Rg8Unorm,
        TexelLayout::Bc1 => wgpu::TextureFormat::Bc1RgbaUnorm,
        TexelLayout::Bc2 => wgpu::TextureFormat::Bc2RgbaUnorm,
        TexelLayout::Bc3 => wgpu::TextureFormat::Bc3RgbaUnorm,
    }
}

pub(super) fn upload_copy_layout(
    upload_layout: TexelLayout,
    size: [u32; 2],
) -> (u32, u32, wgpu::Extent3d) {
    let format = texture_format(upload_layout);
    let copy_extent = extent(size).physical_size(format);
    let (_, block_height) = format.block_dimensions();
    // A one-texel-high strip occupies one row of pixels or compressed blocks.
    let bytes_per_row = upload_layout
        .level_bytes([size[0], 1])
        .and_then(|bytes| u32::try_from(bytes).ok())
        .expect("profile-limited texture width fits a copy row in u32");
    (
        bytes_per_row,
        copy_extent.height / block_height,
        copy_extent,
    )
}

pub(super) fn staging_bytes(upload_layout: TexelLayout, size: [u32; 2]) -> u64 {
    let (bytes_per_row, rows, _) = upload_copy_layout(upload_layout, size);
    // Budget for DX12's staging pitch even on backends with tighter rows.
    let alignment = u64::from(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
    let aligned_row = u64::from(bytes_per_row).div_ceil(alignment) * alignment;
    u64::from(rows) * aligned_row
}

fn upload_levels<'a>(
    gpu: &Gpu,
    info: &TextureInfo,
    levels: impl ExactSizeIterator<Item = &'a MaterialLevel>,
    texels: TexelLayout,
    red_only: bool,
) -> Result<ImageTarget, RenderError> {
    upload_level_bytes(gpu, info, levels.map(material_level), texels, red_only)
}

fn upload_level_bytes<'a>(
    gpu: &Gpu,
    info: &TextureInfo,
    levels: impl ExactSizeIterator<Item = ([u32; 2], &'a [u8])>,
    texels: TexelLayout,
    red_only: bool,
) -> Result<ImageTarget, RenderError> {
    let _trace = wlr_content::load_trace::span(wlr_content::load_trace::Phase::GpuTexture);
    let upload_layout = upload_texels(texels, info.storage, red_only, gpu.bc_textures());
    let extract_red = upload_layout == TexelLayout::R8 && texels != TexelLayout::R8;
    let expand_bc = texels.is_block_compressed() && upload_layout != texels;
    let mip_count = levels.len() as u32;
    let texture = gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("authored-exact-mip-chain"),
        size: extent(info.storage),
        mip_level_count: mip_count,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: texture_format(upload_layout),
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    // View exactly the uploaded levels: full authored assets, LOD0-only COPY source.
    let view = texture.create_view(&wgpu::TextureViewDescriptor {
        base_mip_level: 0,
        mip_level_count: Some(mip_count),
        ..Default::default()
    });
    let target = ImageTarget {
        texture,
        view,
        source_uploads: super::SourceUploadCounter::default(),
    };
    for (level, (extent, bytes)) in levels.enumerate() {
        let pixels = if extract_red {
            Cow::Owned(
                texels
                    .red_level(extent, bytes)
                    .ok_or_else(|| input("invalid level for red-only upload"))?,
            )
        } else if expand_bc {
            texels
                .rgba_level(extent, bytes)
                .ok_or_else(|| input("invalid BC level for RGBA upload"))?
        } else {
            Cow::Borrowed(bytes)
        };
        target.write_source_pixels(gpu, level as u32, extent, pixels.as_ref(), upload_layout);
        gpu.bound_upload_staging(staging_bytes(upload_layout, extent))?;
    }
    Ok(target)
}

pub(super) fn extent(size: [u32; 2]) -> wgpu::Extent3d {
    wgpu::Extent3d {
        width: size[0],
        height: size[1],
        depth_or_array_layers: 1,
    }
}

pub(super) fn upload_material(
    gpu: &Gpu,
    texture: &MaterialTexture,
) -> Result<ImageTarget, RenderError> {
    material_bytes(texture, gpu.bc_textures())?;
    checked(gpu, || {
        upload_levels(
            gpu,
            &texture.info,
            texture.mips.iter(),
            texture.texels,
            false,
        )
    })
}

pub(super) fn upload_source(
    gpu: &Gpu,
    source: &ImageSource,
    copy: &SourceCopy,
) -> Result<ImageTarget, RenderError> {
    upload_source_level(gpu, source_level(source, copy)?, copy)
}

pub(super) fn upload_rgba_source(
    gpu: &Gpu,
    image: &DecodedImage,
    copy: &SourceCopy,
) -> Result<ImageTarget, RenderError> {
    upload_source_level(gpu, rgba_source_level(image, copy)?, copy)
}

fn upload_source_level(
    gpu: &Gpu,
    level: ([u32; 2], &[u8]),
    copy: &SourceCopy,
) -> Result<ImageTarget, RenderError> {
    source_upload_bytes(level, copy, gpu.bc_textures())?;
    checked(gpu, || {
        upload_level_bytes(gpu, &copy.info, std::iter::once(level), copy.texels, false)
    })
}

/// Per-frame pointer builtins: `g_ParallaxPosition` (smoothed, Y up) and
/// `g_PointerPosition` (last observed, Y down).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct PointerUniforms {
    pub parallax: [f32; 2],
    pub position: [f32; 2],
}

impl PointerUniforms {
    /// Both at the scene centre: source normalization and neutral frames.
    pub const CENTRE: Self = Self {
        parallax: [0.5; 2],
        position: [0.5; 2],
    };
}

#[derive(Debug)]
struct Uniform {
    buffer: wgpu::Buffer,
    time_offsets: Vec<u32>,
    audio_spectrum: Vec<wlr_content::AudioSpectrumUniform>,
    host_values: Vec<wlr_content::HostUniform>,
    scripted: Vec<wlr_content::ScriptedUniform>,
    animated: Vec<wlr_content::AnimatedUniform>,
    /// Last values written by setters or animation, seeded from the prepared uniform.
    values: Vec<u8>,
}

/// Compares only the field being set, including float bits a shader can observe.
pub(super) fn replace_uniform_value(values: &mut [u8], offset: u64, value: &[u8]) -> bool {
    let start = offset as usize;
    let field = &mut values[start..start + value.len()];
    if field == value {
        return false;
    }
    field.copy_from_slice(value);
    true
}

fn write_uniform_value(
    gpu: &Gpu,
    buffer: &wgpu::Buffer,
    values: &mut [u8],
    offset: u64,
    value: &[u8],
) -> bool {
    let changed = replace_uniform_value(values, offset, value);
    if changed {
        gpu.queue.write_buffer(buffer, offset, value);
    }
    changed
}

pub(super) fn script_fields<'a>(
    fields: &'a [wlr_content::ScriptedUniform],
    owner: wlr_content::ScriptOwner,
    key: &'a str,
) -> impl Iterator<Item = &'a wlr_content::ScriptedUniform> {
    fields
        .iter()
        .filter(move |field| field.owner == owner && field.key == key)
}

pub(super) fn layer_model_fields(
    fields: &[wlr_content::HostUniform],
) -> impl Iterator<Item = u64> + '_ {
    fields
        .iter()
        .filter(|field| field.kind == wlr_content::HostUniformKind::LayerModelMatrix)
        .map(|field| u64::from(field.offset))
}

#[cfg(test)]
#[derive(Debug)]
struct SamplerCreationAudit {
    sampler: wgpu::Sampler,
    request: wgpu::SamplerDescriptor<'static>,
}
#[cfg(test)]
#[derive(Debug)]
struct TextureBindingAudit {
    binding: u32,
    view: wgpu::TextureView,
    extent: [u32; 2],
    mips: u32,
}
#[cfg(test)]
#[derive(Debug)]
struct SamplerBindingAudit {
    binding: u32,
    slot: u32,
    version: Option<LocalTargetId>,
    kind: &'static str,
    sampler: wgpu::Sampler,
    texture: TextureBindingAudit,
}

#[derive(Debug)]
pub(super) struct PreparedPass {
    pipeline: BuiltPipeline,
    bind: wgpu::BindGroup,
    media_bindings: Option<Box<MediaBindings>>,
    uniforms: BTreeMap<u32, Uniform>,
    vertex: Option<wgpu::Buffer>,
    vertex_count: u32,
    pub(super) output: usize,
    // Present only for authored shaders prepared with GPU timing enabled.
    pub(super) timing_name: Option<Box<str>>,
    pub(super) cache_reads: effect_cache::Reads,
    // Keep resource ownership explicit even though wgpu bind groups retain
    // internal resource references. These are uploaded once, outside the frame.
    _textures: BTreeMap<u32, ImageTarget>,
    _samplers: BTreeMap<u32, wgpu::Sampler>,
    #[cfg(test)]
    sampler_creation_requests: BTreeMap<u32, SamplerCreationAudit>,
    #[cfg(test)]
    bound_sampler_requests: Vec<SamplerBindingAudit>,
    timed_images: BTreeMap<u32, timed_image::TimedSource>,
    /// Composition-layer base only: where its screen MVP translation lives.
    screen: Option<ScreenTranslation>,
    /// Base passes only: host object colour builtins, patched by live scripts.
    object_color: Vec<ColorField>,
}

fn timing_name(pass: &AuthoredPass) -> Box<str> {
    let label = &pass.pipeline.label;
    let mut shaders = pass
        .pipeline
        .closure
        .iter()
        .filter_map(|source| source.path.strip_prefix("shaders/")?.strip_suffix(".frag"));
    match (shaders.next(), shaders.next()) {
        (Some(shader), None) if label.is_empty() => shader.into(),
        (Some(shader), None) => format!("{label}/{shader}").into_boxed_str(),
        // A multi-pass effect can share one closure across all its shader variants.
        _ if label.is_empty() => "unnamed_shader".into(),
        _ => label.as_str().into(),
    }
}

/// The bind group resources and packed uniform fields that follow media covers.
#[derive(Debug)]
struct MediaBindings {
    layout: wgpu::BindGroupLayout,
    entries: Vec<(u32, PassBinding)>,
    kinds: [bool; 2],
    bound_covers: [Option<wgpu::TextureView>; 2],
    resolutions: Vec<MediaResolutionField>,
}

#[derive(Debug)]
enum PassBinding {
    Uniform,
    Sampler(u32),
    Texture {
        fallback: wgpu::TextureView,
        media: Option<MediaThumbnailKind>,
    },
}

/// The prepared bytes of an active resolution uniform for a replaceable slot.
#[derive(Debug)]
struct MediaResolutionField {
    kind: MediaThumbnailKind,
    binding: u32,
    offset: u32,
    authored: [u8; 16],
}

impl MediaResolutionField {
    fn value(&self, cover: Option<&wgpu::TextureView>) -> [u8; 16] {
        let Some(cover) = cover else {
            return self.authored;
        };
        let texture = cover.texture();
        let width = texture.width() as f32;
        let height = texture.height() as f32;
        // Covers have identical storage and logical extents.
        bytemuck::cast([width, height, width, height].map(f32::to_le_bytes))
    }
}

/// One host-supplied object colour builtin inside a prepared uniform block.
#[derive(Debug, Clone, Copy)]
struct ColorField {
    binding: u32,
    offset: u64,
    kind: ColorKind,
}
#[derive(Debug, Clone, Copy)]
enum ColorKind {
    /// `g_Color`: RGB.
    Rgb,
    /// `g_Color4`: RGB plus the authored fourth component, kept as prepared.
    Rgba(f32),
    /// `g_Alpha` or base `g_UserAlpha`: object opacity.
    Alpha,
}

/// Locates the object colour builtins a base material reads.
fn object_color_fields(pass: &AuthoredPass) -> Vec<ColorField> {
    if pass.context != PassContext::Base {
        return Vec::new();
    }
    let mut fields = Vec::new();
    for block in &pass.pipeline.uniform_blocks {
        let Some(bytes) = pass
            .uniforms
            .iter()
            .find(|uniform| uniform.binding == block.binding)
            .map(|uniform| &uniform.bytes)
        else {
            continue;
        };
        let stage = match block.stage {
            Stage::Vertex => &pass.program.vertex,
            Stage::Fragment => &pass.program.fragment,
        };
        let Some(binding) = stage.bindings.iter().find(|binding| {
            binding.group == 0 && binding.binding == block.binding && binding.active
        }) else {
            continue;
        };
        for field in &block.fields {
            if field.array_len != 1
                || !binding.members.iter().any(|member| {
                    member.active && member.offset == field.offset && member.name == field.name
                })
            {
                continue;
            }
            let start = field.offset as usize;
            let kind = match (field.name.as_str(), field.ty) {
                ("g_Color", ValueType::Vec3) => ColorKind::Rgb,
                // Base UserAlpha is bound to the object alpha (prepared that way).
                ("g_Alpha" | "g_UserAlpha", ValueType::Float) => ColorKind::Alpha,
                ("g_Color4", ValueType::Vec4) => {
                    let Some(w) = bytes
                        .get(start + 12..start + 16)
                        .and_then(|w| w.try_into().ok())
                    else {
                        continue;
                    };
                    ColorKind::Rgba(f32::from_le_bytes(w))
                }
                _ => continue,
            };
            let len = match kind {
                ColorKind::Rgb => 12,
                ColorKind::Rgba(_) => 16,
                ColorKind::Alpha => 4,
            };
            if bytes.get(start..start + len).is_none() {
                continue;
            }
            fields.push(ColorField {
                binding: block.binding,
                offset: u64::from(field.offset),
                kind,
            });
        }
    }
    fields
}

/// Bytes 48..56 of a column-major screen MVP: the clip-space translation the
/// renderer moves with the camera; `base` is the prepared rest translation.
#[derive(Debug, Clone, Copy)]
struct ScreenTranslation {
    binding: u32,
    offset: u64,
    base: [f32; 2],
}

/// Locates the packed MVP of a composition-layer base, if the shader reads it.
fn screen_translation(pass: &AuthoredPass) -> Option<ScreenTranslation> {
    if !matches!(pass.textures.get(&0), Some(PassTexture::SceneSnapshot(read)) if read.layer_quad) {
        return None;
    }
    pass.pipeline.uniform_blocks.iter().find_map(|block| {
        let field = block
            .fields
            .iter()
            .find(|field| field.name == "g_ModelViewProjectionMatrix")?;
        let bytes = &pass
            .uniforms
            .iter()
            .find(|uniform| uniform.binding == block.binding)?
            .bytes;
        let start = usize::try_from(field.offset).ok()?.checked_add(48)?;
        let xy = bytes.get(start..start.checked_add(8)?)?;
        Some(ScreenTranslation {
            binding: block.binding,
            offset: start as u64,
            base: [
                f32::from_le_bytes(xy[..4].try_into().ok()?),
                f32::from_le_bytes(xy[4..].try_into().ok()?),
            ],
        })
    })
}

fn validate_current(context: PassContext, has_current: bool) -> Result<(), RenderError> {
    match (context, has_current) {
        (PassContext::Base, false) | (PassContext::Effect | PassContext::LocalEffect(_), true) => {
            Ok(())
        }
        (PassContext::Base, true) => Err(input("authored base cannot receive a preceding target")),
        (PassContext::Effect | PassContext::LocalEffect(_), false) => {
            Err(input("authored effect requires a preceding target"))
        }
    }
}

impl PreparedPass {
    #[expect(
        clippy::too_many_arguments,
        reason = "each resource class (current, local, history, cross-layer) is an explicit borrow"
    )]
    pub(super) fn new_with_storage(
        gpu: &Gpu,
        builds: &Builds<'_, '_>,
        pass: &AuthoredPass,
        current: Option<&ImageTarget>,
        output: usize,
        local_targets: &BTreeMap<LocalTargetId, &ImageTarget>,
        histories: &BTreeMap<LocalHistoryId, &ImageTarget>,
        layers: &BTreeMap<usize, &ImageTarget>,
        storage: Option<&crate::material_storage::Plan>,
        targets: &[ImageTarget],
        timing_enabled: bool,
    ) -> Result<Self, RenderError> {
        // `current` of a snapshot base is the prefix (slot 0) or, for a lit
        // reflection read, the prefix resampled under the layer.
        let snapshot = pass
            .textures
            .values()
            .any(|t| matches!(t, PassTexture::SceneSnapshot(_)));
        if snapshot {
            if pass.context != PassContext::Base || current.is_none() {
                return Err(input("snapshot base requires host scene prefix target"));
            }
        } else {
            validate_current(pass.context, current.is_some())?;
        }
        // The whole scene was already reserved; this repeat is a defensive
        // admission check for the ready pass before any driver construction.
        reserve(pass, gpu.bc_textures())?;
        checked(gpu, || {
            let linked = bindings(&pass.program)?;
            let entries: Vec<_> = linked
                .iter()
                .map(|(binding, visibility)| {
                    let ty = match binding.kind.as_str() {
                        "uniform" => wgpu::BindingType::Buffer {
                            ty: wgpu::BufferBindingType::Uniform,
                            has_dynamic_offset: false,
                            min_binding_size: binding.min_size.and_then(wgpu::BufferSize::new),
                        },
                        "texture_2d_float" => wgpu::BindingType::Texture {
                            sample_type: wgpu::TextureSampleType::Float { filterable: true },
                            view_dimension: wgpu::TextureViewDimension::D2,
                            multisampled: false,
                        },
                        "sampler_filtering" => {
                            wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering)
                        }
                        _ => unreachable!("reserve rejects unsupported resource kinds"),
                    };
                    wgpu::BindGroupLayoutEntry {
                        binding: binding.binding,
                        visibility: *visibility,
                        ty,
                        count: None,
                    }
                })
                .collect();
            let layout = gpu
                .device
                .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                    label: Some("authored-linked-stage-bindings"),
                    entries: &entries,
                });
            let screen = screen_translation(pass);
            let object_color = object_color_fields(pass);
            let mut cache_reads = effect_cache::Reads {
                dynamic: screen.is_some(),
                ..Default::default()
            };
            let mut uniforms = BTreeMap::new();
            let mut media_kinds = [false; 2];
            let mut media_resolutions = Vec::new();
            for uniform in &pass.uniforms {
                if !pass.media_thumbnails.is_empty()
                    && let Some((binding, _)) = linked.iter().find(|(binding, _)| {
                        binding.binding == uniform.binding && binding.kind == "uniform"
                    })
                {
                    for member in &binding.members {
                        let Some(&kind) = texture_resolution_slot(member)
                            .and_then(|slot| pass.media_thumbnails.get(&slot))
                        else {
                            continue;
                        };
                        let authored = uniform
                            .bytes
                            .get(member.offset as usize..)
                            .and_then(|bytes| bytes.first_chunk())
                            .copied()
                            .ok_or_else(|| {
                                input("packed media resolution exceeds uniform block")
                            })?;
                        media_kinds[scene_thumbnails::index(kind)] = true;
                        media_resolutions.push(MediaResolutionField {
                            kind,
                            binding: uniform.binding,
                            offset: member.offset,
                            authored,
                        });
                    }
                }
                cache_reads.dynamic |= effect_cache::dynamic_uniform(
                    &uniform.time_offsets,
                    !uniform.audio_spectrum.is_empty(),
                    &uniform.host_values,
                ) || !uniform.animated.is_empty();
                let mutable = !uniform.host_values.is_empty()
                    || !uniform.scripted.is_empty()
                    || !uniform.animated.is_empty()
                    || object_color
                        .iter()
                        .any(|field| field.binding == uniform.binding);
                uniforms.insert(
                    uniform.binding,
                    Uniform {
                        buffer: buffer_init(
                            &gpu.device,
                            &wgpu::util::BufferInitDescriptor {
                                label: Some("authored-prepacked-std140"),
                                contents: &uniform.bytes,
                                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                            },
                        )?,
                        // The prepared GPU pass outlives the CPU scene's metadata.
                        time_offsets: uniform.time_offsets.clone(),
                        audio_spectrum: uniform.audio_spectrum.clone(),
                        host_values: uniform.host_values.clone(),
                        scripted: uniform.scripted.clone(),
                        animated: uniform.animated.clone(),
                        values: if mutable {
                            uniform.bytes.clone()
                        } else {
                            Vec::new()
                        },
                    },
                );
            }
            let mut textures = BTreeMap::new();
            let mut samplers = BTreeMap::new();
            #[cfg(test)]
            let mut sampler_creation_requests = BTreeMap::new();
            let mut timed_images = BTreeMap::new();
            for (&slot, texture) in &pass.textures {
                let sampling = match texture {
                    asset @ (PassTexture::Asset(_) | PassTexture::SharedAsset(_)) => {
                        let texture = asset.asset_texture().expect("matched TEX asset");
                        textures.insert(
                            slot,
                            upload_levels(
                                gpu,
                                &texture.info,
                                texture.mips.iter(),
                                texture.texels,
                                storage.is_some_and(|plan| plan.red(pass, slot)),
                            )?,
                        );
                        texture.info.sampling
                    }
                    PassTexture::Raw(source) => {
                        // Whole-scene reservation already validated every immutable frame.
                        textures.insert(
                            slot,
                            ImageTarget::upload(gpu, source.frame_at(std::time::Duration::ZERO))?,
                        );
                        timed_images.insert(slot, timed_image::TimedSource::new(source));
                        source.sampling()
                    }
                    PassTexture::Video(binding) => {
                        // The host fills the canvas; the first production refuses until it has.
                        textures.insert(slot, new_target(gpu, binding.extent())?);
                        timed_images.insert(slot, timed_image::TimedSource::video(binding));
                        binding.sampling
                    }
                    PassTexture::SceneSnapshot(read) => read.sampling,
                    PassTexture::LayerOutput(read) => read.sampling,
                    PassTexture::CurrentImage(sampling)
                    | PassTexture::LocalTarget { sampling, .. }
                    | PassTexture::LocalHistory { sampling, .. } => *sampling,
                };
                #[cfg(test)]
                let prepared_sampler = {
                    let (sampler, request) =
                        if let PassTexture::LocalTarget { anisotropy, .. }
                        | PassTexture::LocalHistory { anisotropy, .. } = texture
                        {
                            local_targets::sampler_with_request(gpu, sampling, *anisotropy)?
                        } else {
                            sampler_with_request(gpu, sampling)
                        };
                    // This test-only handle clone retains the exact creation
                    // capability for identity comparison after ownership moves.
                    sampler_creation_requests.insert(
                        slot,
                        SamplerCreationAudit {
                            sampler: sampler.clone(),
                            request,
                        },
                    );
                    sampler
                };
                #[cfg(not(test))]
                let prepared_sampler = if let PassTexture::LocalTarget { anisotropy, .. }
                | PassTexture::LocalHistory { anisotropy, .. } = texture
                {
                    local_targets::new_sampler(gpu, sampling, *anisotropy)?
                } else {
                    sampler(gpu, sampling)
                };
                samplers.insert(slot, prepared_sampler);
            }
            let mut resources = Vec::new();
            let mut media_entries = Vec::new();
            #[cfg(test)]
            let mut bound_textures = BTreeMap::new();
            #[cfg(test)]
            let mut bound_sampler_requests = Vec::new();
            for (binding, _) in &linked {
                let resource = match binding.kind.as_str() {
                    "uniform" => uniforms[&binding.binding].buffer.as_entire_binding(),
                    "texture_2d_float" => {
                        let slot = slot_for(pass, binding)?;
                        let texture = pass
                            .textures
                            .get(&slot)
                            .ok_or_else(|| input("missing prepared authored texture slot"))?;
                        let target = match texture {
                            PassTexture::SceneSnapshot(read) => {
                                let target = current
                                    .ok_or_else(|| input("snapshot prefix target missing"))?;
                                let extent = if read.layer_reflection {
                                    pass.output_extent
                                } else {
                                    read.extent
                                };
                                if target.texture.format() != wgpu::TextureFormat::Rgba8Unorm
                                    || target.texture.mip_level_count() != 1
                                    || [target.texture.width(), target.texture.height()] != extent
                                {
                                    return Err(input("snapshot prefix storage mismatch"));
                                }
                                target
                            }
                            PassTexture::CurrentImage(_) => current
                                .ok_or_else(|| input("missing preceding authored effect target"))?,
                            PassTexture::LayerOutput(read) => {
                                let target = layers.get(&read.image).ok_or_else(|| {
                                    input("layer output read before its producer was prepared")
                                })?;
                                if target.texture.format() != wgpu::TextureFormat::Rgba8Unorm
                                    || target.texture.mip_level_count() != 1
                                    || [target.texture.width(), target.texture.height()]
                                        != read.extent
                                {
                                    return Err(input("layer output storage mismatch"));
                                }
                                *target
                            }
                            PassTexture::LocalHistory { id, extent, .. } => {
                                let target = histories.get(id).ok_or_else(|| {
                                    input("history read without prepared storage")
                                })?;
                                if target.texture.format() != wgpu::TextureFormat::Rgba8Unorm
                                    || target.texture.mip_level_count() != 1
                                    || [target.texture.width(), target.texture.height()] != *extent
                                {
                                    return Err(input("history storage mismatch"));
                                }
                                *target
                            }
                            PassTexture::LocalTarget { id, extent, .. } => {
                                let target = local_targets.get(id).ok_or_else(|| {
                                    input("local read has no preceding prepared target")
                                })?;
                                if [target.texture.width(), target.texture.height()] != *extent {
                                    return Err(input(
                                        "local read extent differs from actual target",
                                    ));
                                }
                                *target
                            }
                            PassTexture::Asset(_)
                            | PassTexture::SharedAsset(_)
                            | PassTexture::Raw(_)
                            | PassTexture::Video(_) => &textures[&slot],
                        };
                        let local_target = match texture {
                            // A LayerOutput belongs to another draw. Its revision
                            // is tracked separately from this draw's scratch slots.
                            PassTexture::LayerOutput(_)
                            | PassTexture::Asset(_)
                            | PassTexture::SharedAsset(_)
                            | PassTexture::Raw(_)
                            | PassTexture::Video(_) => None,
                            _ => Some(
                                targets
                                    .iter()
                                    .rposition(|candidate| std::ptr::eq(candidate, target))
                                    .ok_or_else(|| {
                                        input("authored read absent from renderer targets")
                                    })?,
                            ),
                        };
                        cache_reads.authored_texture(texture, local_target);
                        #[cfg(test)]
                        bound_textures.insert(
                            slot,
                            TextureBindingAudit {
                                binding: binding.binding,
                                view: target.view.clone(),
                                extent: [target.texture.width(), target.texture.height()],
                                mips: target.texture.mip_level_count(),
                            },
                        );
                        wgpu::BindingResource::TextureView(&target.view)
                    }
                    "sampler_filtering" => {
                        let slot = slot_for(pass, binding)?;
                        let sampler = &samplers[&slot];
                        #[cfg(test)]
                        {
                            let version = match pass.textures.get(&slot) {
                                Some(PassTexture::LocalTarget { id, .. }) => Some(*id),
                                _ => None,
                            };
                            let kind = match pass.textures.get(&slot) {
                                Some(PassTexture::SceneSnapshot(_)) => "scene-snapshot",
                                Some(PassTexture::LocalTarget { .. }) => "local",
                                Some(PassTexture::LocalHistory { .. }) => "history",
                                Some(PassTexture::CurrentImage(_)) => "current",
                                Some(PassTexture::LayerOutput(_)) => "layer",
                                Some(PassTexture::Asset(_) | PassTexture::SharedAsset(_)) => {
                                    "asset"
                                }
                                Some(PassTexture::Raw(_)) => "raw",
                                Some(PassTexture::Video(_)) => "video",
                                None => "missing",
                            };
                            let texture = bound_textures.remove(&slot).ok_or_else(|| {
                                input(
                                    "test trace sampler without its actual preceding texture entry",
                                )
                            })?;
                            // Handle clones here retain the very capabilities
                            // selected by the following BindGroupEntry.
                            bound_sampler_requests.push(SamplerBindingAudit {
                                binding: binding.binding,
                                slot,
                                version,
                                kind,
                                sampler: sampler.clone(),
                                texture,
                            });
                        }
                        wgpu::BindingResource::Sampler(sampler)
                    }
                    _ => unreachable!("reserve rejects unsupported resource kinds"),
                };
                if !pass.media_thumbnails.is_empty() {
                    let retained = match &resource {
                        wgpu::BindingResource::Buffer(_) => PassBinding::Uniform,
                        wgpu::BindingResource::Sampler(_) => {
                            PassBinding::Sampler(slot_for(pass, binding)?)
                        }
                        wgpu::BindingResource::TextureView(view) => {
                            let slot = slot_for(pass, binding)?;
                            let media = pass.media_thumbnails.get(&slot).copied();
                            if let Some(kind) = media {
                                media_kinds[scene_thumbnails::index(kind)] = true;
                            }
                            PassBinding::Texture {
                                fallback: (*view).clone(),
                                media,
                            }
                        }
                        _ => unreachable!("authored passes use only single resources"),
                    };
                    media_entries.push((binding.binding, retained));
                }
                resources.push(wgpu::BindGroupEntry {
                    binding: binding.binding,
                    resource,
                });
            }
            let bind = gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("authored-ready-pass-resources"),
                layout: &layout,
                entries: &resources,
            });
            let attributes: Vec<_> = pass
                .geometry
                .attributes
                .iter()
                .map(|attribute| {
                    Ok(wgpu::VertexAttribute {
                        shader_location: attribute.location,
                        offset: attribute.offset,
                        format: vertex_format(attribute)?,
                    })
                })
                .collect::<Result<_, RenderError>>()?;
            let vertex = buffer_init(
                &gpu.device,
                &wgpu::util::BufferInitDescriptor {
                    label: Some("authored-effect-local-geometry"),
                    contents: &pass.geometry.bytes,
                    usage: wgpu::BufferUsages::VERTEX,
                },
            )?;
            let pipeline = {
                let program = pass.program.clone();
                let layout = layout.clone();
                let array_stride = pass.geometry.stride;
                builds.request(STAGE, move |gpu| {
                    pipeline(
                        gpu,
                        &program.vertex.wgsl,
                        &program.vertex.entry_point,
                        &program.fragment.wgsl,
                        &program.fragment.entry_point,
                        &layout,
                        Some(wgpu::VertexBufferLayout {
                            array_stride,
                            step_mode: wgpu::VertexStepMode::Vertex,
                            attributes: &attributes,
                        }),
                    )
                })
            };
            Ok(Self {
                pipeline,
                bind,
                media_bindings: media_kinds.contains(&true).then(|| {
                    Box::new(MediaBindings {
                        layout,
                        entries: media_entries,
                        kinds: media_kinds,
                        bound_covers: [None, None],
                        resolutions: media_resolutions,
                    })
                }),
                uniforms,
                vertex: Some(vertex),
                vertex_count: pass.geometry.vertex_count,
                output,
                timing_name: timing_enabled.then(|| timing_name(pass)),
                cache_reads,
                _textures: textures,
                _samplers: samplers,
                #[cfg(test)]
                sampler_creation_requests,
                #[cfg(test)]
                bound_sampler_requests,
                timed_images,
                screen,
                object_color,
            })
        })
    }

    /// Updates the active object colour fields and reports whether any changed.
    pub(super) fn set_object_color(&mut self, gpu: &Gpu, color: [f32; 4]) -> bool {
        let mut changed = false;
        for field in &self.object_color {
            let Some(uniform) = self.uniforms.get_mut(&field.binding) else {
                continue;
            };
            let rgba;
            let values = match field.kind {
                ColorKind::Rgb => &color[..3],
                ColorKind::Rgba(w) => {
                    rgba = [color[0], color[1], color[2], w];
                    &rgba
                }
                ColorKind::Alpha => &color[3..],
            };
            changed |= write_uniform_value(
                gpu,
                &uniform.buffer,
                &mut uniform.values,
                field.offset,
                bytemuck::cast_slice(values),
            );
        }
        changed
    }

    /// Checks every occurrence before the renderer writes to any pass of the layer.
    pub(super) fn validate_script_constant(
        &self,
        owner: wlr_content::ScriptOwner,
        key: &str,
        components: usize,
    ) -> Result<bool, RenderError> {
        let mut found = false;
        for uniform in self.uniforms.values() {
            for field in script_fields(&uniform.scripted, owner, key) {
                if usize::from(field.components) != components {
                    return Err(input(
                        "script constant value does not match its uniform type",
                    ));
                }
                found = true;
            }
        }
        Ok(found)
    }

    /// Updates the already validated script fields and reports whether any changed.
    pub(super) fn set_script_constant(
        &mut self,
        gpu: &Gpu,
        owner: wlr_content::ScriptOwner,
        key: &str,
        value: &[f32],
    ) -> bool {
        let mut changed = false;
        let bytes = bytemuck::cast_slice(value);
        for uniform in self.uniforms.values_mut() {
            for field in script_fields(&uniform.scripted, owner, key) {
                changed |= write_uniform_value(
                    gpu,
                    &uniform.buffer,
                    &mut uniform.values,
                    u64::from(field.offset),
                    bytes,
                );
            }
        }
        changed
    }

    pub(super) fn has_animated_uniforms(&self) -> bool {
        self.uniforms
            .values()
            .any(|uniform| !uniform.animated.is_empty())
    }

    /// Samples the pass's validated uniform slots and reports any GPU writes.
    pub(super) fn sample_property_animations(&mut self, gpu: &Gpu, seconds: f64) -> bool {
        let mut changed = false;
        for uniform in self.uniforms.values_mut() {
            for field in &uniform.animated {
                let words = field.animation.sample(seconds).map(f32::to_le_bytes);
                changed |= write_uniform_value(
                    gpu,
                    &uniform.buffer,
                    &mut uniform.values,
                    u64::from(field.offset),
                    bytemuck::cast_slice(&words[..usize::from(field.components)]),
                );
            }
        }
        changed
    }

    /// Updates each active `g_LayerModelMatrix` and reports whether any changed.
    pub(super) fn set_layer_model(&mut self, gpu: &Gpu, matrix: &[f32; 16]) -> bool {
        let mut changed = false;
        for uniform in self.uniforms.values_mut() {
            for offset in layer_model_fields(&uniform.host_values) {
                changed |= write_uniform_value(
                    gpu,
                    &uniform.buffer,
                    &mut uniform.values,
                    offset,
                    bytemuck::cast_slice(matrix),
                );
            }
        }
        changed
    }

    /// Updates the lit matrices the pass reads and reports whether any changed.
    pub(super) fn set_lit_frame(&mut self, gpu: &Gpu, frame: &wlr_content::LayerFrame) -> bool {
        use wlr_content::HostUniformKind as Host;
        let matrices = frame.matrices();
        let normal = matrices.normal;
        // std140 mat3: three 16-byte columns.
        let normal = [
            normal[0], normal[1], normal[2], 0.0, normal[3], normal[4], normal[5], 0.0, normal[6],
            normal[7], normal[8], 0.0,
        ];
        let mut changed = false;
        for uniform in self.uniforms.values_mut() {
            for host in &uniform.host_values {
                let values: &[f32] = match host.kind {
                    Host::ModelMatrix => &matrices.model,
                    Host::ViewProjectionMatrix => &matrices.view_projection,
                    Host::NormalModelMatrix => &normal,
                    _ => continue,
                };
                changed |= write_uniform_value(
                    gpu,
                    &uniform.buffer,
                    &mut uniform.values,
                    u64::from(host.offset),
                    bytemuck::cast_slice(values),
                );
            }
        }
        changed
    }

    /// True when the pass reads scene lights or lit layer transforms.
    pub(super) fn is_lit(&self) -> bool {
        self.uniforms.values().any(|uniform| {
            uniform.host_values.iter().any(|host| {
                matches!(
                    host.kind,
                    wlr_content::HostUniformKind::Light(_)
                        | wlr_content::HostUniformKind::ModelMatrix
                )
            })
        })
    }

    /// Updates the engine light uniforms this pass reads and reports whether any changed.
    pub(super) fn set_lighting(
        &mut self,
        gpu: &Gpu,
        lighting: &wlr_content::SceneLighting,
    ) -> bool {
        let mut changed = false;
        for uniform in self.uniforms.values_mut() {
            for host in &uniform.host_values {
                if let wlr_content::HostUniformKind::Light(light) = host.kind {
                    changed |= write_uniform_value(
                        gpu,
                        &uniform.buffer,
                        &mut uniform.values,
                        u64::from(host.offset),
                        &lighting.std140(light),
                    );
                }
            }
        }
        changed
    }

    /// Writes the scene texel (`g_TexelSize`, `g_TexelSizeHalf`) this pass
    /// reads. Constant for the scene; written once before the first frame.
    pub(super) fn set_texel_size(&self, gpu: &Gpu, scene: [u32; 2]) {
        let full = [1.0 / scene[0] as f32, 1.0 / scene[1] as f32];
        for uniform in self.uniforms.values() {
            for host in &uniform.host_values {
                let value = match host.kind {
                    wlr_content::HostUniformKind::TexelSize => full,
                    wlr_content::HostUniformKind::TexelSizeHalf => [full[0] * 0.5, full[1] * 0.5],
                    _ => continue,
                };
                gpu.queue.write_buffer(
                    &uniform.buffer,
                    u64::from(host.offset),
                    bytemuck::cast_slice(&value),
                );
            }
        }
    }

    /// Moves a composition layer's prefix read by a clip-space camera delta.
    /// No-op for every other pass. Ordered before the frame's submission.
    pub(super) fn shift_screen(&self, gpu: &Gpu, delta: [f32; 2]) {
        let Some(screen) = self.screen else {
            return;
        };
        if let Some(uniform) = self.uniforms.get(&screen.binding) {
            let xy = [screen.base[0] + delta[0], screen.base[1] + delta[1]];
            gpu.queue
                .write_buffer(&uniform.buffer, screen.offset, bytemuck::bytes_of(&xy));
        }
    }

    pub(super) fn copy(
        gpu: &Gpu,
        source: &ImageTarget,
        info: &TextureInfo,
        output: usize,
    ) -> Result<Self, RenderError> {
        checked(gpu, || {
            let layout = gpu
                .device
                .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                    label: Some("logical-source-copy-layout"),
                    entries: &[
                        wgpu::BindGroupLayoutEntry {
                            binding: 0,
                            visibility: wgpu::ShaderStages::VERTEX,
                            ty: wgpu::BindingType::Buffer {
                                ty: wgpu::BufferBindingType::Uniform,
                                has_dynamic_offset: false,
                                min_binding_size: wgpu::BufferSize::new(16),
                            },
                            count: None,
                        },
                        wgpu::BindGroupLayoutEntry {
                            binding: 1,
                            visibility: wgpu::ShaderStages::FRAGMENT,
                            ty: wgpu::BindingType::Texture {
                                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                                view_dimension: wgpu::TextureViewDimension::D2,
                                multisampled: false,
                            },
                            count: None,
                        },
                        wgpu::BindGroupLayoutEntry {
                            binding: 2,
                            visibility: wgpu::ShaderStages::FRAGMENT,
                            ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                            count: None,
                        },
                    ],
                });
            let crop = [
                info.logical[0] as f32 / info.storage[0] as f32,
                info.logical[1] as f32 / info.storage[1] as f32,
                0.0,
                0.0,
            ];
            let uniform = buffer_init(
                &gpu.device,
                &wgpu::util::BufferInitDescriptor {
                    label: Some("logical-source-crop-scale"),
                    contents: bytemuck::cast_slice(&crop),
                    usage: wgpu::BufferUsages::UNIFORM,
                },
            )?;
            let sampling = sampler(gpu, info.sampling);
            let bind = gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("logical-source-copy"),
                layout: &layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: uniform.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(&source.view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::Sampler(&sampling),
                    },
                ],
            });
            // Built here: a copy may draw before the scene is complete.
            let pipeline = pipeline(gpu, COPY, "vertex", COPY, "fragment", &layout, None).into();
            Ok(Self {
                pipeline,
                bind,
                media_bindings: None,
                uniforms: BTreeMap::from([(
                    0,
                    Uniform {
                        buffer: uniform,
                        time_offsets: Vec::new(),
                        audio_spectrum: Vec::new(),
                        host_values: Vec::new(),
                        scripted: Vec::new(),
                        animated: Vec::new(),
                        values: Vec::new(),
                    },
                )]),
                vertex: None,
                vertex_count: 6,
                output,
                timing_name: None,
                cache_reads: effect_cache::Reads::default(),
                _textures: BTreeMap::new(),
                _samplers: BTreeMap::from([(0, sampling)]),
                #[cfg(test)]
                sampler_creation_requests: BTreeMap::new(),
                #[cfg(test)]
                bound_sampler_requests: Vec::new(),
                timed_images: BTreeMap::new(),
                screen: None,
                object_color: Vec::new(),
            })
        })
    }

    pub(super) fn source_upload_count(&self) -> Option<u64> {
        self._textures.values().try_fold(0u64, |count, target| {
            count.checked_add(target.source_uploads.snapshot()?)
        })
    }

    pub(super) fn reads_media_thumbnails(&self, kinds: [bool; 2]) -> bool {
        self.media_bindings.as_ref().is_some_and(|bindings| {
            bindings
                .kinds
                .into_iter()
                .zip(kinds)
                .any(|(uses, selected)| uses && selected)
        })
    }

    pub(super) fn bind_media_thumbnails(&mut self, thumbnails: &scene_thumbnails::Thumbnails) {
        let Some(bindings) = &mut self.media_bindings else {
            return;
        };
        let covers = [MediaThumbnailKind::Current, MediaThumbnailKind::Previous].map(|kind| {
            thumbnails
                .view(kind)
                .filter(|_| bindings.kinds[scene_thumbnails::index(kind)])
        });
        let changed: [bool; 2] =
            std::array::from_fn(|index| covers[index] != bindings.bound_covers[index].as_ref());
        if !changed.contains(&true) {
            return;
        }
        for field in &bindings.resolutions {
            let index = scene_thumbnails::index(field.kind);
            if !changed[index] {
                continue;
            }
            let value = field.value(covers[index]);
            if value != field.value(bindings.bound_covers[index].as_ref()) {
                thumbnails.queue.write_buffer(
                    &self.uniforms[&field.binding].buffer,
                    u64::from(field.offset),
                    &value,
                );
            }
        }
        bindings.bound_covers = covers.map(|cover| cover.cloned());

        // A resolution-only reader keeps its original bind group.
        if !bindings.entries.iter().any(|(_, resource)| {
            matches!(resource, PassBinding::Texture { media: Some(kind), .. }
                if changed[scene_thumbnails::index(*kind)])
        }) {
            return;
        }
        let entries: Vec<_> = bindings
            .entries
            .iter()
            .map(|(binding, resource)| {
                let resource = match resource {
                    PassBinding::Uniform => self.uniforms[binding].buffer.as_entire_binding(),
                    PassBinding::Sampler(slot) => {
                        wgpu::BindingResource::Sampler(&self._samplers[slot])
                    }
                    PassBinding::Texture { fallback, media } => wgpu::BindingResource::TextureView(
                        media
                            .and_then(|kind| covers[scene_thumbnails::index(kind)])
                            .unwrap_or(fallback),
                    ),
                };
                wgpu::BindGroupEntry {
                    binding: *binding,
                    resource,
                }
            })
            .collect();
        self.bind = thumbnails
            .device
            .create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("authored-media-pass-resources"),
                layout: &bindings.layout,
                entries: &entries,
            });
    }

    pub(super) fn reads_audio_spectrum(&self) -> bool {
        self.uniforms
            .values()
            .any(|uniform| !uniform.audio_spectrum.is_empty())
    }

    pub(super) fn has_animated_images(&self) -> bool {
        self.timed_images
            .values()
            .any(timed_image::TimedSource::is_animated)
    }

    /// Pins the slot-zero (albedo) animation to a script-owned position;
    /// false when that slot holds no timed image.
    /// # Errors
    /// A slot-zero video, which has no script-owned position.
    pub(super) fn set_albedo_clock(
        &mut self,
        clock: Option<std::time::Duration>,
    ) -> Result<bool, RenderError> {
        match self.timed_images.get_mut(&0) {
            Some(source) => source.set_clock(clock).map(|()| true),
            None => Ok(false),
        }
    }

    pub(super) fn update_images(&mut self, gpu: &Gpu, time: std::time::Duration) {
        for (slot, source) in &mut self.timed_images {
            source.update(gpu, &self._textures[slot], time);
        }
    }

    /// Timed sources of this pass's textures, retained or host-fed video.
    pub(super) fn timed_images(&self) -> impl Iterator<Item = &timed_image::TimedSource> {
        self.timed_images.values()
    }

    /// Writes a host frame into every texture of this pass showing video `id`;
    /// returns how many it wrote.
    /// # Errors
    /// A frame whose extent differs from the video's.
    pub(super) fn write_video_frame(
        &mut self,
        gpu: &Gpu,
        id: wlr_content::VideoTextureId,
        frame: wlr_content::CpuFrameView<'_>,
    ) -> Result<usize, RenderError> {
        let mut written = 0;
        for (slot, source) in &mut self.timed_images {
            written +=
                usize::from(source.write_video_frame(gpu, &self._textures[slot], id, frame)?);
        }
        Ok(written)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the render pass can carry optional GPU timestamps"
    )]
    pub(super) fn render(
        &self,
        gpu: &Gpu,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
        time: f32,
        spectrum: &wlr_content::AudioSpectrum,
        pointer: PointerUniforms,
        timestamp_writes: Option<wgpu::RenderPassTimestampWrites<'_>>,
    ) {
        for uniform in self.uniforms.values() {
            for &offset in &uniform.time_offsets {
                gpu.queue
                    .write_buffer(&uniform.buffer, u64::from(offset), &time.to_le_bytes());
            }
            for host in &uniform.host_values {
                let value = match host.kind {
                    wlr_content::HostUniformKind::ParallaxPosition => pointer.parallax,
                    wlr_content::HostUniformKind::PointerPosition => pointer.position,
                    _ => continue,
                };
                gpu.queue.write_buffer(
                    &uniform.buffer,
                    u64::from(host.offset),
                    bytemuck::cast_slice(&value),
                );
            }
            for audio in &uniform.audio_spectrum {
                let bytes = spectrum_std140(spectrum, audio);
                gpu.queue.write_buffer(
                    &uniform.buffer,
                    u64::from(audio.offset),
                    &bytes[..audio.bytes() as usize],
                );
            }
        }
        let mut draw = begin_timed_pass(
            encoder,
            target,
            wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
            timestamp_writes,
        );
        draw.set_pipeline(self.pipeline.get());
        draw.set_bind_group(0, &self.bind, &[]);
        if let Some(vertex) = &self.vertex {
            draw.set_vertex_buffer(0, vertex.slice(..));
        }
        draw.draw(0..self.vertex_count, 0..1);
    }
}

/// std140 `float[N]`: each band occupies the first scalar of a 16-byte slot.
/// Only the first `audio.bytes()` bytes are meaningful; the rest stay zero.
fn spectrum_std140(
    spectrum: &wlr_content::AudioSpectrum,
    audio: &wlr_content::AudioSpectrumUniform,
) -> [u8; wlr_content::AudioSpectrumUniform::MAX_BYTES as usize] {
    let bands = spectrum.channel(audio.resolution, audio.channel);
    let mut bytes = [0; wlr_content::AudioSpectrumUniform::MAX_BYTES as usize];
    let (slots, _) =
        bytes.as_chunks_mut::<{ wlr_content::AudioSpectrumUniform::STRIDE as usize }>();
    for (slot, band) in slots.iter_mut().zip(bands) {
        slot[..4].copy_from_slice(&band.to_le_bytes());
    }
    bytes
}

fn pipeline(
    gpu: &Gpu,
    vertex_source: &str,
    vertex_entry: &str,
    fragment_source: &str,
    fragment_entry: &str,
    layout: &wgpu::BindGroupLayout,
    vertex_layout: Option<wgpu::VertexBufferLayout<'_>>,
) -> wgpu::RenderPipeline {
    let vertex = gpu.create_shader_module("authored-validated-vertex", vertex_source.to_owned());
    let fragment =
        gpu.create_shader_module("authored-validated-fragment", fragment_source.to_owned());
    let layout = gpu
        .device
        .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("authored-pipeline-layout"),
            bind_group_layouts: &[Some(layout)],
            immediate_size: 0,
        });
    let buffers = vertex_layout.map(Some);
    gpu.create_pipeline(&Pipeline {
        label: "authored-ready-linked-program",
        layout: &layout,
        vertex: EntryPoint {
            module: &vertex,
            entry: vertex_entry,
        },
        buffers: buffers.as_slice(),
        fragment: EntryPoint {
            module: &fragment,
            entry: fragment_entry,
        },
        target: wgpu::ColorTargetState {
            format: wgpu::TextureFormat::Rgba8Unorm,
            blend: None,
            write_mask: wgpu::ColorWrites::ALL,
        },
    })
}

const COPY: &str = r#"
struct Crop { scale: vec4<f32> }
@group(0) @binding(0) var<uniform> crop: Crop;
@group(0) @binding(1) var image: texture_2d<f32>;
@group(0) @binding(2) var sampling: sampler;
struct Varying { @builtin(position) position: vec4<f32>, @location(0) uv: vec2<f32> }
@vertex fn vertex(@builtin(vertex_index) id: u32) -> Varying {
    let points = array<vec2<f32>, 6>(vec2(0.0,0.0),vec2(0.0,1.0),vec2(1.0,1.0),
        vec2(0.0,0.0),vec2(1.0,1.0),vec2(1.0,0.0));
    let uv = points[id];
    return Varying(vec4(uv.x*2.0-1.0,1.0-uv.y*2.0,0.0,1.0),uv*crop.scale.xy);
}
@fragment fn fragment(value: Varying) -> @location(0) vec4<f32> {
    return textureSampleLevel(image,sampling,value.uv,0.0);
}
"#;

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use wlr_content::{
        PassGeometry, PreparedUniform,
        shader::model::{InterfaceVar, PipelineInput, SamplerBinding, ValueType},
    };

    pub(super) fn info() -> TextureInfo {
        TextureInfo {
            storage: [8, 4],
            logical: [7, 3],
            flags: 2,
            sampling: TextureSampling {
                address: TextureAddress::ClampToEdge,
                mag: TextureFilter::Linear,
                min: TextureFilter::Linear,
                mip: TextureFilter::Linear,
            },
            mip_extents: vec![[8, 4], [4, 2], [2, 1]],
        }
    }

    #[test]
    fn exact_mips_and_crop_target_are_reserved_without_double_charging_current_image() {
        let info = info();
        let mips = info
            .mip_extents
            .iter()
            .map(|&[width, height]| MaterialLevel {
                width,
                height,
                bytes: vec![0; (width * height * 4) as usize],
            })
            .collect();
        let texture = MaterialTexture {
            info,
            texels: TexelLayout::Rgba8,
            mips,
        };
        assert_eq!(rgba_material_bytes(&texture).unwrap(), (32 + 8 + 2) * 4);
        let copy = SourceCopy {
            texels: TexelLayout::Rgba8,
            info: texture.info,
            additional_mips: Vec::new(),
        };
        assert_eq!(copy_bytes(&copy).unwrap(), 7 * 3 * 4 + 16);
        assert!(source_bytes(material_level(&texture.mips[0]), &copy, false).is_err());
    }

    #[test]
    fn static_copy_uploads_only_lod0_but_validates_entire_retained_chain() {
        let metadata = info();
        let mut levels: Vec<_> = metadata
            .mip_extents
            .iter()
            .map(|&[width, height]| MaterialLevel {
                width,
                height,
                bytes: vec![37; (width * height * 4) as usize],
            })
            .collect();
        let mip_zero = levels.remove(0);
        let source = material_level(&mip_zero);
        let mut copy = SourceCopy {
            texels: TexelLayout::Rgba8,
            info: metadata,
            additional_mips: levels,
        };
        assert_eq!(source_bytes(source, &copy, false).unwrap(), 168);
        assert_eq!(source_upload_bytes(source, &copy, false).unwrap(), 128);
        assert_eq!(copy_bytes(&copy).unwrap(), 100);
        assert_eq!(copy.info.mip_extents, [[8, 4], [4, 2], [2, 1]]);
        assert_eq!(copy.additional_mips.len(), 2, "CPU ownership is unchanged");
        // Full-mip authored material policy stays intact, independently of COPY.
        assert_eq!(
            mip_chain_bytes(
                &copy.info,
                std::iter::once(source).chain(copy.additional_mips.iter().map(material_level)),
                TexelLayout::Rgba8,
                false,
                false,
            )
            .unwrap(),
            168
        );
        copy.additional_mips[1].bytes.pop();
        assert!(
            source_upload_bytes(source, &copy, false).is_err(),
            "unused GPU mip is still validated"
        );
        copy.additional_mips[1].bytes.push(37);
        copy.info.logical[0] = 9;
        assert!(
            source_upload_bytes(source, &copy, false).is_err(),
            "logical bounds unchanged"
        );
    }

    #[test]
    fn mip_layout_and_dimensions_fail_before_driver() {
        let mut texture = MaterialTexture {
            info: info(),
            texels: TexelLayout::Rgba8,
            mips: vec![MaterialLevel {
                width: 8,
                height: 4,
                bytes: vec![0; 128],
            }],
        };
        texture.info.mip_extents = vec![[8, 4]];
        texture.info.logical = [9, 3];
        assert!(rgba_material_bytes(&texture).is_err());
        texture.info.logical = [7, 3];
        texture.mips[0].bytes.pop();
        assert!(rgba_material_bytes(&texture).is_err());
        assert!(rgba_bytes([8193, 1]).is_err());
        assert!(rgba_bytes([1, 8193]).is_err());
        assert!(rgba_bytes([0, 1]).is_err());
    }

    #[test]
    fn r8_material_byte_count_checks_native_length() {
        let mut texture = MaterialTexture {
            info: TextureInfo {
                storage: [2, 2],
                logical: [2, 2],
                mip_extents: vec![[2, 2]],
                ..info()
            },
            texels: TexelLayout::R8,
            mips: vec![MaterialLevel {
                width: 2,
                height: 2,
                bytes: vec![31; 4],
            }],
        };
        assert_eq!(material_bytes(&texture, false).unwrap(), 4);
        texture.mips[0].bytes.resize(16, 31);
        assert!(material_bytes(&texture, false).is_err());
    }

    /// Decision `scene/texture-side-limit-8192`: the side is the requested device limit; an 8K UHD source
    /// (33.2 Mtexel, above the former 32 Mtexel cap) and a full 8192² texture
    /// are admitted and left to the scene GPU budget.
    #[test]
    fn texture_extent_is_bounded_by_device_side_not_texel_count() {
        assert_eq!(rgba_bytes([7680, 4320]).unwrap(), 7680 * 4320 * 4);
        assert_eq!(rgba_bytes([8192, 8192]).unwrap(), 8192 * 8192 * 4);
    }

    pub(crate) fn ready() -> AuthoredPass {
        let pipeline = PipelineInput {
            label: "an-unregistered-new-material".into(),
            vertex: "#version 450\nlayout(location=0) in vec3 position;layout(location=1) in vec2 texcoord;layout(location=0) out vec2 uv;void main(){uv=texcoord;gl_Position=vec4(position,1.0);}".into(),
            fragment: "#version 450\nlayout(set=0,binding=4) uniform texture2D image;layout(set=0,binding=5) uniform sampler sampling;layout(location=0) in vec2 uv;layout(location=0) out vec4 color;void main(){color=texture(sampler2D(image,sampling),uv);}".into(),
            attributes: vec![InterfaceVar { name:"position".into(),ty:ValueType::Vec3,array_len:1,location:0 },
                InterfaceVar { name:"texcoord".into(),ty:ValueType::Vec2,array_len:1,location:1 }],
            varyings: vec![InterfaceVar { name:"uv".into(),ty:ValueType::Vec2,array_len:1,location:0 }],
            uniform_blocks: Vec::new(), samplers: vec![SamplerBinding {
                slot:1,texture_binding:4,sampler_binding:5,stages:vec![Stage::Fragment],asset:Some("first-party-synthetic".into()) }],
            closure:Vec::new(),combos:BTreeMap::new(),discovered_combos:BTreeMap::new(),source_sha256:String::new(),
        };
        let program = compiler::compile(&pipeline, CompilerRoute::NagaGlsl).unwrap();
        let metadata = info();
        let levels = metadata
            .mip_extents
            .iter()
            .map(|&[width, height]| MaterialLevel {
                width,
                height,
                bytes: vec![17; (width * height * 4) as usize],
            })
            .collect();
        AuthoredPass {
            context: PassContext::Effect,
            constant_zero_alpha: false,
            pipeline,
            program,
            uniforms: Vec::new(),
            textures: BTreeMap::from([(
                1,
                PassTexture::Asset(MaterialTexture {
                    texels: TexelLayout::Rgba8,
                    info: metadata,
                    mips: levels,
                }),
            )]),
            media_thumbnails: BTreeMap::new(),
            geometry: PassGeometry {
                bytes: vec![0; 120],
                stride: 20,
                vertex_count: 6,
                attributes: vec![
                    PassAttribute {
                        location: 0,
                        components: 3,
                        offset: 0,
                    },
                    PassAttribute {
                        location: 1,
                        components: 2,
                        offset: 12,
                    },
                ],
            },
            output_extent: [7, 3],
            output_scale: None,
            source_copy: None,
        }
    }

    #[test]
    fn host_value_spans_must_be_aligned_in_bounds_and_disjoint() {
        use wlr_content::{HostUniform, HostUniformKind};
        let with = |time: Vec<u32>, host: Vec<HostUniform>| {
            let mut pass = ready();
            pass.pipeline
                .uniform_blocks
                .push(wlr_content::shader::model::UniformBlock {
                    stage: Stage::Vertex,
                    binding: 0,
                    byte_len: 96,
                    fields: Vec::new(),
                });
            pass.uniforms.push(PreparedUniform {
                binding: 0,
                bytes: vec![0; 96],
                time_offsets: time,
                audio_spectrum: Vec::new(),
                host_values: host,
                scripted: Vec::new(),
                animated: Vec::new(),
            });
            reserve(&pass, false)
        };
        let matrix = |offset| HostUniform {
            offset,
            kind: HostUniformKind::LayerModelMatrix,
        };
        let parallax = |offset| HostUniform {
            offset,
            kind: HostUniformKind::ParallaxPosition,
        };
        assert!(with(vec![88], vec![matrix(0), parallax(64)]).is_ok());
        assert!(
            with(Vec::new(), vec![matrix(8)]).is_err(),
            "misaligned matrix"
        );
        assert!(
            with(Vec::new(), vec![parallax(4)]).is_err(),
            "misaligned vec2"
        );
        assert!(with(Vec::new(), vec![matrix(48)]).is_err(), "out of bounds");
        assert!(
            with(Vec::new(), vec![matrix(0), parallax(56)]).is_err(),
            "overlap"
        );
        assert!(
            with(vec![68], vec![parallax(64)]).is_err(),
            "overlaps the clock"
        );
    }

    #[test]
    fn scripted_constant_spans_are_aligned_in_bounds_and_disjoint() {
        let with = |time: Vec<u32>, scripted: Vec<(u32, u8)>| {
            let mut pass = ready();
            pass.pipeline
                .uniform_blocks
                .push(wlr_content::shader::model::UniformBlock {
                    stage: Stage::Vertex,
                    binding: 0,
                    byte_len: 48,
                    fields: Vec::new(),
                });
            pass.uniforms.push(PreparedUniform {
                binding: 0,
                bytes: vec![0; 48],
                time_offsets: time,
                audio_spectrum: Vec::new(),
                host_values: Vec::new(),
                scripted: scripted
                    .into_iter()
                    .map(|(offset, components)| wlr_content::ScriptedUniform {
                        offset,
                        components,
                        key: "k".into(),
                        owner: wlr_content::ScriptOwner::Base,
                    })
                    .collect(),
                animated: Vec::new(),
            });
            reserve(&pass, false)
        };
        assert!(with(vec![12], vec![(0, 3), (16, 4), (32, 1), (40, 2)]).is_ok());
        assert!(with(Vec::new(), vec![(4, 3)]).is_err(), "misaligned vec3");
        assert!(with(Vec::new(), vec![(2, 1)]).is_err(), "misaligned float");
        assert!(with(Vec::new(), vec![(40, 4)]).is_err(), "out of bounds");
        assert!(with(Vec::new(), vec![(0, 4), (8, 2)]).is_err(), "overlap");
        assert!(with(vec![32], vec![(32, 1)]).is_err(), "overlaps the clock");
        assert!(with(Vec::new(), vec![(0, 0)]).is_err(), "no components");
    }

    #[test]
    fn property_animation_constant_spans_are_aligned_in_bounds_and_disjoint() {
        use wlr_content::{AnimatedUniform, HostUniform, HostUniformKind, PropertyAnimation};

        let with = |offset, components, clock, script, host| {
            let mut pass = ready();
            pass.pipeline
                .uniform_blocks
                .push(wlr_content::shader::model::UniformBlock {
                    stage: Stage::Vertex,
                    binding: 0,
                    byte_len: 32,
                    fields: Vec::new(),
                });
            let animation = PropertyAnimation::from_json(
                &serde_json::json!({
                    "c0": [{"frame": 0, "value": 1}],
                    "options": {"fps": 1, "length": 1, "mode": "single"}
                }),
                &[0.0; 3],
                "material.json",
                "k",
            )
            .unwrap();
            pass.uniforms.push(PreparedUniform {
                binding: 0,
                bytes: vec![0; 32],
                time_offsets: vec![clock],
                audio_spectrum: Vec::new(),
                host_values: vec![HostUniform {
                    offset: host,
                    kind: HostUniformKind::PointerPosition,
                }],
                scripted: vec![wlr_content::ScriptedUniform {
                    offset: script,
                    components: 1,
                    key: "s".into(),
                    owner: wlr_content::ScriptOwner::Base,
                }],
                animated: vec![AnimatedUniform {
                    offset,
                    components,
                    key: "k".into(),
                    animation: animation.into(),
                }],
            });
            reserve(&pass, false)
        };
        assert!(with(16, 3, 28, 12, 0).is_ok(), "a scalar may follow a vec3");
        assert!(with(16, 3, 20, 12, 0).is_err(), "overlaps the clock");
        assert!(
            with(16, 3, 28, 24, 0).is_err(),
            "overlaps a scripted constant"
        );
        assert!(with(16, 3, 28, 12, 16).is_err(), "overlaps a host value");
        assert!(with(20, 3, 28, 12, 0).is_err(), "misaligned vec3");
        assert!(with(32, 3, 28, 12, 0).is_err(), "out of bounds");
        assert!(with(16, 0, 28, 12, 0).is_err(), "no components");
    }

    #[test]
    fn sparse_ready_resources_and_buffers_are_reserved_and_invalid_pairs_refused() {
        let mut pass = ready();
        assert_eq!(
            reserve(&pass, false).unwrap(),
            7 * 3 * 4 + 120 + (32 + 8 + 2) * 4
        );
        pass.textures.clear();
        assert!(
            reserve(&pass, false)
                .unwrap_err()
                .to_string()
                .contains("missing active")
        );
        let mut pass = ready();
        pass.geometry.attributes[1].components = 3;
        assert!(reserve(&pass, false).is_err());
        let mut pass = ready();
        pass.uniforms.push(PreparedUniform {
            binding: 0,
            bytes: vec![0; 16],
            time_offsets: vec![16],
            audio_spectrum: Vec::new(),
            host_values: Vec::new(),
            scripted: Vec::new(),
            animated: Vec::new(),
        });
        assert!(reserve(&pass, false).is_err());
    }

    /// The frontend refuses an interface the device would reject at pipeline
    /// creation: the renderer requests the default limits.
    #[test]
    fn frontend_interface_limit_fits_the_requested_device_limits() {
        let limits = wgpu::Limits::default();
        let frontend = wlr_content::shader::frontend::INTERFACE_LOCATIONS;
        assert!(frontend <= limits.max_inter_stage_shader_variables);
        assert!(frontend <= limits.max_vertex_attributes);
    }

    #[test]
    fn spectrum_upload_places_each_band_in_its_std140_slot() {
        use wlr_content::{AudioChannel, AudioResolution, AudioSpectrumUniform};
        let mut spectrum = wlr_content::AudioSpectrum::SILENT;
        for (resolution, scale) in [
            (AudioResolution::Bands16, 1000.),
            (AudioResolution::Bands32, 2000.),
            (AudioResolution::Bands64, 3000.),
        ] {
            for band in 0..resolution.bands() {
                let value = scale + band as f32;
                match resolution {
                    AudioResolution::Bands16 => {
                        spectrum.bands16[0][band] = value;
                        spectrum.bands16[1][band] = value + 100.;
                    }
                    AudioResolution::Bands32 => {
                        spectrum.bands32[0][band] = value;
                        spectrum.bands32[1][band] = value + 100.;
                    }
                    AudioResolution::Bands64 => {
                        spectrum.bands64[0][band] = value;
                        spectrum.bands64[1][band] = value + 100.;
                    }
                }
            }
            for (channel, base) in [
                (AudioChannel::Left, scale),
                (AudioChannel::Right, scale + 100.),
            ] {
                let audio = AudioSpectrumUniform {
                    offset: 0,
                    channel,
                    resolution,
                };
                let bytes = spectrum_std140(&spectrum, &audio);
                let (slots, _) = bytes.as_chunks::<16>();
                for (band, slot) in slots.iter().enumerate() {
                    let value = f32::from_le_bytes(slot[..4].try_into().unwrap());
                    if band < resolution.bands() {
                        assert_eq!(value, base + band as f32, "{resolution:?} {channel:?}");
                    } else {
                        assert_eq!(value, 0., "bytes past the array are never uploaded");
                    }
                    assert!(slot[4..].iter().all(|byte| *byte == 0));
                }
                assert_eq!(audio.bytes() as usize, resolution.bands() * 16);
            }
        }
    }

    #[test]
    fn trusted_copy_shader_validates_under_the_same_finite_profile_without_a_driver() {
        let mut program = ready().program;
        program.vertex.wgsl = COPY.into();
        program.vertex.entry_point = "vertex".into();
        program.fragment.wgsl = COPY.into();
        program.fragment.entry_point = "fragment".into();
        compiler::admit_gpu(&program).expect("generic copy WGSL is validated CPU-side");
    }

    #[test]
    fn captured_preparation_fault_returns_error_and_drops_prepared_resources_without_unwinding() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct Resource<'a>(&'a AtomicUsize);
        impl Drop for Resource<'_> {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let dropped = AtomicUsize::new(0);
        let outcome = std::panic::catch_unwind(|| {
            let prepared = Ok(vec![Resource(&dropped), Resource(&dropped)]);
            finish_preparation(
                prepared,
                Some(RenderError::Initialization(
                    "injected captured allocation failure".into(),
                )),
            )
        });
        assert!(matches!(outcome, Ok(Err(RenderError::Initialization(_)))));
        assert_eq!(dropped.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn source_metadata_and_authored_effect_share_exactly_one_initial_copy() {
        let mut pass = ready();
        let mut metadata = info();
        metadata.mip_extents = vec![[8, 4]];
        let mut image = SceneImage {
            pivot: [0.; 2],
            initially_visible: true,
            source: ImageSource::TextureWithInfo {
                image: MaterialLevel {
                    width: 8,
                    height: 4,
                    bytes: vec![0; 128],
                },
                copy: SourceCopy {
                    texels: TexelLayout::Rgba8,
                    info: metadata.clone(),
                    additional_mips: Vec::new(),
                },
            },
            origin: [0.; 3],
            parallax_depth: [0.; 2],
            perspective: false,
            size: [7., 3.],
            scale: [1.; 3],
            angles: [0.; 3],
            color: [1.; 4],
            blend_mode: wlr_content::BlendMode::Opaque,
            color_blend_mode: None,
            effects: Vec::new(),
            puppet: None,
            mesh: None,
        };
        assert!(initial_copy(&image).unwrap().is_some());
        pass.source_copy = Some(SourceCopy {
            texels: TexelLayout::Rgba8,
            info: metadata,
            additional_mips: Vec::new(),
        });
        image
            .effects
            .push(ImageEffect::AuthoredPass(Box::new(pass)));
        assert!(
            initial_copy(&image).is_err(),
            "two source copies would crop twice"
        );
        let ImageEffect::AuthoredPass(pass) = &mut image.effects[0] else {
            unreachable!()
        };
        pass.source_copy = None;
        assert!(initial_copy(&image).unwrap().is_some());
        image.effects.insert(
            0,
            ImageEffect::Tint(wlr_content::Tint {
                mask: None,
                alpha: 1.,
                color: [1.; 3],
                slot: None,
                enabled: true,
                blend_mode: 0,
            }),
        );
        assert!(
            initial_copy(&image).unwrap().is_some(),
            "normalization precedes the native pass; authored consumes its output"
        );
    }

    #[test]
    fn mixed_order_does_not_admit_raw_crop_or_later_source_resets() {
        let mut pass = ready();
        pass.source_copy = Some(SourceCopy {
            texels: TexelLayout::Rgba8,
            info: info(),
            additional_mips: Vec::new(),
        });
        let mut image = SceneImage {
            pivot: [0.; 2],
            initially_visible: true,
            source: ImageSource::Raw(wlr_content::RawImageSource::new(
                wlr_content::RawImage::Static(DecodedImage {
                    width: 7,
                    height: 3,
                    rgba: vec![0; 7 * 3 * 4],
                }),
                info().sampling,
            )),
            origin: [0.; 3],
            parallax_depth: [0.; 2],
            perspective: false,
            size: [7., 3.],
            scale: [1.; 3],
            angles: [0.; 3],
            color: [1.; 4],
            blend_mode: wlr_content::BlendMode::Opaque,
            color_blend_mode: None,
            effects: vec![ImageEffect::AuthoredPass(Box::new(pass))],
            puppet: None,
            mesh: None,
        };
        assert!(
            initial_copy(&image).is_err(),
            "Raw canvas must never be cropped/reset"
        );
        let ImageEffect::AuthoredPass(pass) = &mut image.effects[0] else {
            unreachable!()
        };
        pass.source_copy = None;
        assert!(initial_copy(&image).unwrap().is_none());
        let mut later = ready();
        later.source_copy = Some(SourceCopy {
            texels: TexelLayout::Rgba8,
            info: info(),
            additional_mips: Vec::new(),
        });
        image
            .effects
            .push(ImageEffect::AuthoredPass(Box::new(later)));
        assert!(
            initial_copy(&image).is_err(),
            "later source metadata remains a reset"
        );
    }

    #[test]
    fn enabled_and_disabled_tint_preserve_one_hoisted_initial_copy() {
        let mut pass = ready();
        pass.source_copy = Some(SourceCopy {
            texels: TexelLayout::Rgba8,
            info: info(),
            additional_mips: Vec::new(),
        });
        let mut image = SceneImage {
            pivot: [0.; 2],
            initially_visible: true,
            parallax_depth: [0.; 2],
            perspective: false,
            source: ImageSource::Texture(DecodedImage {
                width: 8,
                height: 4,
                rgba: vec![0; 128],
            }),
            origin: [0.; 3],
            size: [7., 3.],
            scale: [1.; 3],
            angles: [0.; 3],
            color: [1.; 4],
            blend_mode: wlr_content::BlendMode::Opaque,
            color_blend_mode: None,
            effects: vec![
                ImageEffect::Tint(wlr_content::Tint {
                    mask: None,
                    alpha: 1.,
                    color: [1.; 3],
                    slot: None,
                    enabled: false,
                    blend_mode: 0,
                }),
                ImageEffect::AuthoredPass(Box::new(pass)),
            ],
            puppet: None,
            mesh: None,
        };
        assert!(
            initial_copy(&image)
                .expect("disabled tint has no target")
                .is_some()
        );
        let ImageEffect::Tint(tint) = &mut image.effects[0] else {
            unreachable!()
        };
        tint.enabled = true;
        assert_eq!(
            initial_copy(&image).unwrap().unwrap().info.logical,
            [7, 3],
            "enabled native pass consumes the same once-normalized target"
        );
        let ImageEffect::AuthoredPass(pass) = &mut image.effects[1] else {
            unreachable!()
        };
        pass.output_extent = [8, 4];
        assert!(
            initial_copy(&image).is_err(),
            "logical extent remains strict"
        );
    }

    pub(crate) fn local_image() -> SceneImage {
        let sampling = info().sampling;
        let mut metadata = info();
        metadata.mip_extents = vec![[8, 4]];
        let mut first = ready();
        first.context = PassContext::LocalEffect(wlr_content::LocalPass {
            scope: 2,
            draw: 0,
            ingress_extent: [7, 3],
            output_sampling: sampling,
            pixel_quad: false,
        });
        first.output_extent = [3, 1];
        first.textures.insert(
            1,
            PassTexture::LocalTarget {
                id: wlr_content::LocalTargetId {
                    scope: 2,
                    version: 0,
                },
                extent: [7, 3],
                sampling,
                anisotropy: 1,
            },
        );
        let mut second = ready();
        second.context = PassContext::LocalEffect(wlr_content::LocalPass {
            scope: 2,
            draw: 1,
            ingress_extent: [7, 3],
            output_sampling: sampling,
            pixel_quad: false,
        });
        second.textures.insert(
            1,
            PassTexture::LocalTarget {
                id: wlr_content::LocalTargetId {
                    scope: 2,
                    version: 1,
                },
                extent: [3, 1],
                sampling,
                anisotropy: 8,
            },
        );
        SceneImage {
            pivot: [0.; 2],
            initially_visible: true,
            source: ImageSource::TextureWithInfo {
                image: MaterialLevel {
                    width: 8,
                    height: 4,
                    bytes: vec![0; 128],
                },
                copy: SourceCopy {
                    texels: TexelLayout::Rgba8,
                    info: metadata,
                    additional_mips: Vec::new(),
                },
            },
            origin: [0.; 3],
            parallax_depth: [0.; 2],
            perspective: false,
            size: [7., 3.],
            scale: [1.; 3],
            angles: [0.; 3],
            color: [1.; 4],
            blend_mode: wlr_content::BlendMode::Opaque,
            color_blend_mode: None,
            effects: vec![
                ImageEffect::AuthoredPass(Box::new(first)),
                ImageEffect::AuthoredPass(Box::new(second)),
            ],
            puppet: None,
            mesh: None,
        }
    }
    #[test]
    fn local_version_extent_sampler_and_scope_are_admitted_before_any_driver() {
        let image = local_image();
        local_targets::validate(&image).unwrap();
        for mutation in 0..6 {
            let mut image = local_image();
            let ImageEffect::AuthoredPass(pass) = &mut image.effects[1] else {
                unreachable!()
            };
            let PassTexture::LocalTarget {
                id,
                extent,
                sampling,
                anisotropy,
            } = pass.textures.get_mut(&1).unwrap()
            else {
                unreachable!()
            };
            match mutation {
                0 => id.version = 2,   // feedback/read before write
                1 => id.scope = 3,     // another effect instance
                2 => *extent = [7, 3], // output viewport substituted for actual read
                3 => *anisotropy = 1,  // forbidden downgrade of local linear producer
                4 => sampling.address = TextureAddress::Repeat,
                5 => pass.context = PassContext::Effect,
                _ => unreachable!(),
            }
            assert!(
                local_targets::validate(&image).is_err(),
                "mutation{mutation}"
            );
        }
        let mut image = local_image();
        let ImageEffect::AuthoredPass(pass) = &mut image.effects[0] else {
            unreachable!()
        };
        let PassTexture::LocalTarget { anisotropy, .. } = pass.textures.get_mut(&1).unwrap() else {
            unreachable!()
        };
        *anisotropy = 8;
        assert!(
            local_targets::validate(&image).is_err(),
            "ingress1 is not a local8 producer"
        );
        let mut image = local_image();
        let ImageEffect::AuthoredPass(pass) = &mut image.effects[1] else {
            unreachable!()
        };
        let PassContext::LocalEffect(local) = &mut pass.context else {
            unreachable!()
        };
        local.output_sampling.address = TextureAddress::Repeat;
        assert!(
            local_targets::validate(&image).is_err(),
            "original flags2 must remain edge"
        );
    }

    #[test]
    fn procedural_base_auxiliary_slot_does_not_choose_local_fbo_flags() {
        fn set_outputs(image: &mut SceneImage, sampling: TextureSampling) {
            for effect in &mut image.effects {
                let ImageEffect::AuthoredPass(pass) = effect else {
                    unreachable!()
                };
                let PassContext::LocalEffect(local) = &mut pass.context else {
                    unreachable!()
                };
                local.output_sampling = sampling;
                for resource in pass.textures.values_mut() {
                    if let PassTexture::LocalTarget {
                        id,
                        sampling: read_sampling,
                        ..
                    } = resource
                        && id.version != 0
                    {
                        *read_sampling = sampling;
                    }
                }
            }
        }
        let clamp = info().sampling;
        let repeat = TextureSampling {
            address: TextureAddress::Repeat,
            ..clamp
        };
        let mut image = local_image();
        let mut base = ready();
        base.context = PassContext::Base;
        assert!(!base.textures.contains_key(&0));
        assert!(
            matches!(base.textures.get(&1),Some(PassTexture::Asset(texture)) if texture.info.flags==2)
        );
        image.source = ImageSource::AuthoredBase(Box::new(base));
        set_outputs(&mut image, repeat);
        local_targets::validate(&image).unwrap();
        let ImageEffect::AuthoredPass(first) = &image.effects[0] else {
            unreachable!()
        };
        assert!(
            matches!(first.textures.get(&1),Some(PassTexture::LocalTarget {sampling,anisotropy:1,..}) if *sampling==clamp),
            "existing virtual ingress remains Clamp1"
        );
        assert_eq!(
            local_targets::output_anisotropy(repeat).unwrap(),
            8,
            "new local fallback Repeat8"
        );
        set_outputs(&mut image, clamp);
        assert!(
            local_targets::validate(&image).is_err(),
            "auxiliary slot1 flags2 cannot select Clamp8"
        );
        let ImageSource::AuthoredBase(base) = &mut image.source else {
            unreachable!()
        };
        let source = base.textures.remove(&1).unwrap();
        base.textures.insert(0, source);
        local_targets::validate(&image).unwrap();
        assert_eq!(
            local_targets::output_anisotropy(clamp).unwrap(),
            8,
            "real slot0 flags2 selects Clamp8"
        );
    }
}

#[cfg(test)]
#[path = "authored_base_tests.rs"]
mod base_tests;

#[cfg(all(test, target_os = "linux"))]
#[path = "sampler_binding_tests.rs"]
mod sampler_binding_tests;

#[cfg(test)]
#[path = "physical_storage_tests.rs"]
mod physical_storage_tests;
