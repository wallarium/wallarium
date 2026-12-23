//! Whole-scene SceneScript snapshot: reads every authored property module of a
//! scene (except the live Tint colour vertical), and applies a validated script
//! outcome to a private copy of the scene JSON before the ordinary loader runs.
//!
//! This crate never executes JavaScript. The host runs the plan's
//! [`SceneSetup`] in a supervised script worker and passes the resulting
//! [`SceneOutcome`] back. Both are the one SceneScript protocol definition
//! (decision `scenescript/protocol-single-source`).
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use serde_json::{Map, Value};
use wlr_script_protocol::{
    Binding, CreatedLayer, EffectInit, LayerChanges, LayerInit, LayerKind, LayerOutcome,
    MAX_ANIMATION_FRAMES, MAX_LAYER_EFFECTS, MAX_NAME_BYTES, MAX_SCENE_LAYERS, MAX_SCENE_PROGRAMS,
    MAX_SCENE_SOURCE_BYTES, MAX_SCENE_TEXT_BYTES, MAX_SCENE_VALUE, MAX_SOUND_VOLUME, ProgramInit,
    ProgramOutcome, SceneOutcome, SceneSetup, ScriptValue, SoundState,
};

use crate::{
    ContentError, Limits, ResolvedProject, Scene, SceneCpuBudget,
    assets::Assets,
    invalid,
    shader::input::{ImagePass, TextureBinding, image_instance_for_scan},
};

const MAX_PROPERTY_DEPTH: usize = 8;
const MAX_CREATED: usize = 2048;
const TINT_EFFECT: &str = "effects/tint/effect.json";

/// Conservatively detects cursor handlers and pointer reads in JavaScript source.
///
/// Literal mentions count anywhere, including comments. Hexadecimal and Unicode
/// escapes are also scanned without allocating a decoded source string.
#[must_use]
pub fn mentions_cursor(source: &str) -> bool {
    const CURSOR: &[u8] = b"cursor";
    if source.contains("cursor") {
        return true;
    }
    if !source.contains('\\') {
        return false;
    }

    let mut remaining = source.as_bytes();
    let mut matched = 0;
    while let Some((&byte, tail)) = remaining.split_first() {
        remaining = tail;
        let mut code = u32::from(byte);
        if byte == b'\\' {
            let escape = match tail {
                [b'\\', rest @ ..] => {
                    remaining = rest;
                    None
                }
                [b'u', b'{', digits @ ..] => {
                    let len = digits
                        .iter()
                        .take_while(|byte| byte.is_ascii_hexdigit())
                        .count();
                    if len != 0 && digits.get(len) == Some(&b'}') {
                        Some((&digits[..len], &digits[len + 1..]))
                    } else {
                        None
                    }
                }
                [b'u', digits @ ..] if digits.len() >= 4 => Some(digits.split_at(4)),
                [b'x', digits @ ..] if digits.len() >= 2 => Some(digits.split_at(2)),
                _ => None,
            };
            if let Some((digits, rest)) = escape
                && let Some(value) = digits.iter().try_fold(0_u32, |value, &byte| {
                    let digit = char::from(byte).to_digit(16)?;
                    value.checked_mul(16)?.checked_add(digit)
                })
                && value <= 0x10_FFFF
            {
                code = value;
                remaining = rest;
            }
        }

        if code == u32::from(CURSOR[matched]) {
            matched += 1;
            if matched == CURSOR.len() {
                return true;
            }
        } else {
            // No proper prefix of "cursor" ends in another "c".
            matched = usize::from(code == u32::from(CURSOR[0]));
        }
    }
    false
}

/// Applied scene JSON and metadata retained across script writes and reordering.
#[derive(Debug)]
pub(crate) struct AppliedScene {
    pub(crate) data: Value,
    pub(crate) positions: Vec<Option<usize>>,
    pub(crate) init_pointsize: BTreeMap<usize, InitPointsize>,
    /// Object positions whose alpha was bound or written before scripts were stripped.
    pub(crate) dynamic_alpha: BTreeSet<usize>,
}

/// A script point size and the scene field it replaced, if present.
#[derive(Debug)]
pub(crate) struct InitPointsize {
    pub(crate) written: f64,
    pub(crate) authored: Option<Value>,
}

/// The layer-bound property an authored `key` shares with `thisLayer`.
fn layer_binding(key: &str) -> Option<Binding> {
    Some(match key {
        "origin" => Binding::Origin,
        "scale" => Binding::Scale,
        "angles" => Binding::Angles,
        "alpha" => Binding::Alpha,
        "color" => Binding::Color,
        "visible" => Binding::Visible,
        "text" => Binding::Text,
        "parallaxDepth" => Binding::ParallaxDepth,
        _ => return None,
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Segment {
    Key(String),
    Index(usize),
}

/// Where a program's authored property lives.
#[derive(Clone, Debug, PartialEq, Eq)]
enum ProgramSource {
    /// A property of one scene JSON object.
    Scene { object: usize, path: Vec<Segment> },
    /// A constant of a base material file, shared by every layer drawing
    /// that material (decision `scenescript/material-constant-script-shared`). Nothing in the scene JSON changes.
    Material { material: String, key: String },
}

/// Uniform a constant program drives (decisions `scenescript/constant-script-scene-program`, `scenescript/material-constant-script-shared`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ConstantTarget<'plan> {
    /// `objects/<object>/effects/<effect>/passes/<pass>/constantshadervalues/<key>`.
    Instance {
        object: usize,
        effect: u32,
        pass: u32,
        key: &'plan str,
    },
    /// `objects/<object>/instance/constantshadervalues/<key>`.
    BaseInstance { object: usize, key: &'plan str },
    /// Base-material constant of every layer whose model uses `material`.
    Material {
        material: &'plan str,
        key: &'plan str,
    },
}

/// Bounded retained scene snapshot and its script programs.
#[derive(Debug)]
pub struct SceneScriptPlan {
    data: Value,
    project: crate::Project,
    sources: Vec<ProgramSource>,
    setup: SceneSetup,
    /// Per scene object: a sound object that is not hidden, itself or with an ancestor.
    shown_sounds: Vec<bool>,
}

impl SceneScriptPlan {
    /// Reads every script-bound property without executing anything.
    /// Returns `None` when no program needs the scene runtime (no scripts, or
    /// only the live Tint colour vertical).
    ///
    /// # Errors
    /// Malformed or oversized programs; unsupported object-level layer scripts.
    pub fn read(
        resolved: &ResolvedProject,
        assets_dir: Option<&Path>,
    ) -> Result<Option<Self>, ContentError> {
        let project = resolved.project();
        if project.kind() != crate::ProjectKind::Scene {
            return Ok(None);
        }
        let assets = Assets::open(resolved.base_root(), assets_dir, Limits::default())?;
        let name = project.file();
        let data = assets.json(name)?;
        let props = project.properties();
        let objects = data["objects"]
            .as_array()
            .filter(|o| o.len() <= MAX_SCENE_LAYERS)
            .ok_or_else(|| invalid(name, "bounded objects array required"))?;
        let mut sources = Vec::new();
        let mut programs = Vec::new();
        let mut layers = Vec::with_capacity(objects.len());
        let mut source_bytes = 0usize;
        let ids: Vec<Option<u64>> = objects
            .iter()
            .map(|o| o.get("id").and_then(Value::as_u64))
            .collect();
        for (index, object) in objects.iter().enumerate() {
            let mut layer = read_layer(object, props);
            layer.parent = object
                .get("parent")
                .and_then(Value::as_u64)
                .and_then(|parent| ids.iter().position(|id| *id == Some(parent)))
                .filter(|&parent| parent != index)
                .map(|parent| u32::try_from(parent).expect("bounded object count"));
            layers.push(layer);
            if object.get("script").is_some_and(|s| !s.is_null()) {
                return Err(crate::unsupported(name, "object-level SceneScript"));
            }
            for path in object_scripts(object, name) {
                if is_tint_color(object, &path) {
                    continue;
                }
                let dict = lookup(object, &path).expect("path found by traversal");
                if (timeline_property(object, &path).is_some() || is_shader_constant(object, &path))
                    && dict.get("animation").is_some()
                    && dict["script"].as_str() == Some("")
                {
                    continue;
                }
                let source = dict["script"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| invalid(name, "script must be a non-empty string"))?;
                source_bytes = source_bytes.saturating_add(source.len());
                if programs.len() == MAX_SCENE_PROGRAMS || source_bytes > MAX_SCENE_SOURCE_BYTES {
                    return Err(invalid(name, "SceneScript programs exceed limits"));
                }
                let property = describe(index, &path);
                let key = match path.last() {
                    Some(Segment::Key(key)) => key.as_str(),
                    _ => return Err(invalid(name, "script on an array element")),
                };
                let binding = if path.len() == 1 {
                    layer_binding(key).unwrap_or_else(|| match key {
                        "volume" if layers[index].sound.is_some() => Binding::Volume,
                        "pointsize" if layers[index].kind == LayerKind::Text => Binding::Pointsize,
                        _ => Binding::Detached,
                    })
                } else {
                    Binding::Detached
                };
                let effect = match path.as_slice() {
                    [
                        Segment::Key(effects),
                        Segment::Index(n),
                        Segment::Key(visible),
                    ] if effects == "effects"
                        && visible == "visible"
                        && *n < layers[index].effects.len() =>
                    {
                        Some(u32::try_from(*n).expect("bounded effect count"))
                    }
                    _ => None,
                };
                let initial = authored(Some(dict), props);
                let value = initial_value(binding, key, initial, &layers[index])
                    .ok_or_else(|| invalid(name, format!("{property}: unreadable script value")))?;
                let effect = effect.filter(|_| matches!(value, ScriptValue::Bool(_)));
                programs.push(ProgramInit {
                    layer: u32::try_from(index).expect("bounded object count"),
                    property,
                    binding,
                    value,
                    source: source.to_owned(),
                    properties: script_properties(dict.get("scriptproperties"), props),
                    effect,
                });
                sources.push(ProgramSource::Scene {
                    object: index,
                    path,
                });
            }
        }
        material_programs(
            &assets,
            objects,
            props,
            &mut programs,
            &mut sources,
            &mut source_bytes,
            name,
        )?;
        if programs.is_empty() {
            return Ok(None);
        }
        // Sprite-sheet frame tables are read only for scenes whose scripts
        // ask for texture animations (decision `scene/get-texture-animation`).
        if programs
            .iter()
            .any(|program| program.source.contains("getTextureAnimation"))
        {
            for (layer, object) in layers.iter_mut().zip(objects) {
                layer.texture_animation = albedo_animation(&assets, object, props);
            }
        }
        let shown_sounds = shown_sounds(objects, props, name)?;
        for (layer, shown) in layers.iter_mut().zip(&shown_sounds) {
            if let Some(sound) = layer.sound.as_mut().filter(|_| !shown) {
                *sound = SoundState::authored(sound.volume, true);
            }
        }
        let ortho = &data["general"]["orthogonalprojection"];
        let canvas = [
            ortho["width"]
                .as_f64()
                .filter(|n| *n >= 1.0)
                .unwrap_or(1920.0),
            ortho["height"]
                .as_f64()
                .filter(|n| *n >= 1.0)
                .unwrap_or(1080.0),
        ];
        let user_properties = props
            .as_object()
            .map(|map| {
                map.iter()
                    .filter_map(|(key, value)| Some((key.clone(), value.get("value")?.clone())))
                    .collect()
            })
            .unwrap_or_default();
        Ok(Some(Self {
            setup: SceneSetup {
                canvas,
                epoch_millis: 0,
                seed: 0x5eed_5c1e,
                layers,
                programs,
                user_properties,
            },
            data,
            project: project.clone(),
            sources,
            shown_sounds,
        }))
    }

    /// Whether a program may read the sound spectrum: its source calls
    /// `engine.registerAudioBuffers` (decision `audio/reactivity-static-file-check`). A text search, like the
    /// `getTextureAnimation` gate above: the call is the only way a script
    /// reaches the spectrum, and a script that never names it cannot read it
    /// (the engine object has no other audio accessor). A name inside a
    /// comment or a dead branch counts too — the host then opens a capture
    /// nobody reads, never the reverse.
    #[must_use]
    pub fn reads_audio_buffers(&self) -> bool {
        self.setup
            .programs
            .iter()
            .any(|program| program.source.contains("registerAudioBuffers"))
    }

    /// Whether a script reads the pointer or exports cursor handlers
    /// (decision `scene/script-cursor-events`). Both use names containing
    /// `cursor`; as in [`Self::reads_audio_buffers`], a mention in a comment
    /// counts too.
    #[must_use]
    pub fn reads_cursor(&self) -> bool {
        self.setup
            .programs
            .iter()
            .any(|program| mentions_cursor(&program.source))
    }

    /// Runtime input for the given wall clock.
    #[must_use]
    pub fn setup(&self, epoch_millis: u64) -> SceneSetup {
        SceneSetup {
            epoch_millis,
            ..self.setup.clone()
        }
    }

    /// Outcome of scripts that changed nothing: authored values, authored
    /// order. Lets inspection validate the rest of a scene without executing JS.
    #[must_use]
    pub fn authored_outcome(&self) -> SceneOutcome {
        SceneOutcome {
            layers: self
                .setup
                .layers
                .iter()
                .map(|_| LayerOutcome {
                    created: None,
                    destroyed: false,
                    changes: LayerChanges::default(),
                })
                .collect(),
            order: (0..self.setup.layers.len())
                .map(|i| u32::try_from(i).expect("bounded object count"))
                .collect(),
            programs: self
                .setup
                .programs
                .iter()
                .map(|_| ProgramOutcome {
                    live: true,
                    value: None,
                })
                .collect(),
            diagnostics: Vec::new(),
        }
    }

    /// Authored object index of every scene-JSON program and, for a
    /// top-level property, its key; `None` for a material-file program.
    /// In setup order.
    pub(crate) fn program_targets(&self) -> impl Iterator<Item = Option<(usize, Option<&str>)>> {
        self.sources.iter().map(|source| match source {
            ProgramSource::Scene { object, path } => {
                let key = match path.as_slice() {
                    [Segment::Key(key)] => Some(key.as_str()),
                    _ => None,
                };
                Some((*object, key))
            }
            ProgramSource::Material { .. } => None,
        })
    }

    /// The uniform a program drives, if it is a shader constant.
    pub(crate) fn constant_target(&self, program: usize) -> Option<ConstantTarget<'_>> {
        match self.sources.get(program)? {
            ProgramSource::Scene { object, path } => {
                if let Some(key) = base_instance_constant(self.objects().get(*object)?, path) {
                    return Some(ConstantTarget::BaseInstance {
                        object: *object,
                        key,
                    });
                }
                let [
                    Segment::Key(effects),
                    Segment::Index(effect),
                    Segment::Key(passes),
                    Segment::Index(pass),
                    Segment::Key(constants),
                    Segment::Key(key),
                ] = path.as_slice()
                else {
                    return None;
                };
                (effects == "effects" && passes == "passes" && constants == "constantshadervalues")
                    .then_some(ConstantTarget::Instance {
                        object: *object,
                        effect: u32::try_from(*effect).ok()?,
                        pass: u32::try_from(*pass).ok()?,
                        key,
                    })
            }
            ProgramSource::Material { material, key } => {
                Some(ConstantTarget::Material { material, key })
            }
        }
    }

    /// Program count, in setup order.
    pub(crate) fn program_count(&self) -> usize {
        self.setup.programs.len()
    }

    /// Initial value, owner layer and source of a program.
    pub(crate) fn program(&self, program: usize) -> Option<&ProgramInit> {
        self.setup.programs.get(program)
    }

    /// Authored object id of every sound layer, by setup layer index
    /// (`None` for other kinds or an object without a numeric id). Script
    /// sound state of layer `i` addresses `SoundLayer { id, .. }`.
    #[must_use]
    pub fn sound_ids(&self) -> Vec<Option<u64>> {
        let objects = self.data["objects"].as_array();
        self.setup
            .layers
            .iter()
            .enumerate()
            .map(|(index, layer)| {
                layer.sound?;
                objects?.get(index)?.get("id")?.as_u64()
            })
            .collect()
    }

    /// Diagnostic paths of the programs, in setup order.
    pub fn properties(&self) -> impl Iterator<Item = &str> {
        self.setup.programs.iter().map(|p| p.property.as_str())
    }

    /// Loads the ordinary Scene from the retained JSON with script results applied.
    ///
    /// # Errors
    /// Snapshot identity mismatch, missing created-layer models and ordinary
    /// loader errors.
    pub fn load_with_options(
        &self,
        resolved: &ResolvedProject,
        assets_dir: Option<&Path>,
        outcome: &SceneOutcome,
        budget: SceneCpuBudget,
        options: Option<&crate::SceneLoadOptions<'_>>,
    ) -> Result<Scene, ContentError> {
        if &self.project != resolved.project() {
            return Err(invalid("scene script", "snapshot project changed"));
        }
        let assets = Assets::open(resolved.base_root(), assets_dir, Limits::default())?;
        let applied = self.apply_indexed(outcome, |asset| assets.json(asset).is_ok())?;
        let (mut scene, _) = crate::scene::load_scene_scripted(
            resolved,
            &assets,
            budget,
            options,
            crate::scene::ScriptLoad {
                applied: &applied,
                validate_hidden: None,
                pool: None,
            },
            None,
        )?;
        self.defer_script_sounds(&mut scene);
        Ok(scene)
    }

    /// The applied JSON no longer carries scripts, so the loader cannot see
    /// which sound objects scripts start and stop: the plan removes those from
    /// autoplay, as the sounds-only loader does (decisions `audio/script-controlled-layer-text-check`, `audio/script-control-whole-scene-scripts`). No
    /// warning: a playback actor plays them; the host warns without one.
    pub(crate) fn defer_script_sounds(&self, scene: &mut Scene) {
        let controlled = self.controlled_sounds();
        if controlled.dynamic {
            crate::sound_layer::warn_dynamic(self.project.file());
        }
        let ids: Vec<u64> = self
            .objects()
            .iter()
            .enumerate()
            .filter(|(index, _)| controlled.controls(*index))
            .filter_map(|(_, object)| object.get("id").and_then(Value::as_u64))
            .collect();
        // The applied JSON lost `scriptproperties`: gate here as the
        // sounds-only loader does (decision `audio/script-disabled-layer-starts-silent`).
        let gated: Vec<u64> = self
            .objects()
            .iter()
            .filter(|object| {
                crate::sound_layer::gated_off_by_condition(object, self.project.properties())
            })
            .filter_map(|object| object.get("id").and_then(Value::as_u64))
            .collect();
        for sound in &mut scene.sounds {
            sound.start_silent |= gated.contains(&sound.id);
        }
        scene
            .sounds
            .retain(|sound| sound.start_silent || !ids.contains(&sound.id));
    }

    fn objects(&self) -> &[Value] {
        self.data["objects"].as_array().map_or(&[], Vec::as_slice)
    }

    fn controlled_sounds(&self) -> crate::sound_layer::ScriptControlledSounds {
        crate::sound_layer::script_controlled_sounds(self.objects())
    }

    /// Sound objects that sound but that the scene sound player does not
    /// play from load, with the reason (decision `audio/not-implemented-warning-until-actor`): the host warns about
    /// them while no playback actor is attached. A playlist counts its
    /// authored tracks, missing ones included.
    #[must_use]
    pub fn deferred_sounds(&self) -> Vec<(u64, crate::SoundDeferral)> {
        let controlled = self.controlled_sounds();
        let props = self.project.properties();
        self.objects()
            .iter()
            .enumerate()
            .filter(|&(index, _)| self.shown_sounds[index])
            .filter(|(_, object)| {
                authored(object.get("startsilent"), props).and_then(Value::as_bool) != Some(true)
                    && !crate::sound_layer::gated_off_by_condition(object, props)
            })
            .filter_map(|(index, object)| {
                let id = object.get("id").and_then(Value::as_u64)?;
                if controlled.controls(index) {
                    return Some((id, crate::SoundDeferral::ScriptControlled));
                }
                let tracks = object
                    .get("sound")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len);
                let random = object.get("playbackmode").and_then(Value::as_str) == Some("random");
                (tracks > 1 && !random).then_some((id, crate::SoundDeferral::Playlist))
            })
            .collect()
    }

    /// Applies an outcome to a private copy of the scene JSON. `exists`
    /// reports whether a created layer's model asset can be read.
    #[cfg(test)]
    fn apply(
        &self,
        outcome: &SceneOutcome,
        exists: impl Fn(&str) -> bool,
    ) -> Result<Value, ContentError> {
        self.apply_indexed(outcome, exists)
            .map(|applied| applied.data)
    }

    /// Applies an outcome and records the written object positions and pointsize overrides.
    pub(crate) fn apply_indexed(
        &self,
        outcome: &SceneOutcome,
        exists: impl Fn(&str) -> bool,
    ) -> Result<AppliedScene, ContentError> {
        let name = self.project.file();
        let authored = self.setup.layers.len();
        if outcome.programs.len() != self.setup.programs.len()
            || outcome.layers.len() < authored
            || outcome.layers.len() - authored > MAX_CREATED
        {
            return Err(invalid(name, "script outcome does not match its plan"));
        }
        let mut data = self.data.clone();
        let objects = data["objects"]
            .as_array_mut()
            .expect("retained plan validated the objects array");
        // Every program dict loses its script; results replace authored values.
        for (source, (program, result)) in self
            .sources
            .iter()
            .zip(self.setup.programs.iter().zip(&outcome.programs))
        {
            let ProgramSource::Scene { object, path } = source else {
                // A material constant's script stays in its material file.
                continue;
            };
            let layer = &mut objects[*object];
            let shader_constant = is_shader_constant(layer, path);
            let timeline = timeline_property(layer, path).map(|property| {
                (
                    crate::property_animation::object_asset(layer, name),
                    property,
                )
            });
            let dict = lookup_mut(layer, path)
                .and_then(Value::as_object_mut)
                .ok_or_else(|| invalid(name, "script path vanished"))?;
            if let Some((asset, property)) = timeline {
                crate::property_animation::discard_script_animation(dict, &asset, property);
            }
            // A shader constant keeps its script marker: preparation records
            // its uniform as a slot the live host writes (decision `scenescript/constant-script-scene-program`).
            if !shader_constant {
                dict.remove("script");
            }
            dict.remove("scriptproperties");
            if let Some(value) = &result.value {
                if program.binding != Binding::Detached
                    || std::mem::discriminant(value) != std::mem::discriminant(&program.value)
                {
                    return Err(invalid(name, "script value kind changed"));
                }
                dict.remove("user");
                dict.insert("value".into(), detached_json(value, &program.value));
            }
        }
        let mut next_id = objects
            .iter()
            .filter_map(|o| o.get("id").and_then(Value::as_u64))
            .max()
            .unwrap_or(0);
        // Authored objects as written, for clones of `getInitialLayerConfig`.
        let templates: Vec<Value> = if outcome
            .layers
            .iter()
            .any(|layer| layer.created.as_ref().is_some_and(|c| c.template.is_some()))
        {
            objects.clone()
        } else {
            Vec::new()
        };
        let mut created = Vec::new();
        let mut missing = vec![false; outcome.layers.len()];
        let mut missing_assets: std::collections::BTreeMap<&str, usize> = Default::default();
        for (index, layer) in outcome.layers.iter().enumerate() {
            if index < authored {
                if layer.created.is_some() || layer.destroyed {
                    return Err(invalid(name, "authored layer identity"));
                }
                write_changes(&mut objects[index], &layer.changes, name)?;
                write_effects(&mut objects[index], &layer.changes, name)?;
                created.push(None);
                continue;
            }
            let Some(request) = &layer.created else {
                return Err(invalid(name, "created layer identity"));
            };
            if layer.destroyed {
                created.push(None);
                continue;
            }
            if let Some(template) = request.template {
                let mut object = templates
                    .get(template as usize)
                    .cloned()
                    .ok_or_else(|| invalid(name, "createLayer template layer"))?;
                // The clone carries the authored values, not the original's
                // scripts: programs are fixed before `init` (decision `particles/initial-layer-config-clone`).
                strip_scripts(&mut object);
                next_id += 1;
                object["id"] = next_id.into();
                write_changes(&mut object, &layer.changes, name)?;
                if !layer.changes.effects.is_empty() {
                    return Err(invalid(name, "created layer effect changes"));
                }
                created.push(Some(object));
                continue;
            }
            let Some(asset) = resolve_model(request, &exists).map_err(|()| {
                invalid(name, "thisScene.createLayer requires a relative model path")
            })?
            else {
                // The original draws nothing for a model that does not exist.
                *missing_assets.entry(request.asset.as_str()).or_default() += 1;
                missing[index] = true;
                created.push(None);
                continue;
            };
            next_id += 1;
            let mut object = serde_json::json!({
                "id": next_id,
                "name": "",
                "image": asset,
                "origin": format_vec(&[self.setup.canvas[0] / 2.0, self.setup.canvas[1] / 2.0, 0.0]),
                "scale": "1 1 1",
                "angles": "0 0 0",
                "alpha": 1.0,
                "color": "1 1 1",
                "visible": true,
                "parallaxDepth": "0 0",
            });
            write_changes(&mut object, &layer.changes, name)?;
            if !layer.changes.effects.is_empty() || layer.changes.sound.is_some() {
                return Err(invalid(name, "created layer effect changes"));
            }
            created.push(Some(object));
        }
        for (asset, count) in missing_assets {
            let asset: String = asset
                .chars()
                .take(128)
                .map(|c| if c.is_control() { '?' } else { c })
                .collect();
            crate::warning::warn(
                name,
                format!("thisScene.createLayer model {asset} missing; {count} layers skipped"),
            );
        }
        let mut originals: Vec<Option<Value>> =
            std::mem::take(objects).into_iter().map(Some).collect();
        let mut ordered = Vec::with_capacity(outcome.order.len());
        let mut positions = vec![None; outcome.layers.len()];
        let mut init_pointsize = BTreeMap::new();
        let mut dynamic_alpha = BTreeSet::new();
        let authored_objects = self.objects();
        for &id in &outcome.order {
            let id = id as usize;
            if missing.get(id).copied().unwrap_or(false) {
                continue;
            }
            if let Some(position) = positions.get_mut(id) {
                *position = Some(ordered.len());
            }
            let object = if id < authored {
                originals.get_mut(id).and_then(Option::take)
            } else {
                created.get_mut(id).and_then(Option::take)
            };
            let mut object = object.ok_or_else(|| invalid(name, "script layer order"))?;
            if outcome.layers[id].changes.alpha.is_some()
                || authored_objects
                    .get(id)
                    .is_some_and(crate::scene::object_alpha_is_dynamic)
                || crate::scene::object_alpha_is_dynamic(&object)
            {
                dynamic_alpha.insert(ordered.len());
            }
            if let Some(written) = outcome.layers[id].changes.pointsize {
                let previous = object.get("pointsize");
                let unchanged = match self::authored(previous, self.project.properties()) {
                    Some(value) => value.as_f64() == Some(written),
                    None => written == 32.0,
                };
                if object.get("text").is_some() && !unchanged {
                    init_pointsize.insert(
                        ordered.len(),
                        InitPointsize {
                            written,
                            authored: previous.cloned(),
                        },
                    );
                }
                set_property(&mut object, "pointsize", finite_json(written));
            }
            ordered.push(object);
        }
        if originals.iter().any(Option::is_some) {
            return Err(invalid(name, "script layer order omits an authored layer"));
        }
        // Both the scene loader and live placement read this applied snapshot.
        for object in &mut ordered {
            crate::scene::strip_unexecuted_property_scripts(object, name);
        }
        data["objects"] = Value::Array(ordered);
        Ok(AppliedScene {
            data,
            positions,
            init_pointsize,
            dynamic_alpha,
        })
    }
}

/// Replaces every scripted property of a cloned object by its value.
fn strip_scripts(value: &mut Value) {
    match value {
        Value::Object(dict) => {
            if dict.contains_key("script") {
                dict.remove("script");
                dict.remove("scriptproperties");
            }
            dict.values_mut().for_each(strip_scripts);
        }
        Value::Array(items) => items.iter_mut().for_each(strip_scripts),
        _ => {}
    }
}

/// `models/bar.json` with `__workshopId` 123 is shipped as
/// `models/workshop/123/bar.json`; the original resolves it the same way.
fn resolve_model(
    request: &CreatedLayer,
    exists: &impl Fn(&str) -> bool,
) -> Result<Option<String>, ()> {
    let asset = request.asset.as_str();
    if asset.len() > MAX_NAME_BYTES
        || !asset.ends_with(".json")
        || asset.starts_with('/')
        || asset
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err(());
    }
    if let Some(workshop) = &request.workshop
        && let Some((head, tail)) = asset.split_once('/')
    {
        let scoped = format!("{head}/workshop/{workshop}/{tail}");
        if exists(&scoped) {
            return Ok(Some(scoped));
        }
    }
    Ok(exists(asset).then(|| asset.to_owned()))
}

fn set_property(object: &mut Value, key: &str, value: Value) {
    match object.get_mut(key) {
        Some(Value::Object(dict)) => {
            dict.remove("user");
            dict.remove("script");
            dict.remove("scriptproperties");
            dict.insert("value".into(), value);
        }
        _ => {
            object[key] = value;
        }
    }
}

fn write_changes(
    object: &mut Value,
    changes: &LayerChanges,
    asset: &str,
) -> Result<(), ContentError> {
    let mut set = |key, value| set_property(object, key, value);
    if let Some(v) = changes.origin {
        set("origin", format_vec(&v).into());
    }
    if let Some(v) = changes.scale {
        set("scale", format_vec(&v).into());
    }
    if let Some(v) = changes.angles {
        set("angles", format_vec(&v).into());
    }
    if let Some(v) = changes.alpha {
        set("alpha", finite_json(v.clamp(0.0, 1.0)));
    }
    if let Some(v) = changes.color {
        // Authored colours are normalised; the original saturates out-of-range
        // script colours in the shader. Clamping here is the closest static form.
        if v.iter().any(|c| !(0.0..=1.0).contains(c)) {
            crate::warning::warn(asset, "script colour outside 0..1 clamped");
        }
        set("color", format_vec(&v.map(|c| c.clamp(0.0, 1.0))).into());
    }
    if let Some(v) = changes.visible {
        set("visible", Value::Bool(v));
    }
    if let Some(text) = &changes.text {
        if text.len() > MAX_SCENE_TEXT_BYTES || text.contains('\0') {
            return Err(invalid(asset, "script text bounds"));
        }
        set("text", Value::String(text.clone()));
    }
    if let Some(v) = changes.parallax_depth {
        set("parallaxDepth", format_vec(&v).into());
    }
    if let Some(alignment) = &changes.alignment {
        set("alignment", Value::String(alignment.clone()));
    }
    Ok(())
}

/// Writes script effect visibility into the authored `effects` array, keeping
/// a dict-shaped value (`{"value": …}`) and dropping its user binding/script.
fn write_effects(
    object: &mut Value,
    changes: &LayerChanges,
    asset: &str,
) -> Result<(), ContentError> {
    for change in &changes.effects {
        let effect = object
            .get_mut("effects")
            .and_then(|e| e.get_mut(change.index as usize))
            .filter(|e| e.is_object())
            .ok_or_else(|| invalid(asset, "script effect index"))?;
        match effect.get_mut("visible") {
            Some(Value::Object(dict)) => {
                dict.remove("user");
                dict.remove("script");
                dict.remove("scriptproperties");
                dict.insert("value".into(), Value::Bool(change.visible));
            }
            _ => effect["visible"] = Value::Bool(change.visible),
        }
    }
    Ok(())
}

fn finite_json(n: f64) -> Value {
    serde_json::Number::from_f64(n).map_or(Value::Null, Value::Number)
}

fn format_vec(values: &[f64]) -> String {
    values
        .iter()
        .map(|n| format!("{n}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Detached values keep their authored JSON representation.
fn detached_json(value: &ScriptValue, authored: &ScriptValue) -> Value {
    let _ = authored;
    match value {
        ScriptValue::Bool(b) => Value::Bool(*b),
        ScriptValue::Number(n) => finite_json(*n),
        ScriptValue::Vec2(v) => format_vec(v).into(),
        ScriptValue::Vec3(v) => format_vec(v).into(),
        ScriptValue::Vec4(v) => format_vec(v).into(),
        ScriptValue::Text(text) => Value::String(text.clone()),
    }
}

fn is_tint_color(object: &Value, path: &[Segment]) -> bool {
    let [
        Segment::Key(effects),
        Segment::Index(effect),
        Segment::Key(passes),
        Segment::Index(_),
        Segment::Key(constants),
        Segment::Key(color),
    ] = path
    else {
        return false;
    };
    effects == "effects"
        && passes == "passes"
        && constants == "constantshadervalues"
        && color == "color"
        && object["effects"][*effect]["file"].as_str() == Some(TINT_EFFECT)
}

fn is_shader_constant(object: &Value, path: &[Segment]) -> bool {
    base_instance_constant(object, path).is_some()
        || matches!(
            path,
            [
                Segment::Key(effects),
                Segment::Index(_),
                Segment::Key(passes),
                Segment::Index(_),
                Segment::Key(constants),
                Segment::Key(_),
            ] if effects == "effects" && passes == "passes" && constants == "constantshadervalues"
        )
}

fn base_instance_constant<'path>(object: &Value, path: &'path [Segment]) -> Option<&'path str> {
    match path {
        [
            Segment::Key(instance),
            Segment::Key(constants),
            Segment::Key(key),
        ] if instance == "instance"
            && constants == "constantshadervalues"
            && crate::scene::is_timeline_image(object) =>
        {
            Some(key)
        }
        _ => None,
    }
}

/// Base material of an image object (through its model), if readable.
pub(crate) fn object_material(assets: &Assets, object: &Value) -> Option<String> {
    let model = object.get("image")?.as_str()?;
    if !model.ends_with(".json") {
        return None;
    }
    let model = assets.json(model).ok()?;
    model
        .get("material")?
        .as_str()
        .filter(|m| m.len() <= MAX_NAME_BYTES)
        .map(str::to_owned)
}

/// Scripted constants of base material files (`constant_script` in the
/// material itself). One program per material and key, owned by the first
/// authored layer drawing that material; every layer drawing it shares the
/// value (decision `scenescript/material-constant-script-shared`). Unreadable models/materials are left to the loader.
fn material_programs(
    assets: &Assets,
    objects: &[Value],
    props: &Value,
    programs: &mut Vec<ProgramInit>,
    sources: &mut Vec<ProgramSource>,
    source_bytes: &mut usize,
    name: &str,
) -> Result<(), ContentError> {
    let mut seen = std::collections::BTreeSet::new();
    for (index, object) in objects.iter().enumerate() {
        let Some(material) = object_material(assets, object) else {
            continue;
        };
        if !seen.insert(material.clone()) {
            continue;
        }
        let Ok(data) = assets.json(&material) else {
            continue;
        };
        let Some(constants) = data["passes"][0]["constantshadervalues"].as_object() else {
            continue;
        };
        for (key, dict) in constants {
            if !dict.get("script").is_some_and(|s| !s.is_null()) {
                continue;
            }
            if dict.get("animation").is_some() && dict["script"].as_str() == Some("") {
                continue;
            }
            let source = dict["script"]
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| invalid(&material, "script must be a non-empty string"))?;
            *source_bytes = source_bytes.saturating_add(source.len());
            if programs.len() == MAX_SCENE_PROGRAMS || *source_bytes > MAX_SCENE_SOURCE_BYTES {
                return Err(invalid(name, "SceneScript programs exceed limits"));
            }
            let property: String = format!("{material}/passes/0/constantshadervalues/{key}")
                .chars()
                .map(|c| if c.is_control() { '?' } else { c })
                .collect();
            let value = initial_value(
                Binding::Detached,
                key,
                authored(Some(dict), props),
                &read_layer(object, props),
            )
            .ok_or_else(|| invalid(&material, format!("{key}: unreadable script value")))?;
            programs.push(ProgramInit {
                layer: u32::try_from(index).expect("bounded object count"),
                property: truncate(&property, MAX_NAME_BYTES).to_owned(),
                binding: Binding::Detached,
                value,
                source: source.to_owned(),
                properties: script_properties(dict.get("scriptproperties"), props),
                effect: None,
            });
            sources.push(ProgramSource::Material {
                material: material.clone(),
                key: key.clone(),
            });
        }
    }
    Ok(())
}

fn timeline_property(object: &Value, path: &[Segment]) -> Option<&'static str> {
    let [Segment::Key(key)] = path else {
        return None;
    };
    if !crate::scene::is_timeline_image(object) {
        return None;
    }
    crate::ImageProperty::ALL
        .into_iter()
        .map(crate::ImageProperty::name)
        .find(|name| *name == key.as_str())
}

fn object_scripts(object: &Value, scene: &str) -> Vec<Vec<Segment>> {
    let mut path = Vec::new();
    let mut found = Vec::new();
    if !crate::scene::is_timeline_image(object) {
        find_scripts(object, &mut path, &mut found, 0);
        return found;
    }
    for (key, value) in object.as_object().into_iter().flatten() {
        if key != "instance" {
            path.push(Segment::Key(key.clone()));
            find_scripts(value, &mut path, &mut found, 1);
            path.pop();
            continue;
        }
        // Init can show layers that were authored hidden. Discover programs
        // in valid constants and leave instance errors to the post-init loader.
        let constants = image_instance_for_scan(object, scene)
            .and_then(|instance| instance.get("constantshadervalues"))
            .and_then(Value::as_object);
        for (key, constant) in constants.into_iter().flatten() {
            if constant
                .get("script")
                .is_some_and(|script| !script.is_null())
            {
                found.push(vec![
                    Segment::Key("instance".into()),
                    Segment::Key("constantshadervalues".into()),
                    Segment::Key(key.clone()),
                ]);
            }
        }
    }
    found
}

fn find_scripts(value: &Value, path: &mut Vec<Segment>, out: &mut Vec<Vec<Segment>>, depth: usize) {
    if depth > MAX_PROPERTY_DEPTH {
        return;
    }
    match value {
        Value::Object(map) => {
            // A pass's constant dictionary can contain uniforms named `script`,
            // `value` or `animation`. Inspect each constant as its own property.
            let is_effect_constants = matches!(
                path.as_slice(),
                [
                    Segment::Key(effects),
                    Segment::Index(_),
                    Segment::Key(passes),
                    Segment::Index(_),
                    Segment::Key(constants),
                ] if effects == "effects" && passes == "passes" && constants == "constantshadervalues"
            );
            if !is_effect_constants
                && !path.is_empty()
                && map.get("script").is_some_and(|s| !s.is_null())
            {
                out.push(path.clone());
                return;
            }
            // A property wrapper's `animation` is curve data validated separately,
            // including any unexpected fields.
            let is_property_wrapper =
                !is_effect_constants && !path.is_empty() && map.contains_key("value");
            for (key, child) in map {
                if key == "animation" && is_property_wrapper {
                    continue;
                }
                path.push(Segment::Key(key.clone()));
                find_scripts(child, path, out, depth + 1);
                path.pop();
            }
        }
        Value::Array(items) => {
            for (index, child) in items.iter().enumerate() {
                path.push(Segment::Index(index));
                find_scripts(child, path, out, depth + 1);
                path.pop();
            }
        }
        _ => {}
    }
}

fn lookup<'a>(value: &'a Value, path: &[Segment]) -> Option<&'a Value> {
    path.iter().try_fold(value, |value, segment| match segment {
        Segment::Key(key) => value.get(key),
        Segment::Index(index) => value.get(index),
    })
}
fn lookup_mut<'a>(value: &'a mut Value, path: &[Segment]) -> Option<&'a mut Value> {
    path.iter().try_fold(value, |value, segment| match segment {
        Segment::Key(key) => value.get_mut(key),
        Segment::Index(index) => value.get_mut(index),
    })
}

fn describe(index: usize, path: &[Segment]) -> String {
    let mut out = format!("objects/{index}");
    for segment in path {
        match segment {
            Segment::Key(key) => {
                out.push('/');
                out.extend(
                    key.chars()
                        .take(64)
                        .map(|c| if c.is_control() { '?' } else { c }),
                );
            }
            Segment::Index(i) => out.push_str(&format!("/{i}")),
        }
    }
    out.truncate(MAX_NAME_BYTES);
    out
}

/// Authored value with a user-property binding resolved; scripts start here.
fn authored<'a>(value: Option<&'a Value>, props: &'a Value) -> Option<&'a Value> {
    crate::scene::resolved_value(value, props, None)
}

fn numbers(value: Option<&Value>) -> Option<Vec<f64>> {
    let parsed: Vec<f64> = match value? {
        Value::String(text) if text.len() <= 1024 => text
            .split_whitespace()
            .map(str::parse)
            .collect::<Result<_, _>>()
            .ok()?,
        Value::Array(items) if items.len() <= 4 => {
            items.iter().map(Value::as_f64).collect::<Option<_>>()?
        }
        Value::Number(n) => vec![n.as_f64()?],
        _ => return None,
    };
    parsed
        .iter()
        .all(|n| n.is_finite() && n.abs() <= MAX_SCENE_VALUE)
        .then_some(parsed)
}

fn vec_or<const N: usize>(value: Option<&Value>, default: [f64; N]) -> [f64; N] {
    match numbers(value) {
        Some(v) if v.len() >= N => std::array::from_fn(|i| v[i]),
        Some(v) if v.len() == 1 => [v[0]; N],
        _ => default,
    }
}

/// Shown frame durations of an image object's sprite-sheet albedo (slot zero
/// of its single-pass material). Anything unreadable is simply not animated
/// here: the loader reports broken assets itself.
fn albedo_animation(assets: &Assets, object: &Value, props: &Value) -> Option<Vec<f64>> {
    let model = assets.json(object.get("image")?.as_str()?).ok()?;
    let material_name = model.get("material")?.as_str()?;
    let material = assets.json(material_name).ok()?;
    let instance = image_instance_for_scan(object, material_name);
    let pass = ImagePass::new(&material, material_name, instance).ok()?;
    let bindings = crate::warning::with_speculative(|| pass.texture_bindings(props)).ok()?;
    let TextureBinding::Asset(name) = bindings.textures.get(&0)? else {
        return None;
    };
    if name.starts_with("_rt_") || name.starts_with("_alias_") {
        return None;
    }
    let path = format!("materials/{name}.tex");
    let (bytes, _) = assets
        .read_optional_with_origin_bounded(&path, assets.limits.asset_bytes)
        .ok()??;
    let seconds =
        crate::texture::spritesheet_frame_seconds(&bytes, &path, assets.limits).ok()??;
    (!seconds.is_empty() && seconds.len() <= MAX_ANIMATION_FRAMES)
        .then(|| seconds.into_iter().map(f64::from).collect())
}

fn text_pointsize(object: &Value, props: &Value) -> f64 {
    authored(object.get("pointsize"), props)
        .and_then(Value::as_f64)
        .unwrap_or(32.0)
}

fn read_layer(object: &Value, props: &Value) -> LayerInit {
    let field = |key: &str| authored(object.get(key), props);
    // Editors leave null placeholders for the other object kinds.
    let has = |key: &str| object.get(key).is_some_and(|v| !v.is_null());
    let kind = if has("image") {
        LayerKind::Image
    } else if has("text") {
        LayerKind::Text
    } else if has("particle") {
        LayerKind::Particle
    } else if has("sound") {
        LayerKind::Sound
    } else {
        LayerKind::Other
    };
    let text = (kind == LayerKind::Text).then(|| {
        field("text")
            .and_then(Value::as_str)
            .map(|s| truncate(s, MAX_SCENE_TEXT_BYTES).replace('\0', ""))
            .unwrap_or_default()
    });
    LayerInit {
        name: object
            .get("name")
            .and_then(Value::as_str)
            .map(|s| truncate(s, MAX_NAME_BYTES).replace('\0', ""))
            .unwrap_or_default(),
        kind,
        origin: vec_or(field("origin"), [0.0; 3]),
        scale: vec_or(field("scale"), [1.0; 3]),
        angles: vec_or(field("angles"), [0.0; 3]),
        alpha: numbers(field("alpha"))
            .and_then(|v| v.first().copied())
            .unwrap_or(1.0),
        color: vec_or(field("color"), [1.0; 3]),
        visible: field("visible").and_then(Value::as_bool).unwrap_or(true),
        text,
        pointsize: (kind == LayerKind::Text).then(|| text_pointsize(object, props)),
        parallax_depth: vec_or(field("parallaxDepth"), [0.0; 2]),
        alignment: field("alignment")
            .and_then(Value::as_str)
            .map(|s| truncate(s, 64).to_owned())
            .unwrap_or_else(|| "center".into()),
        effects: object
            .get("effects")
            .and_then(Value::as_array)
            .map(|effects| {
                effects
                    .iter()
                    .take(MAX_LAYER_EFFECTS)
                    .map(|effect| EffectInit {
                        name: effect
                            .get("name")
                            .and_then(Value::as_str)
                            .map(|s| truncate(s, MAX_NAME_BYTES).replace('\0', ""))
                            .unwrap_or_default(),
                        visible: authored(effect.get("visible"), props)
                            .and_then(Value::as_bool)
                            .unwrap_or(true),
                    })
                    .collect()
            })
            .unwrap_or_default(),
        parent: None,
        texture_animation: None,
        sound: (kind == LayerKind::Sound).then(|| {
            let volume = numbers(field("volume"))
                .and_then(|v| v.first().copied())
                .filter(|v| v.is_finite())
                .unwrap_or(1.0)
                .clamp(0.0, MAX_SOUND_VOLUME);
            let silent = field("startsilent").and_then(Value::as_bool) == Some(true)
                || crate::sound_layer::gated_off_by_condition(object, props);
            SoundState::authored(volume, silent)
        }),
        solid: (kind == LayerKind::Image)
            .then(|| field("solid").and_then(Value::as_bool))
            .flatten(),
    }
}

/// Per scene object: whether it is a sound object that the sound loader takes. One whose own
/// visibility a script drives is not: that loader refuses it.
fn shown_sounds(objects: &[Value], props: &Value, name: &str) -> Result<Vec<bool>, ContentError> {
    if !objects.iter().any(crate::sound_layer::is_sound_object) {
        return Ok(vec![false; objects.len()]);
    }
    let shown = crate::scene::ShownAtLoad::plan(objects, props, name)?;
    Ok(objects
        .iter()
        .enumerate()
        .map(|(index, object)| {
            crate::sound_layer::is_sound_object(object)
                && shown.shows(index, props, name).unwrap_or(false)
        })
        .collect())
}

fn truncate(text: &str, limit: usize) -> &str {
    if text.len() <= limit {
        return text;
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn initial_value(
    binding: Binding,
    key: &str,
    initial: Option<&Value>,
    layer: &LayerInit,
) -> Option<ScriptValue> {
    Some(match binding {
        Binding::Origin => ScriptValue::Vec3(layer.origin),
        Binding::Scale => ScriptValue::Vec3(layer.scale),
        Binding::Angles => ScriptValue::Vec3(layer.angles),
        Binding::Alpha => ScriptValue::Number(layer.alpha),
        Binding::Color => ScriptValue::Vec3(layer.color),
        Binding::Visible => ScriptValue::Bool(layer.visible),
        Binding::ParallaxDepth => ScriptValue::Vec2(layer.parallax_depth),
        Binding::Text => ScriptValue::Text(layer.text.clone()?),
        Binding::Pointsize => ScriptValue::Number(layer.pointsize?),
        Binding::Volume => ScriptValue::Number(layer.sound?.volume),
        Binding::Detached => match initial? {
            Value::Bool(b) => ScriptValue::Bool(*b),
            Value::Number(n) => ScriptValue::Number(n.as_f64().filter(|n| n.is_finite())?),
            Value::String(text) if key == "text" => {
                ScriptValue::Text(truncate(text, MAX_SCENE_TEXT_BYTES).replace('\0', ""))
            }
            value @ (Value::String(_) | Value::Array(_)) => {
                let v = numbers(Some(value))?;
                match v.len() {
                    1 => ScriptValue::Number(v[0]),
                    2 => ScriptValue::Vec2([v[0], v[1]]),
                    3 => ScriptValue::Vec3([v[0], v[1], v[2]]),
                    4 => ScriptValue::Vec4([v[0], v[1], v[2], v[3]]),
                    _ => return None,
                }
            }
            _ => return None,
        },
    })
}

/// Scene objects store a `{name: value}` map; material files store a list of
/// editor records `{key, value, user, …}`.
pub(crate) fn script_property_entries(
    value: Option<&Value>,
) -> impl Iterator<Item = (&str, &Value)> {
    let map_entries = value
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .map(|(key, value)| (Some(key.as_str()), value));
    let list_entries = value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|item| (item.get("key").and_then(Value::as_str), item));
    map_entries
        .chain(list_entries)
        .take(64)
        .filter_map(|(key, value)| Some((key.filter(|key| key.len() <= 128)?, value)))
}

/// `scriptproperties` overrides with user bindings resolved; bounded copy.
fn script_properties(value: Option<&Value>, props: &Value) -> Map<String, Value> {
    let mut out = Map::new();
    for (key, value) in script_property_entries(value) {
        let Some(resolved) = authored(Some(value), props) else {
            continue;
        };
        if serde_json::to_string(resolved).is_ok_and(|s| s.len() <= MAX_SCENE_TEXT_BYTES) {
            out.insert(key.to_owned(), resolved.clone());
        }
    }
    out
}

#[path = "scene_script_live.rs"]
mod live;
pub use live::{
    ConstantBinding, ImageLayerState, LayerChange, LiveLayerUpdate, LiveLayers, LiveScene,
};

#[cfg(test)]
#[path = "scene_script_tests.rs"]
mod tests;
