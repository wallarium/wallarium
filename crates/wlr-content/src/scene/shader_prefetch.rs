//! Finds Prepare requests and owned TEX inputs available before ordered loading.

use std::collections::{BTreeMap, HashSet};

use serde_json::Value;

use super::{
    EffectPreparation, SceneLayers, array, authored_base_material, boolean, check_preparation,
    effect_preparations, graph,
    imports::{BindingPlan, binding_error, read_stamped_json},
    lit_material, pulse_legacy, reads_scene_prefix, shape, text, zero_area_solid,
};
use crate::assets::Assets;
use crate::shader::{
    input::{self, TextureBinding},
    model::SourceProgram,
    pass,
    prefetch::Plan,
};
use crate::texture;
use crate::{ContentError, SceneLighting, SceneLoadOptions};

pub(super) fn plan(
    assets: &Assets,
    layers: &SceneLayers<'_>,
    props: &Value,
    name: &str,
    options: &SceneLoadOptions<'_>,
) -> Plan {
    let mut plan = Plan::default();
    let mut textures = Textures {
        assets,
        options,
        seen: HashSet::new(),
    };
    let candidates = layers.objects.iter().enumerate();
    let passes = [false, true]
        .into_iter()
        .take(if layers.scripted { 2 } else { 1 });
    for (hidden_pass, (index, authored)) in
        passes.flat_map(|hidden| candidates.clone().map(move |item| (hidden, item)))
    {
        let object = layers.world.get(layers.objects, index);
        let is_shape = shape::is_object(authored);
        let model_name = (!is_shape)
            .then(|| object.get("image").and_then(Value::as_str))
            .flatten();
        if model_name.is_none() && object.get("text").is_none() && !is_shape {
            continue;
        }
        if check_preparation(Some(options), name).is_err() {
            break;
        }
        let offscreen = layers.graph.offscreen(index);
        let hidden = !offscreen
            && (!boolean(object.get("visible"), true, props, name).unwrap_or(false)
                || layers.groups.hidden_with_group(index));
        if hidden != hidden_pass
            || (hidden && model_name.is_none() && !(is_shape && layers.graph.is_referenced(index)))
        {
            continue;
        }
        let routes = if is_shape {
            Vec::new()
        } else {
            let Ok(routes) = effect_preparations(assets, object, props, name, Some(options)) else {
                continue;
            };
            routes
        };
        if let Some(model_name) = model_name {
            let Ok((base, bindings)) = image_base(
                assets,
                object,
                model_name,
                props,
                name,
                offscreen,
                &layers.lighting,
                options,
            ) else {
                continue;
            };
            if let Some(source) = base {
                textures.program(&mut plan, &source, |slot, _| {
                    matches!(bindings.get(&slot), Some(TextureBinding::Asset(_)))
                });
                if !plan.push(source) {
                    return plan;
                }
            } else if let Some(TextureBinding::Asset(name)) = bindings.get(&0) {
                textures.push(&mut plan, name);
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
            let Ok(pulse) = pulse_legacy::authored_instance(assets, effect, props) else {
                continue;
            };
            let effect = pulse.as_ref().unwrap_or(effect);
            let Ok(graph) = input::load_local_effect(assets, effect, props, options) else {
                continue;
            };
            // A target that exceeds the limit even at the smallest ingress
            // will fail the loader's extent checks before any draw.
            let asset = effect["file"].as_str().unwrap_or("effect");
            if graph
                .targets
                .values()
                .any(|&scale| pass::target_extent([1, 1], scale, asset).is_err())
            {
                continue;
            }
            for (draw_index, draw) in graph.draws.into_iter().enumerate() {
                let program = draw.source.program;
                if (!program.material_textures.is_empty() || !program.override_textures.is_empty())
                    && let Ok(bindings) =
                        BindingPlan::effect_pass(assets, effect, props, options, draw_index)
                {
                    textures.program(&mut plan, &program, |slot, name| {
                        slot != 0
                            && !draw.binds.contains_key(&slot)
                            && match bindings.binding(slot) {
                                Ok(TextureBinding::Asset(bound)) => bound == name,
                                Ok(TextureBinding::Import { .. }) => false,
                                Err(_) => true,
                            }
                    });
                }
                if !plan.push(program) {
                    return plan;
                }
            }
        }
    }
    plan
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
    ) {
        let material = program
            .material_textures
            .iter()
            .filter(|(slot, _)| !program.override_textures.contains_key(slot));
        for (&slot, name) in material.chain(&program.override_textures) {
            if !pass::is_render_target_name(name) && owned(slot, name) {
                self.push(plan, name);
            }
        }
    }

    fn push(&mut self, plan: &mut Plan, name: &str) {
        let path = texture::asset_path(name);
        if self.seen.contains(&path) || check_preparation(Some(self.options), &path).is_err() {
            return;
        }
        plan.push_texture(self.assets, &path);
        self.seen.insert(path);
    }
}

#[allow(clippy::too_many_arguments)]
fn image_base(
    assets: &Assets,
    object: &Value,
    model_name: &str,
    props: &Value,
    name: &str,
    offscreen: bool,
    lighting: &SceneLighting,
    options: &SceneLoadOptions<'_>,
) -> Result<(Option<SourceProgram>, BTreeMap<u32, TextureBinding>), ContentError> {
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
    let authored = authored_base_material(
        &material_pass,
        bindings.has_media_thumbnail_binding(),
        material_name,
    )?;
    if !authored {
        return Ok((None, bindings.textures));
    }
    let reads_prefix = reads_scene_prefix(&model, &material_pass, props, model_name)?;
    let mut source =
        input::load_base_with_imports(assets, &stamp, &material_pass, &bindings, props, options)
            .map_err(|error| crate::unsupported(material_name, error.to_string()))?
            .program;
    pass::apply_base_lighting(&mut source, lighting, reads_prefix)?;
    Ok((Some(source), bindings.textures))
}
