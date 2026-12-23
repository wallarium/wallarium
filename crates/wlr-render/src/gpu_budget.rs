//! Retained image storage ledger for GPU budget refusals and opt-in diagnostics.
use std::collections::BTreeMap;

use wlr_content::{
    AuthoredPass, ImageEffect, ImageSource, PassTexture, Scene, SceneDraw, SceneImage,
};

use super::{
    ColorBlendPath, GPU_BUDGET_REPORT_ENV, Gpu, Params, RenderError, SCENE_GPU_PROFILE_BYTES,
    SCENE_GPU_PROFILE_MIB, authored, blend_prefix_reservation, bloom_reservation, group_read,
    image_authored_passes, material_storage, particles, reserve_image, scene_thumbnails,
};

/// Reasons indexed by the last image in each rejected prefix.
#[derive(Default)]
pub(super) struct RejectedPrefixes(BTreeMap<usize, String>);

impl RejectedPrefixes {
    /// Returns the reason from the shortest rejected prefix that included this image.
    pub(super) fn reason_for(&self, image: usize) -> &str {
        self.0
            .range(image..)
            .next()
            .expect("a discarded image below the count cap belongs to a rejected prefix")
            .1
            .as_str()
    }
}

#[cfg(test)]
thread_local! {
    static IMAGE_OOM: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
pub(super) fn injected_image_oom(image_count: usize) -> Option<wgpu::Error> {
    let image = IMAGE_OOM.get().filter(|&image| image < image_count)?;
    Some(wgpu::Error::OutOfMemory {
        source: Box::new(std::io::Error::other(format!("injected image {image} OOM"))),
    })
}

fn empty_group_can_be_elided(scene: &Scene, image: &SceneImage) -> bool {
    let ImageSource::AuthoredBase(pass) = &image.source else {
        return false;
    };
    let Some(PassTexture::SceneSnapshot(read)) = pass.textures.get(&0) else {
        return false;
    };
    // Only pass and effect data that can qualify need to be copied.
    if pass.textures.len() != 1
        || !read.group
        || image
            .effects
            .iter()
            .any(|effect| !matches!(effect, ImageEffect::Tint(tint) if !tint.enabled))
    {
        return false;
    }

    // Reuse content's empty-group check with the group's own draw at ordinal zero.
    let mut pass = pass.clone();
    let mut read = *read;
    read.before_draw = 0;
    pass.textures.insert(0, PassTexture::SceneSnapshot(read));
    let isolated = Scene {
        width: scene.width,
        height: scene.height,
        clear_color: scene.clear_color,
        images: vec![SceneImage {
            source: ImageSource::AuthoredBase(pass),
            initially_visible: image.initially_visible,
            origin: image.origin,
            pivot: image.pivot,
            parallax_depth: image.parallax_depth,
            perspective: image.perspective,
            size: image.size,
            scale: image.scale,
            angles: image.angles,
            color: image.color,
            blend_mode: image.blend_mode,
            color_blend_mode: image.color_blend_mode,
            effects: image.effects.clone(),
            puppet: None,
            mesh: None,
        }],
        draw_order: Some(vec![SceneDraw::Image(0)]),
        property_animations: vec![],
        particles: vec![],
        particle_atlases: vec![],
        sounds: vec![],
        property_modules: vec![],
        bloom: None,
        parallax: None,
        camera_zoom: wlr_content::CameraZoom::ONE,
        shake: None,
    };
    isolated
        .render_draw_order()
        .is_ok_and(|order| order.is_empty())
}

/// A CPU-only plan for one prefix of the prepared images. All image indices
/// in the plan are also their original scene and live-binding indices.
pub(super) struct ScenePlan<'scene> {
    pub draw_order: Vec<SceneDraw>,
    pub composed_images: Vec<bool>,
    pub composition_format: wgpu::TextureFormat,
    pub has_snapshot: bool,
    pub blend_prefix_bytes: u64,
    pub group_images: Vec<usize>,
    pub media_thumbnails: Option<Box<scene_thumbnails::Thumbnails>>,
    pub reservation: u64,
    pub material_storage: material_storage::Plan,
    pub producers: Vec<bool>,
    pub image_plans: Vec<Option<authored::ImagePlan<'scene>>>,
    pub image_bytes_by_index: Vec<u64>,
    global_reservation: u64,
    particle_reservation: u64,
    initialization_peak: u64,
    largest_images: [(usize, u64); 4],
}

impl<'scene> ScenePlan<'scene> {
    pub fn admit<T>(
        gpu: &Gpu,
        scene: &'scene Scene,
        output_format: wgpu::TextureFormat,
        color_blend_paths: &[Option<ColorBlendPath>],
        reserved_bytes: u64,
        #[cfg(test)] draw_empty_composition_groups: bool,
        mut prepare: impl FnMut(Self) -> Result<T, RenderError>,
    ) -> Result<(T, RejectedPrefixes), RenderError> {
        let optional_limit = SCENE_GPU_PROFILE_BYTES.saturating_sub(reserved_bytes);
        // Producers precede their readers and the loader appends deferred
        // images after every initially visible image and its dependencies.
        let maximum = color_blend_paths.len();
        let mandatory = scene.images[..maximum]
            .iter()
            .rposition(|image| image.initially_visible)
            .map_or(0, |last| last + 1);
        #[cfg(not(test))]
        let draw_empty_composition_groups = false;
        let draw_order = if draw_empty_composition_groups {
            scene.validated_draw_order()
        } else {
            scene.render_draw_order()
        }
        .map_err(|error| RenderError::Input(error.to_string()))?;
        let mut elide_through: Vec<Option<usize>> = vec![None; maximum];
        if !draw_empty_composition_groups {
            for &draw in &draw_order {
                if let SceneDraw::GroupMember { group, image } = draw
                    && let Some(first) = elide_through.get_mut(group)
                {
                    *first = Some(first.map_or(image, |first| first.min(image)));
                }
            }
            // An eligible group can be elided until its lowest-index member enters the prefix.
            for (group, first) in elide_through.iter_mut().enumerate() {
                if let Some(member) = *first
                    && (member < mandatory.max(group + 1)
                        || !empty_group_can_be_elided(scene, &scene.images[group]))
                {
                    *first = None;
                }
            }
        }
        let mut candidate = maximum;
        let mut rejected = maximum + 1;
        let mut planned = Vec::<Self>::new();
        let mut reasons = RejectedPrefixes::default();
        let mut retrying_preparation = false;
        loop {
            let plan = planned
                .pop_if(|plan| plan.image_plans.len() == candidate)
                .map_or_else(
                    || {
                        Self::new(
                            gpu,
                            scene,
                            output_format,
                            &color_blend_paths[..candidate],
                            &draw_order,
                            &elide_through,
                        )
                    },
                    Ok,
                );
            let reason = match plan {
                Err(error) if candidate == mandatory => return Err(error),
                Err(error) => error.to_string(),
                Ok(plan) if candidate == mandatory && !plan.fits(SCENE_GPU_PROFILE_BYTES) => {
                    plan.report(scene);
                    return Err(plan.over_budget(scene));
                }
                Ok(plan) if candidate > mandatory && !plan.fits(optional_limit) => {
                    "scene GPU profile limit".into()
                }
                Ok(plan) if !retrying_preparation && rejected - candidate > 1 => {
                    // Retain CPU plans so GPU fallback can reuse shorter probes.
                    planned.push(plan);
                    candidate = usize::midpoint(candidate, rejected);
                    continue;
                }
                Ok(plan) => {
                    plan.report(scene);
                    match prepare(plan) {
                        Ok(renderer) => return Ok((renderer, reasons)),
                        Err(error) if candidate == mandatory => return Err(error),
                        Err(error) => {
                            retrying_preparation = true;
                            error.to_string()
                        }
                    }
                }
            };
            rejected = candidate;
            reasons.0.insert(rejected - 1, reason);
            candidate = if retrying_preparation {
                // Halving the optional tail bounds the number of GPU rebuilds.
                let next = mandatory + (rejected - mandatory) / 2;
                // Longer CPU plans cannot be reused once retry lengths descend past them.
                planned.truncate(planned.partition_point(|plan| plan.image_plans.len() <= next));
                next
            } else {
                planned.last().map_or(mandatory, |plan| {
                    usize::midpoint(plan.image_plans.len(), rejected)
                })
            };
        }
    }

    fn new(
        gpu: &Gpu,
        scene: &'scene Scene,
        output_format: wgpu::TextureFormat,
        color_blend_paths: &[Option<ColorBlendPath>],
        draw_order: &[SceneDraw],
        elide_through: &[Option<usize>],
    ) -> Result<Self, RenderError> {
        let image_count = color_blend_paths.len();
        let images = &scene.images[..image_count];
        let draw_order: Vec<_> = draw_order
            .iter()
            .copied()
            .filter(|draw| match *draw {
                SceneDraw::Image(image) => {
                    image < image_count
                        && elide_through[image].is_none_or(|member| member < image_count)
                }
                SceneDraw::GroupMember { group, image } => {
                    group < image_count && image < image_count
                }
                SceneDraw::Particles { .. } => true,
            })
            .collect();
        let mut composed_images = vec![false; image_count];
        for &draw in &draw_order {
            match draw {
                SceneDraw::Image(image) | SceneDraw::GroupMember { image, .. } => {
                    composed_images[image] = true;
                }
                SceneDraw::Particles { .. } => {}
            }
        }
        let elided_groups: Vec<_> = images
            .iter()
            .zip(&mut composed_images)
            .map(|(image, composed)| {
                let elided = !*composed && group_read(image);
                // The group remains part of cursor hit testing.
                *composed |= elided;
                elided
            })
            .collect();
        // Keep scene-resolution filtering for elided groups without bloom.
        // Bloom has its own scene-sized composition when no snapshot is needed.
        let keep_snapshot_for_present = scene.bloom.is_none() && elided_groups.contains(&true);
        let has_snapshot = keep_snapshot_for_present
            || color_blend_paths.iter().any(Option::is_some)
            || images.iter().zip(&elided_groups).any(|(image, &elided)| {
                !elided && matches!(&image.source, ImageSource::AuthoredBase(pass)
                    if pass.textures.values().any(|texture| matches!(texture, PassTexture::SceneSnapshot(_))))
            })
            || images.iter().any(wlr_content::SceneImage::copies_background)
            || particles::requires_snapshot(scene)?;
        let size = [scene.width, scene.height];
        let (composition_format, mut reservation) =
            bloom_reservation(scene, output_format, has_snapshot)?;
        if has_snapshot {
            reservation = reservation
                .checked_add(authored::rgba_bytes(size)?)
                .and_then(|n| n.checked_add(std::mem::size_of::<Params>() as u64))
                .ok_or_else(|| RenderError::Input("snapshot reservation overflow".into()))?;
        }
        let blend_prefix_bytes = blend_prefix_reservation(size, color_blend_paths)?;
        reservation = reservation
            .checked_add(blend_prefix_bytes)
            .ok_or_else(|| RenderError::Input("blend prefix reservation overflow".into()))?;
        let group_images: Vec<_> = images
            .iter()
            .zip(&elided_groups)
            .enumerate()
            .filter_map(|(index, (image, &elided))| (!elided && group_read(image)).then_some(index))
            .collect();
        for _ in &group_images {
            reservation = reservation
                .checked_add(authored::rgba_bytes(size)?)
                .ok_or_else(|| RenderError::Input("group reservation overflow".into()))?;
        }
        let media_thumbnails = scene_thumbnails::Thumbnails::new(gpu, images).map(Box::new);
        if let Some(thumbnails) = &media_thumbnails {
            reservation = reservation
                .checked_add(thumbnails.reserved_bytes())
                .ok_or_else(|| RenderError::Input("media thumbnail reservation overflow".into()))?;
        }
        let global_reservation = reservation;
        let bc = gpu.bc_textures();
        let material_storage = material_storage::Plan::for_images(images, bc)?;
        let mut producers = vec![false; images.len()];
        for texture in images
            .iter()
            .flat_map(image_authored_passes)
            .flat_map(|pass| pass.textures.values())
        {
            if let PassTexture::LayerOutput(read) = texture {
                // Content validated that reads always point to a lower index.
                producers[read.image] = true;
            }
        }
        let mut image_plans = Vec::with_capacity(images.len());
        let mut image_bytes_by_index = Vec::with_capacity(images.len());
        let mut initialization_extra = 0u64;
        let mut largest_images = [(0usize, 0u64); 4];
        for (image_index, (image, &consumed)) in images.iter().zip(&producers).enumerate() {
            if elided_groups[image_index] {
                image_plans.push(None);
                image_bytes_by_index.push(0);
                continue;
            }
            let plan = authored::ImagePlan::new(image, consumed, bc)?;
            let (bytes, extra) = reserve_image(gpu, image, &plan, &material_storage)?;
            reservation = reservation
                .checked_add(bytes)
                .ok_or_else(|| RenderError::Input("scene reservation overflow".into()))?;
            initialization_extra = initialization_extra.max(extra);
            image_plans.push(Some(plan));
            image_bytes_by_index.push(bytes);
            if let Some(position) = largest_images.iter().position(|&(_, cost)| bytes > cost) {
                largest_images[position..].rotate_right(1);
                largest_images[position] = (image_index, bytes);
            }
        }
        let particle_reservation = particles::reservation(scene)?;
        reservation = reservation
            .checked_add(particle_reservation)
            .ok_or_else(|| RenderError::Input("particle reservation overflow".into()))?;
        // COPY initializers run to completion one at a time.
        let initialization_peak = reservation
            .checked_add(initialization_extra)
            .ok_or_else(|| RenderError::Input("scene initialization peak overflow".into()))?;
        Ok(Self {
            draw_order,
            composed_images,
            composition_format,
            has_snapshot,
            blend_prefix_bytes,
            group_images,
            media_thumbnails,
            reservation,
            material_storage,
            producers,
            image_plans,
            image_bytes_by_index,
            global_reservation,
            particle_reservation,
            initialization_peak,
            largest_images,
        })
    }

    fn fits(&self, limit: u64) -> bool {
        self.initialization_peak <= limit
    }

    fn ledger(&self, scene: &Scene) -> Result<String, RenderError> {
        report_prepared(
            scene,
            self.image_plans.iter().map(Option::as_ref),
            &self.material_storage,
            self.reservation - self.global_reservation - self.particle_reservation,
            &self.largest_images,
        )
    }

    fn report(&self, scene: &Scene) {
        if report_enabled() {
            let ledger = self
                .ledger(scene)
                .unwrap_or_else(|error| format!("report failed: {error}"));
            eprintln!(
                "{}",
                format_prepare_report(
                    self.material_storage.bc_textures(),
                    self.reservation,
                    self.initialization_peak,
                    self.global_reservation,
                    self.particle_reservation,
                    &self.largest_images,
                    &ledger,
                )
            );
        }
    }

    fn over_budget(&self, scene: &Scene) -> RenderError {
        let Self {
            reservation,
            initialization_peak,
            global_reservation,
            particle_reservation,
            largest_images,
            ..
        } = self;
        let ledger = self
            .ledger(scene)
            .unwrap_or_else(|error| format!("report failed: {error}"));
        RenderError::Input(format!(
            "prepared scene exceeds {SCENE_GPU_PROFILE_MIB} MiB GPU profile: requested {reservation}, limit {SCENE_GPU_PROFILE_BYTES}, global {global_reservation}, particles {particle_reservation}, largest image chains {largest_images:?}, initialization peak {initialization_peak}; {ledger}",
        ))
    }
}

pub(super) fn report_enabled() -> bool {
    std::env::var_os(GPU_BUDGET_REPORT_ENV).is_some_and(|value| value == "1")
}

pub(super) fn format_prepare_report(
    bc: bool,
    reservation: u64,
    initialization_peak: u64,
    global_reservation: u64,
    particle_reservation: u64,
    largest_images: &[(usize, u64); 4],
    ledger: &str,
) -> String {
    format!(
        "gpu budget report: bc={bc} reservation={reservation} initialization_peak={initialization_peak} \
         global_reservation={global_reservation} particle_reservation={particle_reservation} \
         largest_images={largest_images:?}; {ledger}"
    )
}

#[derive(Debug, Default)]
struct Costs {
    uploads: u64,
    // Diagnostic subsets of uploads; eliminated old mips are NOT charged.
    source_copy_mip0: u64,
    retired_source_mip0: u64,
    source_copy_old_extra_mips: u64,
    histories: u64,
    native_targets: u64,
    authored_scratch: u64,
    // Subset of target storage, NOT an additional charge.
    final_targets: u64,
}
fn add(total: &mut u64, bytes: u64) -> Result<(), RenderError> {
    *total = total
        .checked_add(bytes)
        .ok_or_else(|| RenderError::Input("GPU refusal ledger overflow".into()))?;
    Ok(())
}
fn pass(
    pass: &AuthoredPass,
    costs: &mut Costs,
    storage: &crate::material_storage::Plan,
    shared: &mut BTreeMap<usize, u64>,
    repeated_shared: &mut u64,
) -> Result<(), RenderError> {
    add(
        &mut costs.authored_scratch,
        authored::rgba_bytes(pass.output_extent)?,
    )?;
    for (&slot, resource) in &pass.textures {
        if let Some(texture) = resource.asset_texture() {
            let bytes = authored::material_upload_bytes(
                texture,
                storage.red(pass, slot),
                storage.bc_textures(),
            )?;
            add(&mut costs.uploads, bytes)?;
            if matches!(resource, PassTexture::SharedAsset(_))
                && shared
                    .insert(std::ptr::from_ref(texture) as usize, bytes)
                    .is_some()
            {
                add(repeated_shared, bytes)?;
            }
        } else if let PassTexture::Raw(source) = resource {
            add(&mut costs.uploads, authored::rgba_bytes(source.extent())?)?;
        } else if let PassTexture::Video(binding) = resource {
            add(&mut costs.uploads, authored::rgba_bytes(binding.extent())?)?;
        }
    }
    Ok(())
}

#[cfg(test)]
pub(super) fn report(
    scene: &Scene,
    plans: &[authored::ImagePlan<'_>],
    storage: &crate::material_storage::Plan,
    image_total: u64,
    largest: &[(usize, u64); 4],
) -> Result<String, RenderError> {
    report_prepared(scene, plans.iter().map(Some), storage, image_total, largest)
}

/// Reports all retained image storage categories, with buffers as the exact residual.
/// Used after computing the scene reservation for opt-in diagnostics and budget refusals.
pub(super) fn report_prepared<'a>(
    scene: &Scene,
    plans: impl IntoIterator<Item = Option<&'a authored::ImagePlan<'a>>>,
    storage: &crate::material_storage::Plan,
    image_total: u64,
    largest: &[(usize, u64); 4],
) -> Result<String, RenderError> {
    let bc = storage.bc_textures();
    let mut costs = Costs::default();
    let mut shared = BTreeMap::new();
    let mut repeated_shared = 0;
    let mut rows = Vec::with_capacity(4);
    for (index, (image, plan)) in scene.images.iter().zip(plans).enumerate() {
        let Some(plan) = plan else { continue };
        let before = Costs {
            uploads: costs.uploads,
            source_copy_mip0: costs.source_copy_mip0,
            retired_source_mip0: costs.retired_source_mip0,
            source_copy_old_extra_mips: costs.source_copy_old_extra_mips,
            histories: costs.histories,
            native_targets: costs.native_targets,
            authored_scratch: costs.authored_scratch,
            final_targets: costs.final_targets,
        };
        let (mut extent, mut final_target) = match &image.source {
            ImageSource::Texture(_) | ImageSource::TextureWithInfo { .. } => {
                if let Some(path) = plan.source {
                    let bytes = path.reservation(&image.source, bc)?;
                    add(&mut costs.uploads, bytes.upload)?;
                    add(&mut costs.authored_scratch, bytes.target)?;
                    if let authored::SourcePath::Normalize { .. } = path {
                        add(&mut costs.source_copy_mip0, bytes.upload)?;
                        add(&mut costs.retired_source_mip0, bytes.retired_upload)?;
                        add(&mut costs.source_copy_old_extra_mips, bytes.unused_mips)?;
                    }
                    (path.metadata().info.logical, bytes.target != 0)
                } else {
                    let extent = image.source.extent();
                    add(&mut costs.uploads, authored::rgba_bytes(extent)?)?;
                    (extent, false)
                }
            }
            ImageSource::Raw(source) => {
                add(&mut costs.uploads, authored::rgba_bytes(source.extent())?)?;
                (source.extent(), false)
            }
            ImageSource::Video(binding) => {
                add(&mut costs.uploads, authored::rgba_bytes(binding.extent())?)?;
                (binding.extent(), false)
            }
            ImageSource::AuthoredBase(base) => {
                pass(base, &mut costs, storage, &mut shared, &mut repeated_shared)?;
                if authored::reads_reflection(base) {
                    add(
                        &mut costs.native_targets,
                        authored::rgba_bytes(base.output_extent)?,
                    )?;
                }
                (base.output_extent, true)
            }
        };
        for (effect_index, effect) in image.effects.iter().enumerate() {
            match effect {
                ImageEffect::CopyBackground => {
                    add(&mut costs.native_targets, authored::rgba_bytes(extent)?)?;
                    final_target = true;
                }
                ImageEffect::AuthoredPass(draw) => {
                    pass(draw, &mut costs, storage, &mut shared, &mut repeated_shared)?;
                    extent = draw.output_extent;
                    final_target = true;
                }
                ImageEffect::LocalCopy(copy) => {
                    add(&mut costs.histories, authored::rgba_bytes(copy.extent)?)?
                }
                ImageEffect::Godrays(g) => {
                    add(
                        &mut costs.uploads,
                        authored::rgba_bytes([g.noise.width, g.noise.height])?,
                    )?;
                    if let Some(mask) = &g.mask {
                        add(
                            &mut costs.uploads,
                            authored::rgba_bytes([mask.width, mask.height])?,
                        )?;
                    }
                    let half = [(extent[0] / 2).max(1), (extent[1] / 2).max(1)];
                    add(
                        &mut costs.native_targets,
                        authored::rgba_bytes(extent)? + authored::rgba_bytes(half)? * 4,
                    )?;
                    final_target = true;
                }
                ImageEffect::WaterRipple(r) => {
                    add(
                        &mut costs.uploads,
                        authored::rgba_bytes([r.mask.width, r.mask.height])?
                            + authored::rgba_bytes([r.normal.width, r.normal.height])?,
                    )?;
                    add(&mut costs.native_targets, authored::rgba_bytes(extent)?)?;
                    final_target = true;
                }
                ImageEffect::AudioPulse(p) => {
                    if let Some(mask) = &p.mask {
                        add(
                            &mut costs.uploads,
                            authored::rgba_bytes([mask.width, mask.height])?,
                        )?;
                    }
                    if plan
                        .scratch
                        .as_ref()
                        .and_then(|scratch| scratch.output(effect_index))
                        .is_none()
                    {
                        add(&mut costs.native_targets, authored::rgba_bytes(extent)?)?;
                    }
                    final_target = true;
                }
                ImageEffect::Tint(t) if t.enabled => {
                    add(&mut costs.uploads, super::native_tint::reservation(t, bc)?)?;
                    add(&mut costs.native_targets, authored::rgba_bytes(extent)?)?;
                    final_target = true;
                }
                ImageEffect::Tint(_) => {}
            }
        }
        if let Some(scratch) = &plan.scratch {
            costs.authored_scratch = costs
                .authored_scratch
                .checked_sub(scratch.saved)
                .ok_or_else(|| RenderError::Input("GPU ledger scratch underflow".into()))?;
        }
        if final_target {
            add(&mut costs.final_targets, authored::rgba_bytes(extent)?)?;
        }
        if largest
            .iter()
            .any(|(id, bytes)| *id == index && *bytes != 0)
        {
            rows.push((
                index,
                Costs {
                    uploads: costs.uploads - before.uploads,
                    source_copy_mip0: costs.source_copy_mip0 - before.source_copy_mip0,
                    retired_source_mip0: costs.retired_source_mip0 - before.retired_source_mip0,
                    source_copy_old_extra_mips: costs.source_copy_old_extra_mips
                        - before.source_copy_old_extra_mips,
                    histories: costs.histories - before.histories,
                    native_targets: costs.native_targets - before.native_targets,
                    authored_scratch: costs.authored_scratch - before.authored_scratch,
                    final_targets: costs.final_targets - before.final_targets,
                },
            ));
        }
    }
    let mut storage = 0;
    for bytes in [
        costs.uploads,
        costs.histories,
        costs.native_targets,
        costs.authored_scratch,
    ] {
        add(&mut storage, bytes)?;
    }
    let buffers = image_total.checked_sub(storage).ok_or_else(|| {
        RenderError::Input("GPU refusal ledger exceeds validated reservation".into())
    })?;
    Ok(format!(
        "image storage {costs:?}, non-copy uploads {}, buffers {buffers}, repeated SharedAsset upload bytes {repeated_shared}, unique SharedAsset owners {}, largest image storage {rows:?}",
        costs.uploads - costs.source_copy_mip0,
        shared.len()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ImageTarget, MAX_TEXTURE_SIDE, SceneRenderer, UPLOAD_STAGING_FLUSH_BYTES_OVERRIDE,
        UPLOAD_STAGING_FLUSH_FAULT, UploadStagingFlushFault,
    };
    use std::time::Duration;
    use wlr_content::shader::{compiler, model::CompilerRoute};
    use wlr_content::{BlendMode, DecodedImage, PassContext, SceneSnapshotRead};

    const OUTPUT_SIZE: [u32; 2] = [512, 256];
    const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;
    const PIXEL: [u8; 4] = [17, 83, 201, 255];

    fn image(
        source: ImageSource,
        initially_visible: bool,
        effects: Vec<ImageEffect>,
    ) -> SceneImage {
        SceneImage {
            pivot: [0.; 2],
            initially_visible,
            source,
            origin: [1., 0.5, 0.],
            parallax_depth: [0.; 2],
            perspective: false,
            size: [2., 1.],
            scale: [1.; 3],
            angles: [0.; 3],
            color: [1.; 4],
            blend_mode: BlendMode::Opaque,
            color_blend_mode: None,
            effects,
            puppet: None,
            mesh: None,
        }
    }

    fn texture_image(initially_visible: bool, pixel: [u8; 4]) -> SceneImage {
        image(
            ImageSource::Texture(DecodedImage {
                width: 1,
                height: 1,
                rgba: pixel.to_vec(),
            }),
            initially_visible,
            vec![],
        )
    }

    fn scene_with_images(images: Vec<SceneImage>) -> Scene {
        Scene {
            width: 2,
            height: 1,
            clear_color: [0.; 4],
            images,
            draw_order: None,
            particles: vec![],
            particle_atlases: vec![],
            sounds: vec![],
            property_animations: vec![],
            property_modules: vec![],
            bloom: None,
            parallax: None,
            camera_zoom: wlr_content::CameraZoom::ONE,
            shake: None,
        }
    }

    fn prepare_with_reserve(gpu: &Gpu, reserved_bytes: u64) -> (SceneRenderer, u64) {
        // Six almost-256 MiB targets leave less than 1 MiB free. Distinct extents
        // prevent scratch reuse, and the material itself uses only tiny textures.
        let mut base = authored::tests::ready();
        base.output_extent = [MAX_TEXTURE_SIDE; 2];
        let effects = (1..6)
            .map(|rows| {
                let mut pass = base.clone();
                pass.output_extent[1] -= rows;
                ImageEffect::AuthoredPass(Box::new(pass))
            })
            .collect();
        base.context = PassContext::Base;
        let hidden = image(ImageSource::AuthoredBase(Box::new(base)), false, effects);
        let scene = scene_with_images(vec![texture_image(true, PIXEL), hidden]);

        // Exercise admission on the CPU first, so a regression fails before
        // the renderer can allocate the oversized chain.
        let plan = |reserve| {
            ScenePlan::admit(gpu, &scene, FORMAT, &[None; 2], reserve, false, Ok)
                .map(|(plan, _)| plan)
        };
        let unreserved = plan(0).expect("both layers fit the full scene profile");
        assert_eq!(unreserved.image_plans.len(), 2);
        assert!(unreserved.reservation + reserved_bytes > SCENE_GPU_PROFILE_BYTES);
        let admitted = plan(reserved_bytes).expect("the visible layer fits with the reserve");
        assert_eq!(admitted.image_plans.len(), 1);
        assert!(admitted.reservation + reserved_bytes <= SCENE_GPU_PROFILE_BYTES);

        let (renderer, warnings) = wlr_content::collect_warnings(|| {
            SceneRenderer::new_with_reserved(gpu, &scene, FORMAT, reserved_bytes)
        });
        let renderer = renderer.expect("prepare the visible layer");
        assert_eq!(renderer.discarded_images(), 1..2);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert_eq!(warnings[0].asset, "scene");
        assert_eq!(
            warnings[0].message,
            "hidden image 1 was not prepared: scene GPU profile limit; it cannot be shown live"
        );
        (renderer, unreserved.reservation)
    }

    #[test]
    fn optional_gpu_failure_keeps_visible_frame() {
        const FAILED: usize = 2;

        struct RestoreOom(Option<usize>);
        impl Drop for RestoreOom {
            fn drop(&mut self) {
                IMAGE_OOM.set(self.0);
            }
        }

        let gpu = Gpu::new(Gpu::instance(), None).expect("GPU required for the visible frame");
        let mut scene = scene_with_images(vec![texture_image(true, PIXEL)]);
        let capture = |renderer: &mut SceneRenderer| {
            renderer
                .capture(&gpu, [2, 1], Duration::ZERO, 0)
                .expect("capture the first visible frame")
        };
        let mut control = SceneRenderer::new(&gpu, &scene, FORMAT).expect("prepare control scene");
        let control_frame = capture(&mut control);
        assert_eq!(control_frame, PIXEL.repeat(2));
        drop(control);
        // This hidden image should stay admitted when the one after it fails.
        scene.images.push(texture_image(false, [255; 4]));

        for late_oom in [false, true] {
            scene.images.push(if late_oom {
                texture_image(true, [255; 4])
            } else {
                authored::tests::local_image()
            });
            let prepare = |scene: &Scene| {
                if late_oom {
                    let _restore = RestoreOom(IMAGE_OOM.replace(Some(FAILED)));
                    SceneRenderer::new(&gpu, scene, FORMAT)
                } else {
                    authored::without_anisotropic_filtering(|| {
                        SceneRenderer::new(&gpu, scene, FORMAT)
                    })
                }
            };

            scene.images.push(texture_image(false, [255; 4]));
            let mandatory_error = prepare(&scene).expect_err("mandatory image failure is fatal");
            scene.images.pop();
            match &mandatory_error {
                RenderError::Preparation {
                    stage: "scene",
                    source: wgpu::Error::OutOfMemory { source },
                } if late_oom => assert_eq!(source.to_string(), "injected image 2 OOM"),
                RenderError::Input(message) if !late_oom => {
                    assert!(message.contains("requires anisotropy8; adapter capability absent"));
                }
                other => panic!("unexpected mandatory failure: {other:?}"),
            }
            scene.images[FAILED].initially_visible = false;
            let (renderer, warnings) = wlr_content::collect_warnings(|| prepare(&scene));
            let mut renderer = renderer.expect("prepare the scene with a failing hidden image");
            assert_eq!(renderer.discarded_images(), FAILED..FAILED + 1);
            assert_eq!(warnings.len(), 1, "{warnings:?}");
            assert_eq!(warnings[0].asset, "scene");
            assert_eq!(
                warnings[0].message,
                format!(
                    "hidden image {FAILED} was not prepared: {mandatory_error}; it cannot be shown live"
                )
            );
            assert_eq!(capture(&mut renderer), control_frame);
            scene.images.pop();
        }
    }

    const RETRY_FAILED_IMAGE: usize = 2;

    fn prepare_with_retry_upload_fault(
        gpu: &Gpu,
        fault: Option<UploadStagingFlushFault>,
    ) -> Result<(SceneRenderer, RejectedPrefixes), RenderError> {
        struct RestoreFaults {
            image_oom: Option<usize>,
            flush_fault: Option<UploadStagingFlushFault>,
        }
        impl Drop for RestoreFaults {
            fn drop(&mut self) {
                IMAGE_OOM.set(self.image_oom);
                UPLOAD_STAGING_FLUSH_FAULT.set(self.flush_fault);
            }
        }

        let scene = scene_with_images(vec![
            texture_image(true, PIXEL),
            texture_image(false, [255; 4]),
            texture_image(false, [255; 4]),
        ]);
        let _restore = RestoreFaults {
            image_oom: IMAGE_OOM.replace(Some(RETRY_FAILED_IMAGE)),
            flush_fault: UPLOAD_STAGING_FLUSH_FAULT.replace(fault),
        };
        SceneRenderer::prepare_with_admission(gpu, &scene, FORMAT, 0, false, false)
    }

    #[test]
    fn retry_upload_staging_flush_failure_is_fatal() {
        let gpu = Gpu::new(Gpu::instance(), None).expect("GPU required for scene preparation");
        let (renderer, rejected) = prepare_with_retry_upload_fault(&gpu, None)
            .expect("prepare a shorter prefix after OOM");
        assert_eq!(
            renderer.discarded_images(),
            RETRY_FAILED_IMAGE..RETRY_FAILED_IMAGE + 1
        );
        assert!(
            rejected
                .reason_for(RETRY_FAILED_IMAGE)
                .contains("Out of Memory")
        );
        drop(renderer);

        let Err(error) =
            prepare_with_retry_upload_fault(&gpu, Some(UploadStagingFlushFault::PollFailure))
        else {
            panic!("a failed upload staging flush must abort scene preparation");
        };
        assert!(
            matches!(&error, RenderError::UploadFlush(message) if message == "injected poll failure"),
            "unexpected retry failure: {error:?}"
        );
    }

    #[test]
    fn retry_upload_staging_submit_failure_reports_its_cause() {
        let gpu = Gpu::new(Gpu::instance(), None).expect("GPU required for scene preparation");
        let Err(error) =
            prepare_with_retry_upload_fault(&gpu, Some(UploadStagingFlushFault::SubmitValidation))
        else {
            panic!("a failed upload staging submit must abort scene preparation");
        };
        assert!(
            matches!(&error, RenderError::UploadFlush(message) if message.starts_with("submit: ")),
            "unexpected retry failure: {error:?}"
        );
    }

    #[test]
    fn candidate_upload_staging_flush_failure_is_fatal() {
        struct RestoreFlush {
            threshold: Option<u64>,
            fault: Option<UploadStagingFlushFault>,
        }
        impl Drop for RestoreFlush {
            fn drop(&mut self) {
                UPLOAD_STAGING_FLUSH_BYTES_OVERRIDE.set(self.threshold);
                UPLOAD_STAGING_FLUSH_FAULT.set(self.fault);
            }
        }

        let gpu = Gpu::new(Gpu::instance(), None).expect("GPU required for scene preparation");
        let scene = scene_with_images(vec![
            texture_image(true, PIXEL),
            texture_image(false, [255; 4]),
            texture_image(false, [255; 4]),
        ]);
        // Every texture upload flushes; only the first flush fails, so the
        // retry drain and a shorter candidate would otherwise succeed.
        let _restore = RestoreFlush {
            threshold: UPLOAD_STAGING_FLUSH_BYTES_OVERRIDE.replace(Some(1)),
            fault: UPLOAD_STAGING_FLUSH_FAULT
                .replace(Some(UploadStagingFlushFault::PollFailureOnce)),
        };
        let result = SceneRenderer::prepare_with_admission(&gpu, &scene, FORMAT, 0, false, false);
        let Err(error) = result else {
            panic!("a flush failure while building a candidate must abort scene preparation");
        };
        assert!(
            matches!(&error, RenderError::UploadFlush(message) if message == "injected poll failure"),
            "unexpected candidate failure: {error:?}"
        );
    }

    #[test]
    fn retry_upload_staging_scope_error_keeps_retrying() {
        let gpu = Gpu::new(Gpu::instance(), None).expect("GPU required for scene preparation");
        let (renderer, rejected) =
            prepare_with_retry_upload_fault(&gpu, Some(UploadStagingFlushFault::Validation))
                .expect("prepare a shorter prefix after the retry flush reports a scope error");
        assert_eq!(
            renderer.discarded_images(),
            RETRY_FAILED_IMAGE..RETRY_FAILED_IMAGE + 1
        );
        assert!(
            rejected
                .reason_for(RETRY_FAILED_IMAGE)
                .contains("Out of Memory")
        );
    }

    #[test]
    fn optional_gpu_failures_bound_retries_and_explain_discards() {
        const HIDDEN: usize = 200;
        const IMAGE_COUNT: usize = HIDDEN + 1;

        let gpu = Gpu::new(Gpu::instance(), None).expect("GPU required for scene planning");
        let scene = scene_with_images(
            (0..IMAGE_COUNT)
                .map(|image| texture_image(image == 0, PIXEL))
                .collect(),
        );
        let failure =
            |count| RenderError::Input(format!("injected failure preparing {count} images"));
        let mut attempts = Vec::new();
        let (admitted, reasons) = ScenePlan::admit(
            &gpu,
            &scene,
            FORMAT,
            &[None; IMAGE_COUNT],
            0,
            false,
            |plan| {
                let count = plan.image_plans.len();
                attempts.push(count);
                if count == 1 {
                    Ok(count)
                } else {
                    Err(failure(count))
                }
            },
        )
        .expect("the visible prefix prepares successfully");

        assert_eq!(admitted, 1);
        assert_eq!(attempts.first(), Some(&IMAGE_COUNT));
        assert!(
            attempts.len() <= HIDDEN.ilog2() as usize + 2,
            "too many preparation attempts: {attempts:?}"
        );
        for image in admitted..IMAGE_COUNT {
            let rejected = attempts
                .iter()
                .rev()
                .copied()
                .find(|&count| image < count)
                .expect("each discarded image was in a failed attempt");
            assert_eq!(
                reasons.reason_for(image),
                failure(rejected).to_string(),
                "hidden image {image}"
            );
        }
    }

    #[test]
    fn dropping_last_member_elides_group_target() {
        let gpu = Gpu::new(Gpu::instance(), None).expect("GPU required for frame comparison");
        let mut base = authored::tests::ready();
        base.context = PassContext::Base;
        base.output_extent = [2, 1];
        let sampler = &mut base.pipeline.samplers[0];
        sampler.slot = 0;
        sampler.texture_binding = 2;
        sampler.sampler_binding = 3;
        sampler.asset = Some("_rt_FullFrameBuffer".into());
        base.pipeline.fragment = base
            .pipeline
            .fragment
            .replace("binding=4", "binding=2")
            .replace("binding=5", "binding=3");
        base.program = compiler::compile(&base.pipeline, CompilerRoute::NagaGlsl).unwrap();
        let vertices = [
            [-1.0f32, 1., 0., 0., 0.],
            [-1., -1., 0., 0., 1.],
            [1., 1., 0., 1., 0.],
            [1., 1., 0., 1., 0.],
            [-1., -1., 0., 0., 1.],
            [1., -1., 0., 1., 1.],
        ];
        base.geometry.bytes = bytemuck::cast_slice(&vertices).to_vec();
        let mut read = SceneSnapshotRead {
            before_draw: 1,
            extent: [2, 1],
            sampling: SceneSnapshotRead::sampling_policy(),
            layer_quad: true,
            layer_reflection: false,
            group: true,
        };
        base.textures = BTreeMap::from([(0, PassTexture::SceneSnapshot(read))]);
        let mut group = image(ImageSource::AuthoredBase(Box::new(base)), true, vec![]);
        group.blend_mode = BlendMode::Translucent;
        let mut scene = scene_with_images(vec![texture_image(true, PIXEL), group]);
        scene.clear_color[3] = 1.;
        scene.draw_order = Some(vec![SceneDraw::Image(0), SceneDraw::Image(1)]);
        let capture = |renderer: &mut SceneRenderer| {
            renderer.capture(&gpu, [2, 1], Duration::ZERO, 0).unwrap()
        };
        let mut control = SceneRenderer::new(&gpu, &scene, FORMAT).unwrap();
        let control_frame = capture(&mut control);
        assert_eq!(control_frame, PIXEL.repeat(2));
        assert!(control.snapshot.as_ref().unwrap().groups.is_empty());
        assert!(control.images[1].passes.is_empty());

        let ImageSource::AuthoredBase(base) = &mut scene.images[1].source else {
            unreachable!();
        };
        read.before_draw = 2;
        base.textures.insert(0, PassTexture::SceneSnapshot(read));
        scene.images.push(texture_image(false, [255; 4]));
        scene
            .draw_order
            .as_mut()
            .unwrap()
            .insert(1, SceneDraw::GroupMember { group: 1, image: 2 });

        for (reserve, inject_oom, reason) in [
            (SCENE_GPU_PROFILE_BYTES, None, "scene GPU profile limit"),
            (0, Some(2), "Out of Memory"),
        ] {
            let previous = IMAGE_OOM.replace(inject_oom);
            let result =
                SceneRenderer::prepare_with_admission(&gpu, &scene, FORMAT, reserve, false, false);
            IMAGE_OOM.set(previous);
            let (mut renderer, rejected) = result.unwrap();
            assert_eq!(renderer.discarded_images(), 2..3);
            assert!(rejected.reason_for(2).contains(reason));
            assert_eq!(renderer.prepared_bytes, control.prepared_bytes);
            assert!(renderer.snapshot.as_ref().unwrap().groups.is_empty());
            assert!(renderer.images[1].passes.is_empty());
            assert_eq!(renderer.draw_order, control.draw_order);
            assert_eq!(renderer.image_quad_point(1, [1., 0.5]), Some([0.5; 2]));
            assert_eq!(capture(&mut renderer), control_frame);
        }
    }

    #[test]
    fn output_reservation_discards_hidden_layer_and_keeps_first_frame() {
        let gpu = Gpu::new(Gpu::instance(), None).expect("GPU required for the output frame");
        let [width, height] = OUTPUT_SIZE;
        let reserved_bytes = u64::from(width) * u64::from(height) * 16;
        let (mut renderer, _) = prepare_with_reserve(&gpu, reserved_bytes);
        let output = ImageTarget::new(&gpu, width, height, FORMAT).expect("output texture");
        renderer
            .render(&gpu, &output.texture, Duration::ZERO, 0)
            .expect("render the first output frame");
        let rgba = crate::readback(&gpu, &output, OUTPUT_SIZE).expect("read the output frame");
        assert_eq!(rgba, PIXEL.repeat((width * height) as usize));
    }

    #[test]
    fn capture_reservation_discards_hidden_layer_and_keeps_snapshot() {
        let gpu = Gpu::new(Gpu::instance(), None).expect("GPU required for capture");
        let reserved_bytes = SceneRenderer::capture_gpu_bytes(OUTPUT_SIZE);
        let (mut renderer, unreserved_bytes) = prepare_with_reserve(&gpu, reserved_bytes);

        // Reproduce the old capture refusal with its planned byte count, without
        // allocating the hidden chain.
        let prepared_bytes = std::mem::replace(&mut renderer.prepared_bytes, unreserved_bytes);
        let error = renderer
            .capture(&gpu, OUTPUT_SIZE, Duration::ZERO, 0)
            .expect_err("capture exceeds the profile with both layers admitted");
        assert!(error.to_string().contains(&format!(
            "scene plus output/readback exceeds {SCENE_GPU_PROFILE_MIB} MiB GPU profile"
        )));
        renderer.prepared_bytes = prepared_bytes;

        let rgba = renderer
            .capture(&gpu, OUTPUT_SIZE, Duration::ZERO, 0)
            .expect("capture the visible layer");
        let [width, height] = OUTPUT_SIZE;
        assert_eq!(rgba, PIXEL.repeat((width * height) as usize));
    }

    #[test]
    fn prepare_report_includes_reservations_and_image_ledger() {
        let largest_images = [(4, 40), (2, 30), (1, 20), (3, 10)];
        assert_eq!(
            format_prepare_report(
                true,
                150,
                160,
                35,
                15,
                &largest_images,
                "image storage ledger"
            ),
            "gpu budget report: bc=true reservation=150 initialization_peak=160 \
             global_reservation=35 particle_reservation=15 \
             largest_images=[(4, 40), (2, 30), (1, 20), (3, 10)]; image storage ledger"
        );
    }

    #[test]
    fn reflection_resample_is_native_target_storage() {
        let extent = [7, 3];
        let mut base = authored::tests::ready();
        base.context = PassContext::Base;
        base.output_extent = extent;
        base.pipeline.samplers[0].asset = Some("_rt_MipMappedFrameBuffer".into());
        base.textures.insert(
            1,
            PassTexture::SceneSnapshot(SceneSnapshotRead {
                before_draw: 0,
                extent: [8, 4],
                sampling: SceneSnapshotRead::sampling_policy(),
                layer_quad: false,
                layer_reflection: true,
                group: false,
            }),
        );
        let mut image = authored::tests::local_image();
        image.source = ImageSource::AuthoredBase(Box::new(base));
        image.effects.clear();
        let scene = Scene {
            width: 8,
            height: 4,
            clear_color: [0., 0., 0., 1.],
            images: vec![image],
            draw_order: Some(vec![SceneDraw::Image(0)]),
            particles: vec![],
            particle_atlases: vec![],
            sounds: vec![],
            property_animations: Vec::new(),
            property_modules: vec![],
            bloom: None,
            parallax: None,
            camera_zoom: wlr_content::CameraZoom::ONE,
            shake: None,
        };
        scene.validated_draw_order().unwrap();
        let image = &scene.images[0];
        let storage = crate::material_storage::Plan::new(&scene, false).unwrap();
        let plan = authored::ImagePlan::new(image, false, false).unwrap();
        let (retained, extra) = crate::image_reservation(image, &plan, &storage, u64::MAX).unwrap();

        let target_bytes = authored::rgba_bytes(extent).unwrap();
        assert_eq!(target_bytes, 84);
        assert_eq!((retained, extra), (800, 0));
        let old_buffers = retained - target_bytes;
        assert_eq!(old_buffers, 716);
        let buffers = old_buffers - target_bytes;
        assert_eq!(buffers, 632); // Base geometry (120) and two Params (256 each).

        let ledger = report(&scene, &[plan], &storage, retained, &[(0, 0); 4]).unwrap();
        assert!(
            ledger.contains("native_targets: 84, authored_scratch: 84, final_targets: 84"),
            "{ledger}"
        );
        assert!(
            ledger.contains(&format!(", buffers {buffers},")),
            "{ledger}"
        );
    }
}
