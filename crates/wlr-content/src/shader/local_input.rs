//! Bounded ordered local effect metadata, retaining original source closures.
use super::*;

pub(crate) struct LocalDraw {
    pub source: AuthoredSource,
    pub target: Option<String>,
    pub binds: BTreeMap<u32, String>,
}
pub(crate) struct LocalGraph {
    pub draws: Vec<LocalDraw>,
    pub targets: BTreeMap<String, f64>,
    pub local: bool,
    pub history_copy: Option<HistoryCopy>,
}

pub(crate) struct HistoryCopy {
    pub source: String,
    pub destination: String,
}

pub(crate) fn load(
    assets: &Assets,
    instance: &Value,
    props: &Value,
    options: &SceneLoadOptions<'_>,
) -> Result<LocalGraph, SpikeError> {
    let effect = string(instance, "file")?;
    let mut sources = Sources {
        assets,
        options,
        stamps: BTreeMap::new(),
    };
    let definition = sources.json(effect)?;
    let passes = list(&definition, "passes")?;
    if passes.is_empty() || passes.len() > 32 {
        return Err(err("effect_draw_count", "expected1..32 draws"));
    }
    let fbos = match definition.get("fbos") {
        None => &[][..],
        Some(value) => value
            .as_array()
            .map(Vec::as_slice)
            .ok_or_else(|| err("local_targets", "fbos must be an array"))?,
    };
    if fbos.len() > 16 {
        return Err(err("local_target_count", "16"));
    }
    let local = passes.len() != 1
        || !fbos.is_empty()
        || passes[0].get("target").is_some()
        || passes[0].get("bind").is_some();
    if !local {
        // Preserve the established single-pass domain, source label and packing policy.
        return Ok(LocalGraph {
            draws: vec![LocalDraw {
                source: load_effect_with_imports(assets, instance, props, options)?,
                target: None,
                binds: BTreeMap::new(),
            }],
            targets: BTreeMap::new(),
            local: false,
            history_copy: None,
        });
    }
    // Deliberately admit only draw/copy/draw, not a general command language.
    let commands: Vec<_> = passes
        .iter()
        .enumerate()
        .filter(|(_, pass)| pass.get("command").is_some())
        .collect();
    let history_copy = if commands.is_empty() {
        None
    } else {
        if passes.len() != 3 || commands.len() != 1 || commands[0].0 != 1 {
            return Err(err(
                "effect_draw_operation",
                "only draw/copy/draw history commands supported",
            ));
        }
        let command = commands[0].1;
        if command.get("command").and_then(Value::as_str) != Some("copy")
            || command.as_object().is_none_or(|object| {
                object
                    .keys()
                    .any(|key| !["command", "source", "target"].contains(&key.as_str()))
            })
        {
            return Err(err("history_copy_command", "only typed copy supported"));
        }
        let source = string(command, "source")?;
        let destination = string(command, "target")?;
        if source == destination
            || passes[0].get("target").and_then(Value::as_str) != Some(source)
            || passes[2].get("target").is_some()
        {
            return Err(err(
                "history_copy_shape",
                "copy must retain first draw before final draw",
            ));
        }
        if instance
            .get("visible")
            .is_some_and(|value| !value.is_boolean())
        {
            return Err(err(
                "history_dynamic_visibility",
                "static effect visibility required",
            ));
        }
        Some(HistoryCopy {
            source: source.to_owned(),
            destination: destination.to_owned(),
        })
    };
    let mut targets = BTreeMap::new();
    for fbo in fbos {
        let name = string(fbo, "name")?;
        validate_path(name)?;
        if name == "previous" {
            return Err(err("local_target_name", "previous is reserved"));
        }
        // `format` and `scale` are optional in effect.json (built-in blurprecise
        // omits `scale`); WE defaults them to rgba8888 and 1, as upstream does
        // (linux-wallpaperengine 454804b, Data/Parsers/EffectParser.cpp parseFBOs).
        let format = match fbo.get("format") {
            None => "rgba8888",
            Some(_) => string(fbo, "format")?,
        };
        if !matches!(format, "rgba8888" | "rgba_backbuffer") {
            return Err(err("local_target_format", format));
        }
        let scale = match fbo.get("scale") {
            None => 1.,
            Some(value) => value
                .as_f64()
                .filter(|value| value.is_finite() && *value > 0.)
                .ok_or_else(|| err("local_target_scale", "finite positive scale required"))?,
        };
        if targets.insert(name.to_owned(), scale).is_some() {
            return Err(err("local_target_duplicate", name));
        }
    }
    if let Some(copy) = &history_copy {
        let destination = fbos
            .iter()
            .find(|fbo| fbo.get("name").and_then(Value::as_str) == Some(copy.destination.as_str()));
        if fbos.len() != 2
            || fbos.iter().any(|fbo| {
                fbo.as_object().is_none_or(|object| {
                    object
                        .keys()
                        .any(|key| !["name", "format", "scale", "unique"].contains(&key.as_str()))
                })
            })
            || fbos
                .iter()
                .filter(|fbo| {
                    fbo.get("name").and_then(Value::as_str) != Some(copy.destination.as_str())
                })
                .any(|fbo| {
                    fbo.get("unique")
                        .is_some_and(|value| value.as_bool() != Some(false))
                })
            || !targets.contains_key(&copy.source)
            || destination
                .and_then(|fbo| fbo.get("unique"))
                .and_then(Value::as_bool)
                != Some(true)
            || targets.get(&copy.source) != targets.get(&copy.destination)
        {
            return Err(err(
                "history_copy_target",
                "declared equal-size unique history required",
            ));
        }
    }
    let overrides = list(instance, "passes")?;
    if overrides.len() > passes.len() - usize::from(history_copy.is_some()) {
        return Err(err("instance_pass_count", "more overrides than draws"));
    }
    let mut draws = Vec::with_capacity(passes.len());
    for (index, definition_pass) in passes.iter().enumerate() {
        sources.check_deadline()?;
        if history_copy.is_some() && index == 1 {
            continue;
        }
        let object = definition_pass
            .as_object()
            .ok_or_else(|| err("effect_draw", "expected object"))?;
        for key in object.keys() {
            if !["material", "target", "bind", "compose"].contains(&key.as_str()) {
                return Err(err("effect_draw_operation", format!("pass{index}: {key}")));
            }
        }
        // `compose` marks a draw into the layer's ping-pong composite, which is
        // what an untargeted draw already is here (upstream reads no such key).
        if object
            .get("compose")
            .is_some_and(|value| !value.is_boolean())
        {
            return Err(err(
                "effect_draw_operation",
                format!("pass{index}: compose"),
            ));
        }
        let target = definition_pass
            .get("target")
            .map(|value| {
                let name = value
                    .as_str()
                    .ok_or_else(|| err("local_target_name", "target must be string"))?;
                if !targets.contains_key(name) {
                    return Err(err("local_target_unknown", name));
                }
                Ok(name.to_owned())
            })
            .transpose()?;
        let mut binds = BTreeMap::new();
        if let Some(bind) = definition_pass.get("bind") {
            let bind = bind
                .as_array()
                .ok_or_else(|| err("local_bind", "bind must be an array"))?;
            if bind.len() > 8 {
                return Err(err("local_bind_count", "8"));
            }
            for binding in bind {
                let name = string(binding, "name")?;
                validate_path(name)?;
                let slot = binding
                    .get("index")
                    .and_then(Value::as_u64)
                    .and_then(|value| u32::try_from(value).ok())
                    .filter(|slot| *slot < 8)
                    .ok_or_else(|| err("local_bind_slot", "expected index0..7"))?;
                if binds.insert(slot, name.to_owned()).is_some() {
                    return Err(err("local_bind_duplicate", slot.to_string()));
                }
            }
        }
        let material_name = string(definition_pass, "material")?;
        let material = sources.material_json(material_name)?;
        let material_passes = list(&material, "passes")?;
        if material_passes.len() != 1
            || material
                .get("fbos")
                .is_some_and(|value| value.as_array().is_none_or(|values| !values.is_empty()))
        {
            return Err(err(
                "material_pass_count",
                "one draw without nested targets required",
            ));
        }
        let pass = &material_passes[0];
        for (key, default) in [
            ("blending", "normal"),
            ("depthtest", "disabled"),
            ("depthwrite", "disabled"),
            ("cullmode", "nocull"),
        ] {
            if material_state(pass, key, default)? != default {
                return Err(err("material_state", key));
            }
        }
        for key in ["target", "source", "command", "bind"] {
            if pass.get(key).is_some() {
                return Err(err("nested_material_graph", key));
            }
        }
        let over = overrides.get(draws.len()).unwrap_or(&Value::Null);
        if !over.is_null() && !over.is_object() {
            return Err(err("instance_draw", "expected object or null"));
        }
        for key in [
            "shader",
            "material",
            "blending",
            "depthtest",
            "depthwrite",
            "cullmode",
            "target",
            "source",
            "command",
            "bind",
        ] {
            if over.get(key).is_some() {
                return Err(err("instance_draw_override", key));
            }
        }
        let shader = string(pass, "shader")?;
        validate_path(shader)?;
        let vertex = sources.stage(&format!("shaders/{shader}.vert"))?;
        let fragment = sources.stage(&format!("shaders/{shader}.frag"))?;
        let mut material = texture_bindings(pass, props)?;
        let overrides = texture_bindings(over, props)?;
        material.restore_cleared_textures(&overrides);
        let mut media_thumbnails = media_thumbnail_slots(material.media_thumbnails, &overrides);
        let mut override_textures = TextureInput::HostResolvedImports.names(overrides.textures)?;
        // Definition binds are authoritative even over an authored scene alias or
        // a retained import at that slot; their names remain diagnostic worker data.
        override_textures.extend(binds.iter().map(|(&slot, name)| (slot, name.clone())));
        media_thumbnails.retain(|slot, _| !binds.contains_key(slot));
        let material_values = pass.get("constantshadervalues");
        let override_values = over.get("constantshadervalues");
        let label = format!("{effect} pass{index}");
        draws.push(LocalDraw {
            source: AuthoredSource {
                animations: animated_constants(material_values, override_values, &label),
                media_thumbnails,
                program: SourceProgram {
                    label,
                    vertex,
                    fragment,
                    material_constants: constants(material_values, props)?,
                    override_constants: constants(override_values, props)?,
                    material_combos: combos(pass.get("combos"))?,
                    override_combos: combos(over.get("combos"))?,
                    material_textures: TextureInput::HostResolvedImports
                        .names(material.textures)?,
                    override_textures,
                    closure: Vec::new(),
                    scripted_constants: scripted_constants(material_values, override_values),
                },
            },
            target,
            binds,
        });
    }
    sources.verify()?;
    let closure = sources.stamps();
    for draw in &mut draws {
        // Each owned worker request must retain the complete immutable effect
        // closure, including definitions/materials of every ordered draw.
        draw.source.program.closure = closure.clone();
    }
    Ok(LocalGraph {
        draws,
        targets,
        local,
        history_copy,
    })
}
