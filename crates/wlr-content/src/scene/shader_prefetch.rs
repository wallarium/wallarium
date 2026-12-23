//! Finds Prepare and native Compare requests and owned TEX inputs available before ordered loading.

use std::collections::{BTreeMap, HashSet};

use serde_json::Value;

use super::{
    EffectPreparation, Presence, SceneLayers, array, authored_base_material, boolean,
    check_preparation, effect_preparations, graph,
    imports::{BindingPlan, binding_error, read_stamped_json},
    lit_material, number, particles, pulse_legacy, reads_scene_prefix, shape, text,
    unless_interrupted, zero_area_solid,
};
use crate::assets::Assets;
use crate::shader::{
    input::{self, TextureBinding},
    model::{Comparison, SourceProgram},
    native::{NativeRequest, NativeShader},
    pass,
    prefetch::Plan,
};
use crate::texture;
use crate::{ContentError, SceneLighting, SceneLoadOptions};

/// Plans the scene ahead of the loader. Planning is part of the preparation:
/// content it cannot plan is left to the loader, but a cancellation or deadline
/// it observes ends the preparation with the loader's error.
///
/// # Errors
/// Reports the preparation interruption observed while planning.
pub(super) fn plan(
    assets: &Assets,
    layers: &SceneLayers<'_>,
    props: &Value,
    name: &str,
    options: &SceneLoadOptions<'_>,
) -> Result<Plan, ContentError> {
    let mut plan = Plan::default();
    let mut textures = Textures {
        assets,
        options,
        seen: HashSet::new(),
    };
    let mut particle_plan = particles::NativePlanner::new(assets, props, options);
    let planned = &layers.planned;
    let candidates = planned.objects.iter().enumerate();
    let passes = [false, true]
        .into_iter()
        .take(if planned.scripted { 2 } else { 1 });
    for (hidden_pass, (index, authored)) in
        passes.flat_map(|hidden| candidates.clone().map(move |item| (hidden, item)))
    {
        let object = planned.world.get(planned.objects, index);
        let is_shape = shape::is_object(authored);
        let model_name = (!is_shape)
            .then(|| object.get("image").and_then(Value::as_str))
            .flatten();
        // The loader reads an object as a particle layer only after the other kinds.
        let particle = (model_name.is_none() && object.get("text").is_none() && !is_shape)
            .then(|| object.get("particle").and_then(Value::as_str))
            .flatten();
        if model_name.is_none() && object.get("text").is_none() && !is_shape && particle.is_none() {
            continue;
        }
        check_preparation(Some(options), name)?;
        let offscreen = planned.graph.offscreen(index);
        // The loader reports a visibility that cannot be resolved.
        let hidden = match planned.presence(index, props, name) {
            Ok(Presence::Shown) => false,
            Ok(Presence::Deferred) => true,
            Ok(Presence::Absent) | Err(_) => continue,
        };
        if let Some(particle) = particle {
            if !hidden_pass {
                for comparison in particle_plan.layer(object, particle)? {
                    if !plan.push_compare(Box::new(comparison)) {
                        return Ok(plan);
                    }
                }
            }
            continue;
        }
        if hidden != hidden_pass
            || (hidden && model_name.is_none() && !(is_shape && planned.graph.is_referenced(index)))
        {
            continue;
        }
        let routes = if is_shape {
            Vec::new()
        } else {
            let Some(routes) = unless_interrupted(effect_preparations(
                assets,
                object,
                props,
                name,
                Some(options),
            ))?
            else {
                continue;
            };
            routes
        };
        if let Some(model_name) = model_name {
            // The loader asks for a zero-alpha solid only with a constant alpha.
            let zero_alpha = !layers.dynamic_alpha.contains(&index)
                && number(object.get("alpha"), 1.0, props, name).is_ok_and(|alpha| alpha == 0.0);
            let Some((base, bindings)) = unless_interrupted(image_base(
                assets,
                object,
                model_name,
                props,
                name,
                offscreen,
                zero_alpha,
                &layers.lighting,
                options,
            ))?
            else {
                continue;
            };
            if !textures.image(&mut plan, base, &bindings)? {
                return Ok(plan);
            }
        }
        let Ok(effects) = array(object, "effects", name) else {
            continue;
        };
        if effects.len() > 32 {
            continue;
        }
        let own_id = object.get("id").and_then(Value::as_u64);
        for (index, effect) in effects.iter().enumerate() {
            // The first shape effect is rewritten using the resolved mesh UVs.
            let authored = if is_shape {
                index != 0
            } else {
                routes.get(index) == Some(&EffectPreparation::Authored)
            };
            if !authored || !boolean(effect.get("visible"), true, props, name).unwrap_or(false) {
                continue;
            }
            let normalized = graph::without_own_slot_zero(effect, own_id);
            let effect = normalized.as_ref().unwrap_or(effect);
            let Some(pulse) =
                unless_interrupted(pulse_legacy::authored_instance(assets, effect, props))?
            else {
                continue;
            };
            let effect = pulse.as_ref().unwrap_or(effect);
            let asset = effect["file"].as_str().unwrap_or("effect");
            let graph = input::load_local_effect(assets, effect, props, options)
                .map_err(|error| input::local_effect_error(asset, error));
            let Some(graph) = unless_interrupted(graph)? else {
                continue;
            };
            // A target that exceeds the limit even at the smallest ingress
            // will fail the loader's extent checks before any draw.
            if graph
                .targets
                .values()
                .any(|&scale| pass::target_extent([1, 1], scale, asset).is_err())
            {
                continue;
            }
            for (draw_index, draw) in graph.draws.into_iter().enumerate() {
                let program = draw.source.program;
                let textured =
                    !program.material_textures.is_empty() || !program.override_textures.is_empty();
                if textured
                    && let Some(bindings) = unless_interrupted(BindingPlan::effect_pass(
                        assets, effect, props, options, draw_index,
                    ))?
                {
                    textures.program(&mut plan, &program, |slot, name| {
                        slot != 0
                            && !draw.binds.contains_key(&slot)
                            && match bindings.binding(slot) {
                                Ok(TextureBinding::Asset(bound)) => bound == name,
                                Ok(TextureBinding::Import { .. }) => false,
                                Err(_) => true,
                            }
                    })?;
                }
                if !plan.push(program) {
                    return Ok(plan);
                }
            }
        }
    }
    Ok(plan)
}

struct Textures<'a> {
    assets: &'a Assets,
    options: &'a SceneLoadOptions<'a>,
    seen: HashSet<String>,
}

impl Textures<'_> {
    fn program(
        &mut self,
        plan: &mut Plan,
        program: &SourceProgram,
        owned: impl Fn(u32, &str) -> bool,
    ) -> Result<(), ContentError> {
        let material = program
            .material_textures
            .iter()
            .filter(|(slot, _)| !program.override_textures.contains_key(slot));
        for (&slot, name) in material.chain(&program.override_textures) {
            if !pass::is_render_target_name(name) && owned(slot, name) {
                self.push(plan, name)?;
            }
        }
        Ok(())
    }

    /// Plans an image base with its textures; false when the plan is full.
    fn image(
        &mut self,
        plan: &mut Plan,
        base: ImageBase,
        bindings: &BTreeMap<u32, TextureBinding>,
    ) -> Result<bool, ContentError> {
        let comparison = match base {
            ImageBase::Authored { source, solid } => {
                self.program(plan, &source, |slot, _| {
                    matches!(bindings.get(&slot), Some(TextureBinding::Asset(_)))
                })?;
                if !plan.push(*source) {
                    return Ok(false);
                }
                solid
            }
            ImageBase::Native(comparison) => {
                if let Some(TextureBinding::Asset(name)) = bindings.get(&0) {
                    self.push(plan, name)?;
                }
                comparison
            }
        };
        Ok(comparison.is_none_or(|comparison| plan.push_compare(comparison)))
    }

    fn push(&mut self, plan: &mut Plan, name: &str) -> Result<(), ContentError> {
        let path = texture::asset_path(name);
        if self.seen.contains(&path) {
            return Ok(());
        }
        check_preparation(Some(self.options), &path)?;
        plan.push_texture(self.assets, &path);
        self.seen.insert(path);
        Ok(())
    }
}

/// The base pass of an image layer as the loader will prepare it.
enum ImageBase {
    /// The native path, with the comparison that decides whether it stands in.
    Native(Option<Box<Comparison>>),
    /// An authored base, with the comparison a zero-alpha solid asks for.
    Authored {
        source: Box<SourceProgram>,
        solid: Option<Box<Comparison>>,
    },
}

fn comparison(
    request: Result<NativeRequest, ContentError>,
) -> Result<Option<Box<Comparison>>, ContentError> {
    Ok(match unless_interrupted(request)? {
        Some(NativeRequest::Compare(comparison)) => Some(comparison),
        Some(NativeRequest::Settled(_)) | None => None,
    })
}

#[allow(clippy::too_many_arguments)]
fn image_base(
    assets: &Assets,
    object: &Value,
    model_name: &str,
    props: &Value,
    name: &str,
    offscreen: bool,
    zero_alpha: bool,
    lighting: &SceneLighting,
    options: &SceneLoadOptions<'_>,
) -> Result<(ImageBase, BTreeMap<u32, TextureBinding>), ContentError> {
    let model = assets.json(model_name)?;
    if !offscreen && zero_area_solid(object, &model, props, name)? {
        return Err(crate::invalid(model_name, "image has no drawn area"));
    }
    let material_name = text(&model, "material", model_name)?;
    let instance = input::image_instance(object, name)?;
    let (material, stamp) = read_stamped_json(assets, material_name, Some(options))?;
    let material_pass = input::ImagePass::new(&material, material_name, instance)?;
    if boolean(object.get("perspective"), false, props, name)?
        && lit_material(&material_pass, material_name)?
    {
        return Err(crate::unsupported(material_name, "lit perspective image"));
    }
    let bindings = material_pass
        .texture_bindings(props)
        .map_err(|error| binding_error(material_name, error))?;
    if authored_base_material(
        &material_pass,
        bindings.has_media_thumbnail_binding(),
        material_name,
    )?
    .is_none()
    {
        let shader = NativeShader::Image;
        let request = shader.request(
            assets,
            shader.name(),
            &material_pass.combos(),
            &bindings.slots(),
            Some(options),
        );
        return Ok((ImageBase::Native(comparison(request)?), bindings.textures));
    }
    let reads_prefix = reads_scene_prefix(&model, &material_pass, props, model_name)?;
    let mut source =
        input::load_base_with_imports(assets, &stamp, &material_pass, &bindings, props, options)
            .map_err(|error| crate::unsupported(material_name, error.to_string()))?
            .program;
    pass::apply_base_lighting(&mut source, lighting, reads_prefix)?;
    let solid = match zero_alpha
        .then(|| text(material_pass.pass, "shader", material_name).ok())
        .flatten()
    {
        Some(shader) => comparison(NativeShader::Solid.request(
            assets,
            shader,
            &material_pass.combos(),
            &BTreeMap::new(),
            Some(options),
        ))?,
        None => None,
    };
    Ok((
        ImageBase::Authored {
            source: Box::new(source),
            solid,
        },
        bindings.textures,
    ))
}
