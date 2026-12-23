use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::Value;
use wlr_script_protocol::MAX_SOUND_VOLUME;

#[path = "scene/text.rs"]
mod text_object;

mod particles;

#[path = "scene/camera_shake.rs"]
mod camera_shake;

#[path = "scene/pulse_legacy.rs"]
mod pulse_legacy;

#[path = "scene/imports.rs"]
mod imports;

#[path = "scene/tint.rs"]
mod tint_native;

#[path = "scene/graph.rs"]
mod graph;

#[path = "scene/groups.rs"]
mod groups;

#[path = "scene/system_font.rs"]
mod system_font;
pub use system_font::set_system_font_roots;

#[path = "scene/puppet.rs"]
mod puppet;

#[path = "scene/shape.rs"]
mod shape;

#[path = "scene/hierarchy.rs"]
pub(crate) mod hierarchy;
#[path = "scene/lights.rs"]
mod lights;

#[path = "scene/presence.rs"]
mod presence;
use presence::{PlannedObjects, Presence};
pub(crate) use presence::{ScenePart, ShownAtLoad, find_in_scene};

#[path = "scene/shader_prefetch.rs"]
mod shader_prefetch;

/// TEX flag 2: clamp UVs (the only flag a text raster carries).
const TEX_FLAG_CLAMP_UVS: u32 = 2;

use crate::assets::Assets;
use crate::property_animation::{
    self, ImageAnimations, ImageProperty, ImagePropertyAnimation, ImagePropertyAnimations,
};
use crate::shader::input::{self, ImagePass, TextureBinding};
use crate::shader::native::{NativeMatch, NativeShader};
use crate::shader::prefetch::{Extension, Helpers, Plan};
use crate::{
    AudioPulse, BlendMode, ContentError, DecodedImage, Godrays, ImageEffect, Limits, Scene,
    SceneImage, Tint, decode_texture, invalid, scene_script::AppliedScene, unsupported,
};

/// Loads scene assets and resolves default user properties without a GPU or compositor.
///
/// Relative loose files override the package, then shared assets supply missing files.
/// Unsupported object/shader capabilities return errors instead of disappearing.
///
/// # Errors
/// Reports bounded I/O, invalid JSON/formats, missing assets, and unsupported content.
pub fn load_scene(project_dir: &Path, assets_dir: Option<&Path>) -> Result<Scene, ContentError> {
    let metadata = crate::load_project(project_dir)?;
    load_scene_from_project(project_dir, assets_dir, &metadata)
}

/// Loads only authored sound objects using default project properties.
///
/// Visual objects and their assets, shaders, scripts and layout are not resolved.
/// Package metadata is indexed when present; encoded audio payload is not read.
/// Returned ranges own their source descriptors. This function does not decode
/// audio or open a device.
///
/// # Errors
/// Reports non-scene projects, bounded I/O, malformed sound data and capabilities.
pub fn load_scene_sounds(
    project_dir: &Path,
    assets_dir: Option<&Path>,
) -> Result<Vec<crate::SceneSound>, ContentError> {
    let metadata = crate::load_project(project_dir)?;
    load_scene_sounds_from_project(project_dir, assets_dir, &metadata, &AtomicBool::new(false))
}

/// Loads only sounds using one immutable, effective project-property snapshot.
///
/// Cancellation uses Acquire checks before and after bounded asset operations,
/// JSON parsing, each object and sound resolution. Blocking filesystem operations cannot
/// be interrupted by this token: the host must retain its worker until it exits.
/// No shader-worker executable, graphics service or script runtime is used.
///
/// # Errors
/// Returns [`ContentError::Cancelled`] at a cooperative checkpoint, or reports
/// non-scene projects and the same asset, property and audio budgets as full loading.
pub fn load_scene_sounds_from_project(
    project_dir: &Path,
    assets_dir: Option<&Path>,
    metadata: &crate::Project,
    cancel: &AtomicBool,
) -> Result<Vec<crate::SceneSound>, ContentError> {
    load_sound_objects(project_dir, assets_dir, metadata, cancel).map(|objects| {
        objects
            .into_iter()
            .filter_map(|(layer, sound)| layer.deferred.is_none().then_some(sound))
            .collect()
    })
}

/// Every visible sound object as its model and its owned encoded tracks,
/// including the layers the mixed player defers (decision `audio/deferred-layer-silent-warning`): a playback
/// actor that implements playlists and SceneScript control plays them all.
///
/// # Errors
/// As [`load_scene_sounds_from_project`].
pub fn load_scene_sound_tracks_from_project(
    project_dir: &Path,
    assets_dir: Option<&Path>,
    metadata: &crate::Project,
    cancel: &AtomicBool,
) -> Result<Vec<(crate::SoundLayer, crate::SceneSound)>, ContentError> {
    load_sound_objects(project_dir, assets_dir, metadata, cancel)
}

/// Model of every visible sound object (decision `audio/sound-layer-model`): what scripts and a
/// playback actor address by id. Applies the same validation, asset
/// resolution and budgets as [`load_scene_sounds_from_project`]; the
/// resolved ranges are released, only track names are kept.
///
/// # Errors
/// As [`load_scene_sounds_from_project`].
pub fn load_scene_sound_layers_from_project(
    project_dir: &Path,
    assets_dir: Option<&Path>,
    metadata: &crate::Project,
    cancel: &AtomicBool,
) -> Result<Vec<crate::SoundLayer>, ContentError> {
    load_sound_objects(project_dir, assets_dir, metadata, cancel)
        .map(|objects| objects.into_iter().map(|(layer, _)| layer).collect())
}

fn load_sound_objects(
    project_dir: &Path,
    assets_dir: Option<&Path>,
    metadata: &crate::Project,
    cancel: &AtomicBool,
) -> Result<Vec<(crate::SoundLayer, crate::SceneSound)>, ContentError> {
    let name = metadata.file();
    check_sound_cancel(Some(cancel), name)?;
    if metadata.kind() != crate::ProjectKind::Scene {
        return Err(unsupported(
            "project.json",
            "wallpaper type other than scene",
        ));
    }
    let assets = sound_step(Some(cancel), name, || {
        Assets::open(project_dir, assets_dir, Limits::default())
    })?;
    let (bytes, _) = sound_step(Some(cancel), name, || {
        assets.read_with_origin_bounded(name, assets.limits.json_bytes)
    })?;
    let data = sound_step(Some(cancel), name, || {
        crate::assets::parse_json(&bytes, name)
    })?;
    let props = metadata.properties();
    let objects = array(&data, "objects", name)?;
    if objects.len() > 4096 {
        return Err(invalid(name, "more than 4096 objects"));
    }
    let shown = ShownAtLoad::plan(objects, props, name)?;
    let mut sounds = Vec::new();
    let mut audio_bytes = 0;
    let mut audio_tracks = 0;
    let controlled = crate::sound_layer::script_controlled_sounds(objects);
    if controlled.dynamic {
        crate::sound_layer::warn_dynamic(name);
    }
    for (index, object) in objects.iter().enumerate() {
        check_sound_cancel(Some(cancel), name)?;
        // Match full-loader dispatch precedence before inspecting visibility:
        // a visual object's property scripts must not become audio dependencies.
        if object.get("image").and_then(Value::as_str).is_some()
            || object.get("text").is_some()
            || object.get("particle").and_then(Value::as_str).is_some()
            || object.get("sound").is_none()
        {
            continue;
        }
        if shown.shows(index, props, name)?
            && let Some(sound) = sound(
                &assets,
                object,
                props,
                name,
                &mut audio_bytes,
                &mut audio_tracks,
                Some(cancel),
                SoundSource::Raw {
                    script_controlled: controlled.controls(index),
                },
            )?
        {
            sounds.push(sound);
        }
    }
    check_sound_cancel(Some(cancel), name)?;
    Ok(sounds)
}

fn check_sound_cancel(cancel: Option<&AtomicBool>, asset: &str) -> Result<(), ContentError> {
    if cancel.is_some_and(|cancel| cancel.load(Ordering::Acquire)) {
        return Err(ContentError::Cancelled {
            asset: asset.to_owned(),
        });
    }
    Ok(())
}

fn sound_step<T>(
    cancel: Option<&AtomicBool>,
    asset: &str,
    operation: impl FnOnce() -> Result<T, ContentError>,
) -> Result<T, ContentError> {
    check_sound_cancel(cancel, asset)?;
    let result = operation();
    check_sound_cancel(cancel, asset)?;
    result
}

/// Loads a scene using one immutable, already classified metadata snapshot.
///
/// The entry and user properties are never reread from `project.json`.
///
/// # Errors
/// Reports non-scene type before opening assets, and bounded content/capability errors.
pub fn load_scene_from_project(
    project_dir: &Path,
    assets_dir: Option<&Path>,
    metadata: &crate::Project,
) -> Result<Scene, ContentError> {
    load_scene_inner(
        project_dir,
        assets_dir,
        metadata,
        None,
        None,
        crate::SceneCpuBudget::default(),
        None,
        None,
    )
}

/// Loads and compiles authored passes before a host allocates its GPU.
/// The executable is selected by the trusted host, never by scene content.
///
/// # Errors
/// Reports content/compiler failures and typed uncertainty about worker retirement.
pub fn load_scene_with_options(
    project_dir: &Path,
    assets_dir: Option<&Path>,
    metadata: &crate::Project,
    options: &crate::SceneLoadOptions<'_>,
) -> Result<Scene, ContentError> {
    let bounded = crate::SceneLoadOptions {
        shader_host: options.shader_host,
        deadline: options
            .deadline
            .min(std::time::Instant::now() + std::time::Duration::from_secs(30)),
        cancel: options.cancel,
    };
    load_scene_inner(
        project_dir,
        assets_dir,
        metadata,
        Some(&bounded),
        None,
        crate::SceneCpuBudget::default(),
        None,
        None,
    )
}

/// Loads a Scene from the retained effective project and its import authorities.
///
/// Base code and assets use only the resolved base root. Preset import roots are
/// never mounted in that namespace. Only active bound texture slots open the
/// winning preset origin; unused scene texture values cause no import I/O.
///
/// # Errors
/// Reports non-scene projects, invalid or unsupported active imports, and the
/// same content/capability errors as [`load_scene_from_project`].
pub fn load_scene_from_resolved(
    resolved: &crate::ResolvedProject,
    assets_dir: Option<&Path>,
) -> Result<Scene, ContentError> {
    load_scene_inner(
        resolved.base_root(),
        assets_dir,
        resolved.project(),
        None,
        Some(resolved),
        crate::SceneCpuBudget::default(),
        None,
        None,
    )
}

/// Loads a resolved Scene with the host's existing trusted shader-worker options.
///
/// The retained resolved project supplies metadata, base root and import identity
/// together. Compiler preparation remains before GPU allocation; no worker path,
/// cancellation/deadline or cleanup ownership is inferred from authored content.
///
/// # Errors
/// Reports cancellation/deadline, active import failures and the existing typed
/// shader-worker cleanup uncertainty without discarding its owned recovery guard.
pub fn load_scene_from_resolved_with_options(
    resolved: &crate::ResolvedProject,
    assets_dir: Option<&Path>,
    options: &crate::SceneLoadOptions<'_>,
) -> Result<Scene, ContentError> {
    check_preparation(Some(options), "project.json")?;
    let bounded = crate::SceneLoadOptions {
        shader_host: options.shader_host,
        deadline: options
            .deadline
            .min(std::time::Instant::now() + std::time::Duration::from_secs(30)),
        cancel: options.cancel,
    };
    load_scene_inner(
        resolved.base_root(),
        assets_dir,
        resolved.project(),
        Some(&bounded),
        Some(resolved),
        crate::SceneCpuBudget::default(),
        None,
        None,
    )
}

/// Loads a retained resolved Scene with a validated trusted CPU pixel budget.
///
/// Retains the resolved base and winning import authorities. Optional shader
/// preparation keeps its30s deadline ceiling and host-owned cleanup contract.
/// Existing resolved entrypoints continue using the default256MiB policy.
///
/// # Errors
/// Reports the same bounded content, cancellation and worker cleanup failures
/// as [`load_scene_from_resolved_with_options`]. This is not an RSS/GPU budget.
pub fn load_scene_from_resolved_with_budget(
    resolved: &crate::ResolvedProject,
    assets_dir: Option<&Path>,
    budget: crate::SceneCpuBudget,
    options: Option<&crate::SceneLoadOptions<'_>>,
) -> Result<Scene, ContentError> {
    let bounded = options.map(|options| crate::SceneLoadOptions {
        shader_host: options.shader_host,
        deadline: options
            .deadline
            .min(std::time::Instant::now() + std::time::Duration::from_secs(30)),
        cancel: options.cancel,
    });
    check_preparation(bounded.as_ref(), "project.json")?;
    load_scene_inner(
        resolved.base_root(),
        assets_dir,
        resolved.project(),
        bounded.as_ref(),
        Some(resolved),
        budget,
        None,
        None,
    )
}

/// Prepare a Scene with an explicitly validated trusted CPU pixel policy.
/// Existing wrappers retain256MiB; only this entrypoint opts into another budget.
/// No policy is read from project JSON. Shader options retain their30s ceiling.
///
/// # Errors
/// Reports the same bounded content, cancellation and worker cleanup failures as
/// the default entrypoints. The budget is not an aggregate/RSS/GPU guarantee.
pub fn load_scene_from_project_with_budget(
    project_dir: &Path,
    assets_dir: Option<&Path>,
    metadata: &crate::Project,
    budget: crate::SceneCpuBudget,
    options: Option<&crate::SceneLoadOptions<'_>>,
) -> Result<Scene, ContentError> {
    let bounded = options.map(|options| crate::SceneLoadOptions {
        shader_host: options.shader_host,
        deadline: options
            .deadline
            .min(std::time::Instant::now() + std::time::Duration::from_secs(30)),
        cancel: options.cancel,
    });
    check_preparation(bounded.as_ref(), "project.json")?;
    load_scene_inner(
        project_dir,
        assets_dir,
        metadata,
        bounded.as_ref(),
        None,
        budget,
        None,
        None,
    )
}

/// Same as [`load_scene_from_resolved_with_budget`], and records in
/// `object_images` the image every scene object produced (None when it drew
/// none), for in-place user-property changes.
///
/// # Errors
/// As [`load_scene_from_resolved_with_budget`].
pub fn load_scene_from_resolved_indexed(
    resolved: &crate::ResolvedProject,
    assets_dir: Option<&Path>,
    budget: crate::SceneCpuBudget,
    options: Option<&crate::SceneLoadOptions<'_>>,
    object_images: &mut Vec<Option<usize>>,
) -> Result<Scene, ContentError> {
    let bounded = options.map(|options| crate::SceneLoadOptions {
        shader_host: options.shader_host,
        deadline: options
            .deadline
            .min(std::time::Instant::now() + std::time::Duration::from_secs(30)),
        cancel: options.cancel,
    });
    check_preparation(bounded.as_ref(), "project.json")?;
    let mut bindings = Vec::new();
    let (scene, _) = load_scene_indexed(
        &open_scene_assets(resolved.base_root(), assets_dir, resolved.project())?,
        resolved.project(),
        bounded.as_ref(),
        Some(resolved),
        budget,
        None,
        None,
        Some(&mut bindings),
    )?;
    *object_images = bindings
        .into_iter()
        .map(|binding| binding.map(|binding| binding.index))
        .collect();
    Ok(scene)
}

pub(crate) fn load_scene_text(
    resolved: &crate::ResolvedProject,
    assets: Option<&Path>,
    budget: crate::SceneCpuBudget,
    options: Option<&crate::SceneLoadOptions<'_>>,
    inputs: &crate::scene_text::TextSceneInputs<'_>,
) -> Result<Scene, ContentError> {
    let bounded = options.map(|options| crate::SceneLoadOptions {
        shader_host: options.shader_host,
        deadline: options
            .deadline
            .min(std::time::Instant::now() + std::time::Duration::from_secs(30)),
        cancel: options.cancel,
    });
    check_preparation(bounded.as_ref(), "project.json")?;
    load_scene_inner(
        resolved.base_root(),
        assets,
        resolved.project(),
        bounded.as_ref(),
        Some(resolved),
        budget,
        Some(inputs),
        None,
    )
}

/// Font lookup kept by a live scene for text rebuilt after load.
pub(crate) type LiveSystemFonts = system_font::SystemFonts;

/// Live text canvas helpers (decision `scenescript/live-text-canvas-grows`).
pub(crate) use text_object::{CANVAS_MAX_SIDE, place_in_canvas};

/// Host system fonts for a live scene (indexed lazily on the first lookup).
pub(crate) fn live_system_fonts() -> LiveSystemFonts {
    system_font::SystemFonts::host()
}

/// Rasterizes one text object again with a new string (live SceneScript text).
#[allow(clippy::too_many_arguments)]
pub(crate) fn rebuild_text(
    assets: &Assets,
    system_fonts: &LiveSystemFonts,
    object: &Value,
    props: &Value,
    scene_asset: &str,
    scene_size: [u32; 2],
    text: &str,
) -> Result<(SceneImage, [f32; 2]), ContentError> {
    let mut budget = 0;
    text_object::load_configured(
        assets,
        object,
        props,
        scene_asset,
        scene_size,
        &mut budget,
        Some(text),
        None,
        system_fonts,
    )
    .map(|loaded| (loaded.image, loaded.local))
}

/// Image produced by a scene object, with its placement policy and optional text raster.
#[derive(Debug)]
pub(crate) struct ScriptImage {
    pub(crate) index: usize,
    pub(crate) fullscreen_snapshot: bool,
    pub(crate) text: Option<ScriptText>,
}

/// Inputs and placement of the loaded text raster.
#[derive(Debug)]
pub(crate) struct ScriptText {
    pub(crate) string: String,
    pub(crate) pointsize: f32,
    pub(crate) local: [f32; 2],
    pub(crate) canvas_margin: Option<[u32; 2]>,
}

type ValidateHiddenImage<'a> = dyn Fn(&Assets, usize, &SceneImage) -> Result<(), ContentError> + 'a;

#[derive(Clone, Copy)]
pub(crate) struct ScriptLoad<'a> {
    pub(crate) applied: &'a AppliedScene,
    pub(crate) validate_hidden: Option<&'a ValidateHiddenImage<'a>>,
    /// The prefetch pool opened before `init` answered; the load extends it
    /// with its exact plan instead of opening its own.
    pub(crate) pool: Option<&'a Extension<'a>>,
}

/// Loads a Scene from a script-snapshot copy of its JSON (see `scene_script`).
/// `image_objects` receives the image binding produced by every object.
pub(crate) fn load_scene_scripted(
    resolved: &crate::ResolvedProject,
    assets: &Assets,
    budget: crate::SceneCpuBudget,
    options: Option<&crate::SceneLoadOptions<'_>>,
    script: ScriptLoad<'_>,
    image_objects: Option<&mut Vec<Option<ScriptImage>>>,
) -> Result<(Scene, usize), ContentError> {
    let bounded = options.map(|options| crate::SceneLoadOptions {
        shader_host: options.shader_host,
        deadline: options
            .deadline
            .min(std::time::Instant::now() + std::time::Duration::from_secs(30)),
        cancel: options.cancel,
    });
    check_preparation(bounded.as_ref(), "project.json")?;
    load_scene_indexed(
        assets,
        resolved.project(),
        bounded.as_ref(),
        Some(resolved),
        budget,
        None,
        Some(script),
        image_objects,
    )
}

/// Lights of a scene JSON as the loader reads them (live light bindings).
pub(crate) fn scene_lighting(
    data: &Value,
    props: &Value,
    name: &str,
) -> Result<crate::SceneLighting, ContentError> {
    lights::parse(&data["general"], array(data, "objects", name)?, props, name)
}

// One private loader for every entrypoint; the two optional inputs are the
// text and script snapshots of the same retained scene.
#[allow(clippy::too_many_arguments)]
fn load_scene_inner(
    project_dir: &Path,
    assets_dir: Option<&Path>,
    metadata: &crate::Project,
    options: Option<&crate::SceneLoadOptions<'_>>,
    resolved: Option<&crate::ResolvedProject>,
    budget: crate::SceneCpuBudget,
    text_inputs: Option<&crate::scene_text::TextSceneInputs<'_>>,
    script: Option<ScriptLoad<'_>>,
) -> Result<Scene, ContentError> {
    load_scene_indexed(
        &open_scene_assets(project_dir, assets_dir, metadata)?,
        metadata,
        options,
        resolved,
        budget,
        text_inputs,
        script,
        None,
    )
    .map(|(scene, _)| scene)
}

/// The prefetch plan of a scripted scene, read the way the loader reads it.
pub(crate) fn plan_scripted(
    resolved: &crate::ResolvedProject,
    assets: &Assets,
    budget: crate::SceneCpuBudget,
    options: &crate::SceneLoadOptions<'_>,
    script: ScriptLoad<'_>,
) -> Result<Plan, ContentError> {
    let metadata = resolved.project();
    let (props, name) = (metadata.properties(), metadata.file());
    let (assets, data, dynamic_alpha) = read_scene(assets, metadata, budget, None, Some(script))?;
    let (_, layers) = scene_layers(&assets, &data, &dynamic_alpha, props, name, Some(script))?;
    shader_prefetch::plan(&assets, &layers, props, name, options)
}

/// The loader proper. `image_objects`, when given, receives for every scene
/// object the binding of the image it produced (live SceneScript).
#[allow(clippy::too_many_arguments)]
fn load_scene_indexed(
    assets: &Assets,
    metadata: &crate::Project,
    options: Option<&crate::SceneLoadOptions<'_>>,
    resolved: Option<&crate::ResolvedProject>,
    budget: crate::SceneCpuBudget,
    text_inputs: Option<&crate::scene_text::TextSceneInputs<'_>>,
    script: Option<ScriptLoad<'_>>,
    mut image_objects: Option<&mut Vec<Option<ScriptImage>>>,
) -> Result<(Scene, usize), ContentError> {
    let (props, name) = (metadata.properties(), metadata.file());
    let (assets, data, dynamic_alpha) = read_scene(assets, metadata, budget, text_inputs, script)?;
    let (scene, layers) = scene_layers(&assets, &data, &dynamic_alpha, props, name, script)?;
    if let Some(bindings) = image_objects.as_deref_mut() {
        bindings.clear();
        bindings.resize_with(layers.planned.objects.len(), || None);
    }
    let pool = script.and_then(|script| script.pool);
    let helpers = match pool {
        Some(_) => Helpers::default(),
        None => options.map_or_else(Helpers::default, |_| Helpers::for_scene()),
    };
    let plan = match options.filter(|_| pool.is_some() || helpers.is_enabled()) {
        Some(options) => crate::warning::with_speculative(|| {
            shader_prefetch::plan(&assets, &layers, props, name, options)
        })?,
        None => Plan::default(),
    };
    let general = &data["general"];
    let load = |options: Option<&crate::SceneLoadOptions<'_>>| {
        let scripted = layers.planned.scripted;
        let load = || {
            load_scene_objects(
                assets,
                layers,
                scene,
                general,
                props,
                name,
                options,
                resolved,
                text_inputs,
                script,
                image_objects,
            )
        };
        if scripted {
            crate::warning::track_scene_warnings(load)
        } else {
            load()
        }
    };
    match pool {
        Some(pool) => {
            pool.extend(plan);
            load(options)
        }
        None => plan.load(options, helpers, load),
    }
}

/// Opens the asset namespace of one scene load.
fn open_scene_assets(
    project_dir: &Path,
    assets_dir: Option<&Path>,
    metadata: &crate::Project,
) -> Result<Assets, ContentError> {
    if metadata.kind() != crate::ProjectKind::Scene {
        return Err(unsupported(
            "project.json",
            "wallpaper type other than scene",
        ));
    }
    Assets::open(project_dir, assets_dir, Limits::default())
}

/// The loader's view of the assets and the scene JSON it works on: the
/// script snapshot when given, otherwise the authored file with unexecuted
/// property scripts stripped and its dynamic-alpha objects.
fn read_scene(
    assets: &Assets,
    metadata: &crate::Project,
    budget: crate::SceneCpuBudget,
    text_inputs: Option<&crate::scene_text::TextSceneInputs<'_>>,
    script: Option<ScriptLoad<'_>>,
) -> Result<(Assets, Value, BTreeSet<usize>), ContentError> {
    let mut assets = assets.view(scene_limits(budget));
    let name = metadata.file();
    let mut data = match script {
        Some(script) => script.applied.data.clone(),
        None => assets.json(name)?,
    };
    if text_inputs.is_some_and(|input| input.plan.data != data) {
        return Err(invalid(name, "text preparation scene snapshot changed"));
    }
    assets.enable_animation_diagnostics();
    if script.is_none() {
        diagnose_scene_animations(&data, name, |_, _| true);
    }
    let mut dynamic_alpha = BTreeSet::new();
    if script.is_none()
        && let Some(objects) = data.get_mut("objects").and_then(Value::as_array_mut)
    {
        for (index, object) in objects.iter_mut().enumerate() {
            if object_alpha_is_dynamic(object) {
                dynamic_alpha.insert(index);
            }
            strip_unexecuted_property_scripts(object, name);
        }
    }
    Ok((assets, data, dynamic_alpha))
}

/// Content limits of a scene prepared under `budget`.
pub(crate) fn scene_limits(budget: crate::SceneCpuBudget) -> Limits {
    Limits {
        scene_decoded_bytes: budget.bytes(),
        ..Limits::default()
    }
}

/// The empty scene with its general settings and the planned layers.
fn scene_layers<'a>(
    assets: &Assets,
    data: &'a Value,
    dynamic_alpha: &'a BTreeSet<usize>,
    props: &Value,
    name: &str,
    script: Option<ScriptLoad<'a>>,
) -> Result<(Scene, SceneLayers<'a>), ContentError> {
    let general = &data["general"];
    let shake = camera_shake::parse(general, props, name)?;
    let [width, height] = presence::canvas(data, name)?;
    let clear = vector(general.get("clearcolor"), [0.0; 3], props, name)?;
    let scene = Scene {
        width,
        height,
        clear_color: [clear[0], clear[1], clear[2], 1.0],
        images: Vec::new(),
        property_animations: Vec::new(),
        draw_order: Some(Vec::new()),
        particles: Vec::new(),
        particle_atlases: Vec::new(),
        sounds: Vec::new(),
        property_modules: Vec::new(),
        bloom: scene_bloom(general, props, name)?,
        parallax: scene_parallax(general, props, name)?,
        shake,
        camera_zoom: scene_zoom(general, props, name)?,
    };
    // Lights draw nothing themselves; lit base materials read all of them.
    let lighting = lights::parse(general, presence::objects(data, name)?, props, name)?;
    let planned =
        PlannedObjects::plan(assets, data, [width, height], props, name, script.is_some())?;
    let layers = SceneLayers {
        planned,
        dynamic_alpha: script.map_or(dynamic_alpha, |script| &script.applied.dynamic_alpha),
        lighting,
    };
    Ok((scene, layers))
}

struct SceneLayers<'a> {
    planned: PlannedObjects<'a>,
    dynamic_alpha: &'a BTreeSet<usize>,
    lighting: crate::SceneLighting,
}

#[allow(clippy::too_many_arguments)]
fn load_scene_objects(
    mut assets: Assets,
    layers: SceneLayers<'_>,
    mut scene: Scene,
    general: &Value,
    props: &Value,
    name: &str,
    options: Option<&crate::SceneLoadOptions<'_>>,
    resolved: Option<&crate::ResolvedProject>,
    text_inputs: Option<&crate::scene_text::TextSceneInputs<'_>>,
    script: Option<ScriptLoad<'_>>,
    mut image_objects: Option<&mut Vec<Option<ScriptImage>>>,
) -> Result<(Scene, usize), ContentError> {
    let SceneLayers {
        planned,
        dynamic_alpha,
        lighting,
    } = layers;
    let PlannedObjects {
        objects,
        graph,
        world,
        groups,
        scripted,
    } = &planned;
    let (objects, scripted) = (*objects, *scripted);
    let (width, height) = (scene.width, scene.height);
    let mut effect_animation_diagnostics = EffectAnimationDiagnostics {
        objects,
        asset: name,
        routes: std::collections::BTreeMap::new(),
        skipped_layers: std::collections::BTreeMap::new(),
        failed_hidden: BTreeSet::new(),
    };
    let mut budget = 0usize;
    let mut imports = imports::TextureImports::new(resolved);
    let mut audio_bytes = 0u64;
    let mut audio_tracks = 0usize;
    let mut particle_nodes = particles::Traversal::default();
    let mut particle_atlases = crate::particle_atlas::AtlasRegistry::default();
    // Loaded composition group object index -> its image index.
    let mut group_images = std::collections::BTreeMap::new();
    let mut draws: Vec<(usize, crate::SceneDraw)> = Vec::new();
    let mut layer_outputs = std::collections::BTreeMap::new();
    // Indexed only when a text object names a `systemfont_`.
    let system_fonts = system_font::SystemFonts::host();
    let mut puppet_models = puppet::Models::default();
    let validate_hidden = script.and_then(|script| script.validate_hidden);
    let context = ImageLoadContext {
        assets: &assets,
        props,
        name,
        options,
        lighting: &lighting,
        dynamic_alpha,
        validate_hidden,
    };
    let mut deferred = Vec::new();
    for &object_index in graph.sequence() {
        let authored = &objects[object_index];
        let is_shape = shape::is_object(authored);
        let object = world.get(objects, object_index);
        check_preparation(options, name)?;
        let model_name = authored.get("image").and_then(Value::as_str);
        let offscreen = graph.offscreen(object_index);
        let show_producer_live = scripted && offscreen && (model_name.is_some() || is_shape);
        match planned.presence(object_index, props, name)? {
            Presence::Shown => {}
            Presence::Deferred => {
                deferred.push(object_index);
                continue;
            }
            Presence::Absent => {
                warn_static_image_animations(&objects[object_index], name, "hidden image");
                effect_animation_diagnostics
                    .skipped_layers
                    .insert(object_index, "layer is hidden");
                continue;
            }
        }
        let placed = if scripted {
            world.place_live(objects, object_index, [width, height], props, name)?
        } else {
            Cow::Borrowed(object)
        };
        let object = placed.as_ref();
        if model_name.is_some() || is_shape {
            let image = ImageObject {
                object_index,
                object,
                parallax: layer_parallax(&context, &scene, &planned, object_index)?,
                authored,
                linked: world.linked(object_index),
                group_member: groups.group_of(object_index).is_some(),
                offscreen,
                draw: !offscreen || show_producer_live,
                initially_visible: !show_producer_live,
                publish_output: graph.is_producer(object_index)
                    || (scripted && graph.is_referenced(object_index)),
            };
            let mut state = ImageLoad {
                scene: &mut scene,
                budget: &mut budget,
                imports: &mut imports,
                puppet_models: &mut puppet_models,
                draws: &mut draws,
                group_images: &mut group_images,
                layer_outputs: &mut layer_outputs,
                routes: &mut effect_animation_diagnostics.routes,
                skipped_layers: &mut effect_animation_diagnostics.skipped_layers,
                image_bindings: image_objects.as_deref_mut().map(Vec::as_mut_slice),
            };
            if let Some(model_name) = model_name {
                image.load(model_name, &context, &mut state)?;
            } else {
                image.load_shape(&context, &mut state)?;
            }
        } else if object.get("text").is_some() {
            let parallax = layer_parallax(&context, &scene, &planned, object_index)?;
            let has_effects = text_object::has_effects(object);
            let keep_binding = image_objects.is_some();
            let load_text = |object: &Value| -> Result<_, ContentError> {
                let _trace = crate::load_trace::span(crate::load_trace::Phase::Text);
                // Publish the charge only after both the raster and canvas fit.
                let mut charged = budget;
                let mut loaded = text_object::load_configured(
                    &assets,
                    object,
                    props,
                    name,
                    [width, height],
                    &mut charged,
                    text_inputs.and_then(|input| input.value(object_index)),
                    text_inputs.map(|input| input.aliases),
                    &system_fonts,
                )?;
                let canvas_margin = if has_effects && keep_binding {
                    // Allow the live canvas to absorb common string changes
                    // (decision `scenescript/live-text-canvas-grows`).
                    Some(text_object::live_canvas(
                        &mut loaded.image,
                        object,
                        props,
                        name,
                        assets.limits,
                        &mut charged,
                    )?)
                } else {
                    None
                };
                let binding = keep_binding.then(|| ScriptText {
                    string: loaded.string.into_owned(),
                    pointsize: loaded.pointsize,
                    local: loaded.local,
                    canvas_margin,
                });
                Ok((loaded.image, binding, charged))
            };
            let (mut image, text, charged) = match load_text(object) {
                Ok(loaded) => loaded,
                Err(error) => {
                    let Some(pointsize) =
                        script.and_then(|script| script.applied.init_pointsize.get(&object_index))
                    else {
                        return Err(error);
                    };
                    check_preparation(options, name)?;
                    // Keep the script snapshot for live state and retry the same world placement.
                    let mut authored = object.clone();
                    let fields = authored
                        .as_object_mut()
                        .expect("a text object has a text field");
                    if let Some(value) = &pointsize.authored {
                        fields.insert("pointsize".into(), value.clone());
                    } else {
                        fields.remove("pointsize");
                    }
                    let loaded = load_text(&authored)?;
                    let layer = match object.get("name").and_then(Value::as_str) {
                        Some(layer) if !layer.is_empty() => format!("layer {layer:?}"),
                        _ => format!("object #{object_index}"),
                    };
                    crate::warning::warn(
                        name,
                        format!(
                            "scenescript: init pointsize {} of {layer} not drawn: {error} (keeping the authored size)",
                            pointsize.written,
                        ),
                    );
                    loaded
                }
            };
            budget = charged;
            image.parallax_depth = parallax.depth;
            image.pivot = parallax.pivot;
            if has_effects {
                // The glyph raster is the layer's decoded source: one clamped,
                // linearly filtered level whose logical extent is the raster itself.
                let extent = image.source.extent();
                let sampling = crate::TextureSampling {
                    address: crate::TextureAddress::ClampToEdge,
                    mag: crate::TextureFilter::Linear,
                    min: crate::TextureFilter::Linear,
                    mip: crate::TextureFilter::Linear,
                };
                let info = crate::TextureInfo {
                    storage: extent,
                    logical: extent,
                    flags: TEX_FLAG_CLAMP_UVS,
                    sampling,
                    mip_extents: vec![extent],
                };
                image.effects = load_effect_chain(
                    &assets,
                    props,
                    name,
                    options,
                    &layer_outputs,
                    &mut imports,
                    &mut budget,
                    &mut scene.property_modules,
                    &mut effect_animation_diagnostics.routes,
                    EffectChain {
                        object,
                        object_index,
                        own_id: object.get("id").and_then(Value::as_u64),
                        image_index: scene.images.len(),
                        size: image.size,
                        base_builtins: None,
                        local_target_sampling: sampling,
                        authored_source: Some(crate::SourceCopy {
                            info,
                            texels: crate::TexelLayout::Rgba8,
                            additional_mips: Vec::new(),
                        }),
                        authored_extent: None,
                        authored_sampling: Some(sampling),
                        effect_plan: effect_preparations(&assets, object, props, name, options)?,
                        direct_draw: None,
                        copy_background: text_object::copies_background(
                            object,
                            props,
                            name,
                            groups.group_of(object_index).is_some(),
                        )?,
                    },
                )?;
            }
            draws.push((object_index, crate::SceneDraw::Image(scene.images.len())));
            if let Some(bindings) = image_objects.as_deref_mut() {
                bindings[object_index] = Some(ScriptImage {
                    index: scene.images.len(),
                    fullscreen_snapshot: false,
                    text,
                });
            }
            scene.images.push(image);
        } else if let Some(particle_name) = object.get("particle").and_then(Value::as_str) {
            let particle_start = scene.particles.len();
            scene.particles.extend(particles::load(
                &assets,
                object,
                particle_name,
                particles::Context {
                    props,
                    general,
                    parallax: layer_parallax(&context, &scene, &planned, object_index)?,
                    budget: &mut budget,
                    atlases: &mut particle_atlases,
                    options,
                },
                &mut particle_nodes,
            )?);
            // Aggregate live slots of the top-level systems (decision `particles/shared-limits-frame-budget`).
            let slots = scene
                .particles
                .iter()
                .map(|system| u64::from(system.max_count))
                .sum::<u64>();
            if slots > crate::PARTICLE_MAX_SCENE_SLOTS {
                return Err(crate::unsupported(
                    particle_name,
                    format!(
                        "scene particle slots {slots} above {}",
                        crate::PARTICLE_MAX_SCENE_SLOTS
                    ),
                ));
            }
            let len = scene.particles.len() - particle_start;
            if len > 0 {
                draws.push((
                    object_index,
                    crate::SceneDraw::Particles {
                        start: particle_start,
                        len,
                    },
                ));
            }
        } else if object.get("light").is_some() {
            // Parsed with the scene's lighting before the layer loop.
        } else if object.get("sound").is_some() {
            if let Some((layer, sound)) = sound(
                &assets,
                object,
                props,
                name,
                &mut audio_bytes,
                &mut audio_tracks,
                None,
                SoundSource::ScriptFree,
            )? && layer.deferred.is_none()
            {
                scene.sounds.push(sound);
            }
        } else {
            return Err(unsupported(
                name,
                format!(
                    "object {} is not an image or supported particle",
                    object["id"]
                ),
            ));
        }
    }
    let first_pass_draws = if deferred.is_empty() {
        std::mem::take(&mut draws)
    } else {
        draws.clone()
    };
    finish_draw_order(
        &mut scene,
        first_pass_draws,
        groups,
        &group_images,
        graph,
        name,
    )?;
    if scene
        .images
        .iter()
        .any(|image| image.color_blend_mode.is_some())
    {
        check_color_blend_pass(&assets, options)?;
    }
    crate::property::validate_targets(&scene)?;

    // A prepared composition group must own the draw of each of its members.
    deferred.sort_by_key(|&index| groups.group_of(index).is_some());
    for object_index in deferred {
        check_preparation(options, name)?;
        let context = ImageLoadContext {
            assets: &assets,
            props,
            name,
            options,
            lighting: &lighting,
            dynamic_alpha,
            validate_hidden,
        };
        let mut state = ImageLoad {
            scene: &mut scene,
            budget: &mut budget,
            imports: &mut imports,
            puppet_models: &mut puppet_models,
            draws: &mut draws,
            group_images: &mut group_images,
            layer_outputs: &mut layer_outputs,
            routes: &mut effect_animation_diagnostics.routes,
            skipped_layers: &mut effect_animation_diagnostics.skipped_layers,
            image_bindings: image_objects.as_deref_mut().map(Vec::as_mut_slice),
        };
        let (result, warnings) = crate::warning::DeferredWarnings::collect(|| {
            state.load_hidden(object_index, &context, &planned)
        });
        // The caller needs the cleanup owner even if the load was interrupted.
        let result = match result {
            Err(error @ ContentError::ShaderWorkerCleanupUnconfirmed { .. }) => return Err(error),
            result => result,
        };
        check_preparation(options, name)?;
        match result {
            Ok(()) => warnings.publish(),
            Err(error) if preparation_interrupted(&error) => return Err(error),
            Err(error) => {
                // Let a later successful layer report diagnostics encountered
                // here. The warning sink remembers previously published ones.
                assets.enable_animation_diagnostics();
                effect_animation_diagnostics
                    .failed_hidden
                    .insert(object_index);
                let layer = objects[object_index].get("name").and_then(Value::as_str);
                let layer = layer
                    .filter(|name| !name.is_empty())
                    .map_or_else(|| format!("#{object_index}"), str::to_owned);
                let layer = &layer[..layer.floor_char_boundary(64)];
                let prefix = format!("scene: layer {layer} hidden at load was not prepared: ");
                let suffix = "; it cannot be shown live";
                let reason = error.to_string();
                let end = reason.floor_char_boundary(256 - prefix.len() - suffix.len());
                crate::warning::warn(name, format!("{prefix}{}{suffix}", &reason[..end]));
            }
        }
    }
    if scene.images.is_empty() && scene.particles.is_empty() {
        return Err(invalid(name, "scene contains no supported visible objects"));
    }
    scene.particle_atlases = particle_atlases.into_resources();
    Ok((scene, budget))
}

fn finish_draw_order(
    scene: &mut Scene,
    mut draws: Vec<(usize, crate::SceneDraw)>,
    groups: &groups::CompositionGroups,
    group_images: &BTreeMap<usize, usize>,
    graph: &graph::LayerGraph,
    name: &str,
) -> Result<(), ContentError> {
    // A required offscreen producer can belong to a deferred group. Its draw
    // stays registered in the input list and joins the order once the group loads.
    draws.retain(|&(object_index, _)| {
        !graph.offscreen(object_index)
            || groups
                .group_of(object_index)
                .is_none_or(|group| group_images.contains_key(&group))
    });
    // Draws follow source order even when producers were loaded early; each
    // prefix read then names the ordinal of its own draw.
    draws.sort_by_key(|(object_index, _)| *object_index);
    // Group members then move directly before their composition layer's draw.
    set_draw_order(scene, groups.reorder(draws, group_images, name)?);
    scene.validated_draw_order()?;
    Ok(())
}

fn set_draw_order(scene: &mut Scene, order: Vec<crate::SceneDraw>) {
    for (ordinal, draw) in order.iter().enumerate() {
        if let crate::SceneDraw::Image(index) = *draw
            && let crate::ImageSource::AuthoredBase(pass) = &mut scene.images[index].source
        {
            for texture in pass.textures.values_mut() {
                if let crate::PassTexture::SceneSnapshot(read) = texture {
                    read.before_draw = ordinal;
                }
            }
        }
    }
    scene.draw_order = Some(order);
}

/// A result the planner may skip: content errors become `None`, for the loader
/// to report; an interrupted preparation stays an error.
pub(crate) fn unless_interrupted<T>(
    result: Result<T, ContentError>,
) -> Result<Option<T>, ContentError> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if preparation_interrupted(&error) => Err(error),
        Err(_) => Ok(None),
    }
}

fn preparation_interrupted(error: &ContentError) -> bool {
    match error {
        ContentError::Cancelled { .. } => true,
        ContentError::Invalid { reason, .. } => {
            matches!(
                reason.as_str(),
                "scene preparation cancelled"
                    | "scene preparation deadline"
                    | "shader preparation cancelled"
                    | "shader preparation deadline"
            ) || reason.starts_with("worker: cancelled:")
                || reason.starts_with("worker: program_timeout:")
        }
        // Shader input errors are wrapped by the input loader as capabilities.
        ContentError::Unsupported { feature, .. } => feature
            .split_once(": ")
            .and_then(|(_, rest)| rest.split_once(": "))
            .is_some_and(|(code, _)| {
                matches!(code, "cancelled" | "deadline" | "cancelled_or_deadline")
            }),
        _ => false,
    }
}

struct ImageLoadContext<'a> {
    assets: &'a Assets,
    props: &'a Value,
    name: &'a str,
    options: Option<&'a crate::SceneLoadOptions<'a>>,
    lighting: &'a crate::SceneLighting,
    /// Objects whose authored alpha is bound to a user property, script or animation.
    dynamic_alpha: &'a BTreeSet<usize>,
    validate_hidden: Option<&'a ValidateHiddenImage<'a>>,
}

struct ImageLoad<'a, 'resolved> {
    scene: &'a mut Scene,
    budget: &'a mut usize,
    imports: &'a mut imports::TextureImports<'resolved>,
    puppet_models: &'a mut puppet::Models,
    draws: &'a mut Vec<(usize, crate::SceneDraw)>,
    group_images: &'a mut BTreeMap<usize, usize>,
    layer_outputs: &'a mut BTreeMap<u64, crate::LayerOutputRead>,
    routes: &'a mut BTreeMap<(usize, usize), EffectAnimationRoute>,
    skipped_layers: &'a mut BTreeMap<usize, &'static str>,
    image_bindings: Option<&'a mut [Option<ScriptImage>]>,
}

impl ImageLoad<'_, '_> {
    fn load_hidden(
        &mut self,
        root: usize,
        context: &ImageLoadContext<'_>,
        planned: &PlannedObjects<'_>,
    ) -> Result<(), ContentError> {
        let PlannedObjects {
            objects,
            graph,
            world,
            groups,
            ..
        } = planned;
        let existing_output = |index: usize| {
            objects[index]["id"]
                .as_u64()
                .and_then(|id| self.layer_outputs.get(&id))
                .map(|output| output.image)
        };
        let already_prepared = existing_output(root);
        let sequence = if already_prepared.is_some() {
            Vec::new()
        } else {
            graph.deferred_sequence(root, |index| existing_output(index).is_some(), context.name)?
        };
        let image_start = self.scene.images.len();
        let draw_start = self.draws.len();
        let animation_start = self.scene.property_animations.len();
        let module_start = self.scene.property_modules.len();
        let budget = *self.budget;
        let materials = self.imports.begin_image();
        let puppets = self.puppet_models.clone();
        let mut routes = std::mem::take(self.routes);
        let mut skipped_layers = std::mem::take(self.skipped_layers);
        let order = self.scene.draw_order.take();

        // Only image and shape producers can enter this transaction. Audio
        // tracks, particle systems, atlas resources and traversal are untouched.
        let result = (|| {
            if let Some(image) = already_prepared {
                // An earlier deferred consumer loaded this image as its producer.
                self.draws.push((root, crate::SceneDraw::Image(image)));
            }
            for object_index in sequence {
                check_preparation(context.options, context.name)?;
                let next_image = self.scene.images.len();
                let placed = world.place_live(
                    objects,
                    object_index,
                    [self.scene.width, self.scene.height],
                    context.props,
                    context.name,
                )?;
                let authored = &objects[object_index];
                let offscreen = object_index != root;
                let image = ImageObject {
                    object_index,
                    object: placed.as_ref(),
                    parallax: layer_parallax(context, self.scene, planned, object_index)?,
                    authored,
                    linked: world.linked(object_index),
                    group_member: groups.group_of(object_index).is_some(),
                    offscreen,
                    draw: !offscreen,
                    initially_visible: false,
                    publish_output: graph.is_referenced(object_index),
                };
                let model_name = authored.get("image").and_then(Value::as_str);
                diagnose_object_animations(authored, context.name);
                if let Some(model_name) = model_name {
                    image.load(model_name, context, self)?;
                } else if shape::is_object(authored) {
                    image.load_shape(context, self)?;
                }
                if let Some(validate) = context.validate_hidden
                    && let Some(image) = self.scene.images.get(next_image)
                {
                    validate(context.assets, object_index, image)?;
                }
            }
            finish_draw_order(
                self.scene,
                self.draws.clone(),
                groups,
                self.group_images,
                graph,
                context.name,
            )?;
            if self.scene.images[image_start..]
                .iter()
                .any(|image| image.color_blend_mode.is_some())
            {
                check_color_blend_pass(context.assets, context.options)?;
            }
            crate::property::validate_targets(self.scene)
        })();

        self.imports.finish_image(materials, result.is_ok());
        if result.is_ok() {
            routes.append(self.routes);
            skipped_layers.append(self.skipped_layers);
        } else {
            *self.budget = budget;
            *self.puppet_models = puppets;
            self.scene.images.truncate(image_start);
            self.scene.property_animations.truncate(animation_start);
            self.scene.property_modules.truncate(module_start);
            self.draws.truncate(draw_start);
            self.group_images.retain(|_, image| *image < image_start);
            self.layer_outputs
                .retain(|_, output| output.image < image_start);
            if let Some(bindings) = self.image_bindings.as_deref_mut() {
                for binding in bindings {
                    if binding
                        .as_ref()
                        .is_some_and(|binding| binding.index >= image_start)
                    {
                        *binding = None;
                    }
                }
            }
            if let Some(order) = order {
                set_draw_order(self.scene, order);
            }
        }
        *self.routes = routes;
        *self.skipped_layers = skipped_layers;
        result
    }
}

struct ImageObject<'a> {
    object_index: usize,
    object: &'a Value,
    parallax: LayerParallax,
    authored: &'a Value,
    linked: bool,
    group_member: bool,
    offscreen: bool,
    draw: bool,
    initially_visible: bool,
    publish_output: bool,
}

impl ImageObject<'_> {
    fn load(
        self,
        model_name: &str,
        context: &ImageLoadContext<'_>,
        state: &mut ImageLoad<'_, '_>,
    ) -> Result<(), ContentError> {
        let ImageLoadContext {
            assets,
            props,
            name,
            options,
            lighting,
            ..
        } = *context;
        let ImageLoad {
            scene,
            budget,
            imports,
            puppet_models,
            draws,
            group_images,
            layer_outputs,
            routes,
            skipped_layers,
            image_bindings,
        } = state;
        let budget = &mut **budget;
        let image_binding = image_bindings
            .as_deref_mut()
            .map(|bindings| &mut bindings[self.object_index]);
        let Self {
            object_index,
            object,
            parallax,
            offscreen,
            draw,
            initially_visible,
            publish_output,
            ..
        } = self;
        let own_id = object.get("id").and_then(Value::as_u64);
        let (width, height) = (scene.width, scene.height);
        let color_blend_mode = color_blend_mode(object, props, name)?;
        // A planar perspective layer projects exactly like the orthographic
        // one and takes its path (decision `scene/perspective-planar-as-ortho`).
        let perspective = boolean(object.get("perspective"), false, props, name)?;
        if perspective {
            planar_perspective(object, [width, height], props, name)?;
        }
        let model = assets.json(model_name)?;
        if !offscreen && zero_area_solid(object, &model, props, name)? {
            // A script holder: nothing to draw, scripts still see the layer.
            warn_static_image_animations(self.authored, name, "image has no drawn area");
            skipped_layers.insert(object_index, "layer has no drawn area");
            return Ok(());
        }
        let material_name = text(&model, "material", model_name)?;
        let instance = input::image_instance(object, name)?;
        let (material, stamp) = imports::read_stamped_json(assets, material_name, options)?;
        assets.diagnose_other_property_animations(material_name, &material);
        let pass = ImagePass::new(&material, material_name, instance)?;
        // Upstream compiles a perspective layer with `SCENE_ORTHO` 0: a lit
        // shader then takes its view vector from the eye, not +Z.
        if perspective && lit_material(&pass, material_name)? {
            return Err(unsupported(material_name, "lit perspective image"));
        }
        let base_blend = input::base_material_state(pass.material, pass.pass, material_name)
            .map_err(|error| {
                if error.feature == "material_state_type" {
                    invalid(material_name, error.to_string())
                } else {
                    unsupported(material_name, error.to_string())
                }
            })?;
        let prefix = prefix_read(object, &model, &pass, props, model_name, name)?;
        let bindings = pass
            .texture_bindings(props)
            .map_err(|error| imports::binding_error(material_name, error))?;
        let mut texture_extent =
            || slot_zero_extent(assets, bindings.textures.get(&0), imports, budget, options);
        let snapshot = if let Some(prefix) = prefix {
            if offscreen {
                return Err(unsupported(
                    name,
                    "offscreen layer producer cannot read the scene prefix",
                ));
            }
            let mut read = crate::SceneSnapshotRead::new(draws.len(), [width, height]);
            read.layer_quad = prefix != PrefixRead::Frame;
            read.group = prefix == PrefixRead::Group;
            // A composition layer reads the prefix under its own transformed
            // quad; a fullscreen layer keeps the canonical whole-frame read.
            let screen = if prefix == PrefixRead::Frame {
                None
            } else {
                let size = base_extent(object, &model, props, name, &mut texture_extent)?;
                let size = [size[0] as f32, size[1] as f32];
                let scale = vector(object.get("scale"), [1.0; 3], props, name)?;
                let angles = vector(object.get("angles"), [0.0; 3], props, name)?;
                let mut origin = vector(
                    object.get("origin"),
                    [width as f32 / 2.0, height as f32 / 2.0, 0.0],
                    props,
                    name,
                )?;
                let anchor = image_alignment(object, name)?;
                origin[0] += anchor[0] * size[0] * scale[0] * 0.5;
                origin[1] += anchor[1] * size[1] * scale[1] * 0.5;
                Some(graph::composition_screen_mvp(
                    [width, height],
                    origin,
                    size,
                    scale,
                    angles[2],
                ))
            };
            Some(crate::shader::pass::BaseSnapshot { read, screen })
        } else {
            None
        };
        let fullscreen_snapshot = prefix == Some(PrefixRead::Frame);
        let parallax = if fullscreen_snapshot {
            LayerParallax::frame([width, height])
        } else {
            parallax
        };
        let mut authored_base =
            authored_base_material(&pass, bindings.has_media_thumbnail_binding(), material_name)?;
        if authored_base.is_none() {
            let shader = NativeShader::Image;
            match shader.check(
                assets,
                shader.name(),
                &pass.combos(),
                &bindings.slots(),
                options,
            )? {
                NativeMatch::Same => {}
                NativeMatch::Different(_) => {
                    authored_base = Some(AuthoredBase::Shader(shader.name()));
                }
                NativeMatch::Unverified => {
                    return Err(unsupported(shader.name(), UNVERIFIED_SHADER));
                }
            }
        }
        let color4 = if authored_base.is_some() {
            Some(authored_color4(object.get("color"), props, name)?)
        } else {
            None
        };
        let color = if let Some(color) = color4 {
            [color[0], color[1], color[2]]
        } else {
            vector(object.get("color"), [1.0; 3], props, name)?
        };
        let alpha = number(object.get("alpha"), 1.0, props, name)?;
        let object_builtins = crate::shader::pass::ObjectBuiltins {
            color4: color4.unwrap_or([color[0], color[1], color[2], 1.]),
            opacity: alpha,
        };
        let effect_plan = effect_preparations(assets, object, props, name, options)?;
        let mut authored_source = None;
        let (source, default_size, blend_mode, authored_extent, authored_sampling) =
            if let Some(reason) = &authored_base {
                let options =
                    options.ok_or_else(|| unsupported(material_name, reason.refusal()))?;
                let extent = match snapshot {
                    Some(s) if s.screen.is_none() => s.read.extent,
                    _ => base_extent(object, &model, props, name, texture_extent)?,
                };
                let frame = layer_frame(object, extent, [width, height], props, name)?;
                let base =
                    input::load_base_with_imports(assets, &stamp, &pass, &bindings, props, options)
                        .map_err(|error| unsupported(material_name, error.to_string()))?;
                let plan = imports::BindingPlan::base(stamp.path, bindings);
                let mut base = crate::shader::pass::load_base_with_scene_snapshot(
                    base,
                    options,
                    extent,
                    object_builtins,
                    budget,
                    &mut |slot, name, budget, options| {
                        plan.resolve(imports, assets, slot, name, budget, options)
                    },
                    snapshot,
                    Some(crate::shader::pass::BaseLighting {
                        scene: lighting,
                        frame,
                        scene_size: [width, height],
                    }),
                )?;
                // The alpha of a solid is g_Alpha, packed from object opacity.
                base.pass.constant_zero_alpha = object_builtins.opacity == 0.0
                    && !context.dynamic_alpha.contains(&object_index)
                    && NativeShader::Solid.check(
                        assets,
                        text(pass.pass, "shader", material_name)?,
                        &pass.combos(),
                        &BTreeMap::new(),
                        Some(options),
                    )? == NativeMatch::Same;
                if offscreen
                    && base
                        .pass
                        .textures
                        .values()
                        .any(|t| matches!(t, crate::PassTexture::SceneSnapshot(_)))
                {
                    return Err(unsupported(
                        name,
                        "offscreen layer producer cannot read the scene prefix",
                    ));
                }
                let sampling = match base.pass.textures.get(&0) {
                    Some(crate::PassTexture::SceneSnapshot(read)) => read.sampling,
                    Some(
                        asset @ (crate::PassTexture::Asset(_) | crate::PassTexture::SharedAsset(_)),
                    ) => {
                        asset
                            .asset_texture()
                            .expect("matched TEX asset")
                            .info
                            .sampling
                    }
                    Some(crate::PassTexture::Raw(source)) => source.sampling(),
                    Some(crate::PassTexture::Video(video)) => video.sampling,
                    Some(
                        crate::PassTexture::CurrentImage(_)
                        | crate::PassTexture::LocalTarget { .. }
                        | crate::PassTexture::LocalHistory { .. }
                        | crate::PassTexture::LayerOutput(_),
                    ) => {
                        return Err(invalid(
                            material_name,
                            "base material cannot consume preceding image",
                        ));
                    }
                    // A procedural base has no source flags: this is an explicit
                    // one-mip virtual target policy, not an invented source asset.
                    None => crate::TextureSampling {
                        address: crate::TextureAddress::ClampToEdge,
                        mag: crate::TextureFilter::Linear,
                        min: crate::TextureFilter::Linear,
                        mip: crate::TextureFilter::Linear,
                    },
                };
                (
                    crate::ImageSource::AuthoredBase(Box::new(base.pass)),
                    [extent[0] as f32, extent[1] as f32],
                    base.blend_mode,
                    Some(extent),
                    Some(sampling),
                )
            } else {
                // The resolved shader computes what the native image path draws.
                // Every other one shares the generic authored Base preparation.
                assets.diagnose_pass_constant_animations(material_name, &material);
                let plan = imports::BindingPlan::base(stamp.path, bindings);
                match plan.binding(0)? {
                    crate::shader::input::TextureBinding::Import { property, relative } => {
                        let image = imports.load(property, relative, assets, budget, options)?;
                        let extent = image.extent();
                        let sampling = image.sampling();
                        // Canvas dimensions describe samples, not authored quad geometry.
                        // No original TEX is read just to infer size or sampler flags.
                        let default_size = raw_quad_size(object, &model, props, name)?;
                        (
                            crate::ImageSource::Raw(image),
                            default_size,
                            base_blend,
                            Some(extent),
                            Some(sampling),
                        )
                    }
                    crate::shader::input::TextureBinding::Asset(tex_name) => {
                        let path = crate::texture::asset_path(tex_name);
                        let bytes = assets.read(&path)?;
                        if crate::texture::video::video_payload(&bytes, &path, assets.limits)?
                            .is_some()
                        {
                            // A video presents host-decoded frames like timed
                            // frames; the quad takes the TEX logical size.
                            let video = imports.materials().video(assets, &path)?;
                            let extent = video.extent();
                            let sampling = video.sampling;
                            (
                                crate::ImageSource::Video(video),
                                [extent[0] as f32, extent[1] as f32],
                                base_blend,
                                Some(extent),
                                Some(sampling),
                            )
                        } else if crate::texture::is_animated(&bytes) {
                            // A spritesheet presents timed frames exactly like an
                            // imported animated image; the quad keeps its authored size.
                            let image = crate::shader::pass::decode_animated_source(
                                assets,
                                &bytes,
                                &path,
                                budget,
                                &mut || check_preparation(options, &path),
                            )?;
                            let extent = image.extent();
                            let sampling = image.sampling();
                            let default_size = raw_quad_size(object, &model, props, name)?;
                            (
                                crate::ImageSource::Raw(image),
                                default_size,
                                base_blend,
                                Some(extent),
                                Some(sampling),
                            )
                        } else {
                            let checkpoint = || check_preparation(options, name);
                            let (source, default_size) = if options.is_some()
                                && effect_plan.contains(&EffectPreparation::Authored)
                            {
                                // Only visible effects are planned as authored.
                                // The first authored draw owns this source's copy metadata.
                                let (image, copy) = decode_layer_source(
                                    assets,
                                    &bytes,
                                    &path,
                                    budget,
                                    &checkpoint,
                                )?;
                                let size =
                                    [copy.info.logical[0] as f32, copy.info.logical[1] as f32];
                                authored_source = Some(copy);
                                (crate::ImageSource::Texture(image), size)
                            } else {
                                load_native_image_source(
                                    assets,
                                    &bytes,
                                    &path,
                                    budget,
                                    &checkpoint,
                                )?
                            };
                            let sampling =
                                authored_source.as_ref().map(|source| source.info.sampling);
                            (source, default_size, base_blend, None, sampling)
                        }
                    }
                }
            };
        let no_flags_sampling = crate::TextureSampling {
            address: crate::TextureAddress::Repeat,
            mag: crate::TextureFilter::Linear,
            min: crate::TextureFilter::Linear,
            mip: crate::TextureFilter::Linear,
        };
        // No original TEX is read solely to guess FBO flags. Imported/procedural
        // sources have the explicit NoFlags fallback for NEW local outputs;
        // their captured current/ingress policy remains unchanged.
        let local_target_sampling = match &source {
            crate::ImageSource::AuthoredBase(base) => match base.textures.get(&0) {
                Some(
                    asset @ (crate::PassTexture::Asset(_) | crate::PassTexture::SharedAsset(_)),
                ) => {
                    asset
                        .asset_texture()
                        .expect("matched TEX asset")
                        .info
                        .sampling
                }
                // The binding carries the TEX flags already read.
                Some(crate::PassTexture::Video(video)) => video.sampling,
                _ => no_flags_sampling,
            },
            crate::ImageSource::TextureWithInfo { copy, .. } => copy.info.sampling,
            crate::ImageSource::Texture(_) => authored_source
                .as_ref()
                .map_or(no_flags_sampling, |source| source.info.sampling),
            crate::ImageSource::Video(video) => video.sampling,
            crate::ImageSource::Raw(_) => no_flags_sampling,
        };
        let mut origin = vector(
            object.get("origin"),
            [width as f32 / 2.0, height as f32 / 2.0, 0.0],
            props,
            name,
        )?;
        let size = vector(object.get("size"), default_size, props, name)?;
        let scale = vector(object.get("scale"), [1.0; 3], props, name)?;
        let angles = vector(object.get("angles"), [0.0; 3], props, name)?;
        if angles[0] != 0.0 || angles[1] != 0.0 {
            return Err(unsupported(name, "3D image rotation"));
        }
        if size.iter().any(|n| *n <= 0.0 || *n > 32_768.0) {
            return Err(invalid(name, "image size outside limits"));
        }
        // Alignment shifts the geometry center before rotation about that center.
        // Keep SceneImage centered so every renderer consumes the same resolved transform.
        let anchor = image_alignment(object, name)?;
        let authored_origin = origin;
        origin[0] += anchor[0] * size[0] * scale[0] * 0.5;
        origin[1] += anchor[1] * size[1] * scale[1] * 0.5;
        let effects = load_effect_chain(
            assets,
            props,
            name,
            options,
            layer_outputs,
            imports,
            budget,
            &mut scene.property_modules,
            routes,
            EffectChain {
                object,
                object_index,
                own_id,
                image_index: scene.images.len(),
                size,
                base_builtins: match &source {
                    crate::ImageSource::Texture(_)
                    | crate::ImageSource::TextureWithInfo { .. }
                    | crate::ImageSource::Raw(_)
                    | crate::ImageSource::Video(_) => None,
                    crate::ImageSource::AuthoredBase(_) => Some(object_builtins),
                },
                local_target_sampling,
                authored_source,
                authored_extent,
                authored_sampling,
                effect_plan,
                direct_draw: None,
                copy_background: false,
            },
        )?;
        let (origin, size, scale, angles) = if fullscreen_snapshot {
            if scale != [1.0, 1.0, 1.0] || angles != [0.0, 0.0, 0.0] {
                return Err(unsupported(name, "transformed fullscreen scene snapshot"));
            }
            (
                [width as f32 * 0.5, height as f32 * 0.5, 0.0],
                [width as f32, height as f32],
                scale,
                angles,
            )
        } else {
            (origin, size, scale, angles)
        };
        let puppet = puppet_models.load(
            assets,
            &puppet::ImageObject {
                object,
                model: &model,
                model_name,
                props,
                name,
                composition: snapshot.is_some(),
            },
            budget,
        )?;
        // Puppet vertices are not established to stay in the z = 0 plane.
        if perspective && puppet.is_some() {
            return Err(unsupported(name, "perspective puppet image"));
        }
        let image_index = scene.images.len();
        let animation_object = self.authored;
        let snapshot_read = matches!(&source, crate::ImageSource::AuthoredBase(pass)
            if pass.textures.values().any(|texture| matches!(texture, crate::PassTexture::SceneSnapshot(_))));
        let animation_limits = if offscreen && initially_visible {
            Some("offscreen image")
        } else if self.linked {
            Some("image in a parent hierarchy")
        } else if snapshot_read || self.group_member {
            Some("scene snapshot or composition group")
        } else {
            None
        };
        let animations = if let Some(reason) = animation_limits {
            warn_static_image_animations(animation_object, name, reason);
            None
        } else {
            image_property_animations(
                animation_object,
                name,
                &ImageAnimationInputs {
                    anchor,
                    authored_origin,
                    scale,
                    angles,
                    color,
                    alpha,
                    perspective,
                    authored_effect_color: authored_base.is_some()
                        && effects
                            .iter()
                            .any(|effect| matches!(effect, ImageEffect::AuthoredPass(_))),
                },
            )
        };
        if draw {
            draws.push((object_index, crate::SceneDraw::Image(image_index)));
        }
        if prefix == Some(PrefixRead::Group) {
            group_images.insert(object_index, image_index);
        }
        if let Some(bindings) = image_binding {
            *bindings = Some(ScriptImage {
                index: image_index,
                fullscreen_snapshot,
                text: None,
            });
        }
        scene.images.push(SceneImage {
            source,
            initially_visible,
            origin,
            pivot: parallax.pivot,
            parallax_depth: parallax.depth,
            perspective,
            size,
            scale,
            angles,
            color: [color[0], color[1], color[2], alpha],
            blend_mode,
            color_blend_mode,
            effects,
            puppet,
            mesh: None,
        });
        if let Some(animations) = animations {
            // Bind in image insertion order before composition draws are reordered.
            scene.property_animations.push(ImageAnimations {
                image: image_index,
                animations,
            });
        }
        if publish_output && let Some(id) = own_id {
            layer_outputs.insert(
                id,
                graph::output_read(
                    &scene.images[image_index],
                    image_index,
                    local_target_sampling,
                ),
            );
        }
        Ok(())
    }

    fn load_shape(
        self,
        context: &ImageLoadContext<'_>,
        state: &mut ImageLoad<'_, '_>,
    ) -> Result<(), ContentError> {
        let ImageLoadContext {
            assets,
            props,
            name,
            options,
            ..
        } = *context;
        let ImageLoad {
            scene,
            budget,
            imports,
            draws,
            layer_outputs,
            routes,
            image_bindings,
            ..
        } = state;
        let Self {
            object_index,
            object,
            parallax,
            draw,
            initially_visible,
            publish_output,
            ..
        } = self;
        let own_id = object.get("id").and_then(Value::as_u64);
        let image_binding = image_bindings
            .as_deref_mut()
            .map(|bindings| &mut bindings[object_index]);
        // Live binding needs a valid anchor, so check it before publishing the shape.
        if image_binding.is_some() {
            image_alignment(object, name)?;
        }
        let (width, height) = (scene.width, scene.height);
        let (mut image, direct_draw) =
            shape::load(assets, object, props, name, [width, height], budget)?;
        image.initially_visible = initially_visible;
        let options =
            options.ok_or_else(|| unsupported(name, "shape quad requires authored effects"))?;
        image.parallax_depth = parallax.depth;
        image.pivot = parallax.pivot;
        let image_index = scene.images.len();
        image.effects = load_effect_chain(
            assets,
            props,
            name,
            Some(options),
            layer_outputs,
            imports,
            budget,
            &mut scene.property_modules,
            routes,
            EffectChain {
                object,
                object_index,
                own_id,
                image_index,
                size: image.size,
                base_builtins: None,
                local_target_sampling: shape::TARGET_SAMPLING,
                authored_source: None,
                authored_extent: Some(image.source.extent()),
                authored_sampling: Some(shape::SOURCE_SAMPLING),
                effect_plan: vec![
                    EffectPreparation::Authored;
                    array(object, "effects", name)?.len()
                ],
                direct_draw: Some(&direct_draw),
                copy_background: false,
            },
        )?;
        if draw {
            draws.push((object_index, crate::SceneDraw::Image(image_index)));
        }
        if let Some(bindings) = image_binding {
            *bindings = Some(ScriptImage {
                index: image_index,
                fullscreen_snapshot: false,
                text: None,
            });
        }
        if publish_output && let Some(id) = own_id {
            layer_outputs.insert(
                id,
                graph::output_read(&image, image_index, shape::TARGET_SAMPLING),
            );
        }
        scene.images.push(image);
        Ok(())
    }
}

pub(crate) fn is_timeline_image(object: &Value) -> bool {
    !shape::is_object(object) && object.get("image").and_then(Value::as_str).is_some()
}

fn diagnose_scene_animations(
    data: &Value,
    asset: &str,
    include_object: impl Fn(usize, &Value) -> bool,
) {
    let Some(fields) = data.as_object() else {
        return;
    };
    for (key, value) in fields {
        if key != "objects" {
            property_animation::warn_unsupported(value, &mut key.clone(), asset);
            continue;
        }
        for (index, object) in value.as_array().into_iter().flatten().enumerate() {
            if include_object(index, object) {
                diagnose_object_animations(object, asset);
            }
        }
    }
}

fn diagnose_object_animations(object: &Value, asset: &str) {
    let asset = property_animation::object_asset(object, asset);
    let supported = is_timeline_image(object);
    for (key, value) in object.as_object().into_iter().flatten() {
        // Image overrides and their animations are handled during layer preparation.
        if supported
            && (key == "instance"
                || ImageProperty::ALL
                    .iter()
                    .any(|property| property.name() == key.as_str()))
        {
            continue;
        }
        if key == "visible" && value.get("animation").is_some() {
            property_animation::warn_unsupported_path(&asset, key);
        } else {
            property_animation::warn_unsupported_except(value, &mut key.clone(), &asset, &|path| {
                path.strip_prefix("effects[")
                    .and_then(|path| path.split_once("]."))
                    .is_some_and(|(index, pass)| {
                        index.parse::<usize>().is_ok()
                            && crate::assets::pass_constants_index(pass).is_some()
                    })
            });
        }
    }
}

// Authored passes diagnose their constants during preparation. Hidden and
// native effects report static fallback, including when a native loader fails.
struct EffectAnimationDiagnostics<'a> {
    objects: &'a [Value],
    asset: &'a str,
    routes: std::collections::BTreeMap<(usize, usize), EffectAnimationRoute>,
    skipped_layers: std::collections::BTreeMap<usize, &'static str>,
    failed_hidden: BTreeSet<usize>,
}

#[derive(Clone, Copy)]
enum EffectAnimationRoute {
    Authored,
    Disabled,
    ConditionFalse,
    Native,
    NativeAudioPulse,
}

impl Drop for EffectAnimationDiagnostics<'_> {
    fn drop(&mut self) {
        for (object_index, object) in self.objects.iter().enumerate() {
            if self.failed_hidden.contains(&object_index) {
                continue;
            }
            for (effect_index, effect) in object["effects"]
                .as_array()
                .into_iter()
                .flatten()
                .enumerate()
            {
                let route = self.routes.get(&(object_index, effect_index)).copied();
                if matches!(route, Some(EffectAnimationRoute::Authored)) {
                    continue;
                }
                for (pass_index, pass) in effect["passes"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .enumerate()
                {
                    if let Some(constants) = pass["constantshadervalues"].as_object() {
                        let asset = property_animation::object_asset(object, self.asset);
                        for (key, value) in constants {
                            if !value.is_object() && !value.is_array() {
                                continue;
                            }
                            let mut path = format!(
                                "effects[{effect_index}].passes[{pass_index}].constantshadervalues.{key}"
                            );
                            if value.get("animation").is_none() {
                                property_animation::warn_unsupported(value, &mut path, &asset);
                                continue;
                            }
                            let reason =
                                match route {
                                    Some(EffectAnimationRoute::ConditionFalse) => {
                                        "effect visibility condition is false"
                                    }
                                    Some(EffectAnimationRoute::Disabled) => "effect is disabled",
                                    Some(EffectAnimationRoute::NativeAudioPulse)
                                        if matches!(key.as_str(), "amount" | "noiseamount") =>
                                    {
                                        "Pulse reads this constant only when AUDIOPROCESSING is 0"
                                    }
                                    Some(
                                        EffectAnimationRoute::Native
                                        | EffectAnimationRoute::NativeAudioPulse,
                                    ) => "native effect uses static parameters",
                                    _ => self.skipped_layers.get(&object_index).copied().unwrap_or(
                                        "layer or effect was skipped before preparation",
                                    ),
                                };
                            crate::warning::warn(
                                &asset,
                                format!("{path}: {reason}; keyframe animation ignored"),
                            );
                        }
                    }
                }
            }
        }
    }
}

const MAX_BINDING_DEPTH: usize = 8;

/// Checks authored alpha and its nested `value` fallbacks before scripts or
/// timeline normalization. A chain beyond the binding depth limit is treated
/// as dynamic.
pub(crate) fn object_alpha_is_dynamic(object: &Value) -> bool {
    let mut alpha = object.get("alpha");
    for _ in 0..MAX_BINDING_DEPTH {
        let Some(Value::Object(wrapper)) = alpha else {
            return false;
        };
        if ["user", "script", "animation"]
            .iter()
            .any(|key| wrapper.get(*key).is_some_and(|value| !value.is_null()))
        {
            return true;
        }
        alpha = wrapper.get("value");
    }
    alpha.is_some_and(Value::is_object)
}

/// Removes script markers from animated image properties before resolving their values.
pub(crate) fn strip_unexecuted_property_scripts(object: &mut Value, fallback_asset: &str) {
    if !is_timeline_image(object) {
        return;
    }
    let asset = property_animation::object_asset(object, fallback_asset);
    for property in ImageProperty::ALL {
        let key = property.name();
        if let Some(wrapper) = object.get_mut(key).and_then(Value::as_object_mut)
            && wrapper.contains_key("animation")
            && wrapper.get("script").is_some_and(Value::is_string)
        {
            property_animation::discard_script_animation(wrapper, &asset, key);
            wrapper.remove("script");
        }
    }
}

fn warn_static_image_animations(object: &Value, fallback_asset: &str, reason: &str) {
    if !is_timeline_image(object) {
        return;
    }
    let asset = property_animation::object_asset(object, fallback_asset);
    for property in ImageProperty::ALL {
        let key = property.name();
        if object
            .get(key)
            .and_then(|value| value.get("animation"))
            .is_some()
        {
            property_animation::warn_unsupported_path(&asset, &format!("{key} on {reason}"));
        }
    }
}

struct ImageAnimationInputs {
    anchor: [f32; 2],
    authored_origin: [f32; 3],
    scale: [f32; 3],
    angles: [f32; 3],
    color: [f32; 3],
    alpha: f32,
    perspective: bool,
    authored_effect_color: bool,
}

fn image_property_animations(
    object: &Value,
    fallback_asset: &str,
    input: &ImageAnimationInputs,
) -> Option<ImagePropertyAnimations> {
    let asset = property_animation::object_asset(object, fallback_asset);
    let mut properties = Vec::new();
    for property in ImageProperty::ALL {
        let key = property.name();
        let Some(animation) = object.get(key).and_then(|value| value.get("animation")) else {
            continue;
        };
        let base: &[f32] = match property {
            ImageProperty::Alpha | ImageProperty::Color if input.authored_effect_color => {
                property_animation::warn_unsupported_path(
                    &asset,
                    &format!("{key} through an authored base and authored effects"),
                );
                continue;
            }
            ImageProperty::Origin | ImageProperty::Scale | ImageProperty::Angles
                if input.perspective =>
            {
                property_animation::warn_unsupported_path(
                    &asset,
                    &format!("{key} on a perspective image"),
                );
                continue;
            }
            ImageProperty::Alpha => std::slice::from_ref(&input.alpha),
            ImageProperty::Color => &input.color,
            ImageProperty::Origin => &input.authored_origin,
            ImageProperty::Scale => &input.scale,
            ImageProperty::Angles => &input.angles,
        };
        properties.extend(ImagePropertyAnimation::from_json(
            property, animation, base, &asset,
        ));
    }
    (!properties.is_empty()).then_some(ImagePropertyAnimations {
        asset,
        anchor: input.anchor,
        properties,
    })
}

/// Admits a `perspective` image whose quad lies in the z = 0 plane.
///
/// Upstream draws such a layer with a perspective camera at `(w/2, h/2, 1000)`
/// whose vertical field of view is `2·atan(h / 2000)` and whose aspect is the
/// orthographic camera's: on z = 0 both cameras map scene pixels to the same
/// clip coordinates, and a parallax shift is a z = 0 translation, so the
/// orthographic path draws the same frame (decision `scene/perspective-planar-as-ortho`).
/// World depth and an X/Y tilt leave the plane. Camera shake offsets only the
/// orthographic camera, so admitted layers keep their perspective flag for rendering.
///
/// # Errors
/// Unreadable placement, or a layer outside the planar case.
fn planar_perspective(
    object: &Value,
    scene: [u32; 2],
    props: &Value,
    asset: &str,
) -> Result<(), ContentError> {
    let origin = vector(
        object.get("origin"),
        [scene[0] as f32 / 2.0, scene[1] as f32 / 2.0, 0.0],
        props,
        asset,
    )?;
    if origin[2] != 0.0 {
        return Err(unsupported(asset, "perspective image with depth"));
    }
    let angles = vector(object.get("angles"), [0.0; 3], props, asset)?;
    if angles[0] != 0.0 || angles[1] != 0.0 {
        return Err(unsupported(asset, "perspective image with 3D rotation"));
    }
    Ok(())
}

fn reads_scene_prefix(
    model: &Value,
    pass: &ImagePass<'_>,
    props: &Value,
    model_name: &str,
) -> Result<bool, ContentError> {
    // User textures can replace a render target with an import.
    if pass.literal_texture(0) != Some("_rt_FullFrameBuffer") {
        return Ok(false);
    }
    // The group scan also visits hidden layers. Keep their authored topology
    // when bindings are malformed and let layer preparation report the error.
    let bindings = crate::warning::with_speculative(|| pass.texture_bindings(props));
    let reads_frame = bindings.map_or(true, |bindings| {
        matches!(
            bindings.textures.get(&0),
            Some(input::TextureBinding::Asset(name)) if name == "_rt_FullFrameBuffer"
        )
    });
    Ok(reads_frame && boolean(model.get("passthrough"), false, props, model_name)?)
}

/// Why an image material needs authored preparation.
enum AuthoredBase<'a> {
    Shader(&'a str),
    /// `genericimage2` with `LIGHTING` or `REFLECTION` enabled.
    Lit,
    /// The native image path has no shader uniform slots for instance constants.
    InstanceConstants,
    MediaTexture,
}

impl AuthoredBase<'_> {
    fn refusal(&self) -> String {
        match self {
            Self::Shader(name) => {
                format!("image shader \"{name}\" requires authored material preparation")
            }
            Self::Lit => {
                "lit image material (LIGHTING or REFLECTION) requires authored material preparation"
                    .to_owned()
            }
            Self::InstanceConstants => {
                "image instance constants require authored material preparation".to_owned()
            }
            Self::MediaTexture => "media texture requires authored material preparation".to_owned(),
        }
    }
}

fn authored_base_material<'a>(
    pass: &ImagePass<'a>,
    media_base: bool,
    material: &str,
) -> Result<Option<AuthoredBase<'a>>, ContentError> {
    let shader = text(pass.pass, "shader", material)?;
    let reason = if shader != "genericimage2" {
        AuthoredBase::Shader(shader)
    } else if lit_material(pass, material)? {
        AuthoredBase::Lit
    } else if pass.has_instance_constants() {
        AuthoredBase::InstanceConstants
    } else if media_base {
        AuthoredBase::MediaTexture
    } else {
        return Ok(None);
    };
    Ok(Some(reason))
}

/// True when the material pass enables `LIGHTING` or `REFLECTION`.
fn lit_material(pass: &ImagePass<'_>, asset: &str) -> Result<bool, ContentError> {
    if pass
        .pass
        .get("combos")
        .is_some_and(|combos| !combos.is_object())
    {
        return Err(invalid(asset, "material combos must be an object"));
    }
    let combos = pass.combos();
    Ok(["LIGHTING", "REFLECTION"].iter().any(|name| {
        combos
            .get(*name)
            .and_then(|value| value.as_i64())
            .is_some_and(|value| value != 0)
    }))
}

/// Placement of an image layer as the loader resolves it below (alignment
/// applied to the centre), for the lit base's model and view matrices.
fn layer_frame(
    object: &Value,
    extent: [u32; 2],
    scene: [u32; 2],
    props: &Value,
    asset: &str,
) -> Result<crate::LayerFrame, ContentError> {
    let size = vector(
        object.get("size"),
        [extent[0] as f32, extent[1] as f32],
        props,
        asset,
    )?;
    let scale = vector(object.get("scale"), [1.0; 3], props, asset)?;
    let angles = vector(object.get("angles"), [0.0; 3], props, asset)?;
    let mut origin = vector(
        object.get("origin"),
        [scene[0] as f32 / 2.0, scene[1] as f32 / 2.0, 0.0],
        props,
        asset,
    )?;
    let anchor = image_alignment(object, asset)?;
    origin[0] += anchor[0] * size[0] * scale[0] * 0.5;
    origin[1] += anchor[1] * size[1] * scale[1] * 0.5;
    Ok(crate::LayerFrame {
        origin,
        size,
        scale,
        angle: angles[2],
        extent,
    })
}

/// Per-layer inputs of the ordered effect chain shared by image, text and shape layers.
struct EffectChain<'a> {
    object: &'a Value,
    object_index: usize,
    own_id: Option<u64>,
    /// Index this layer receives in `Scene::images`.
    image_index: usize,
    /// Authored quad size; the first authored pass checks it against the source copy.
    size: [f32; 2],
    /// Object builtins of an authored base source; decoded and raw sources have none.
    base_builtins: Option<crate::shader::pass::ObjectBuiltins>,
    local_target_sampling: crate::TextureSampling,
    /// Initial source metadata consumed by the first authored pass.
    authored_source: Option<crate::SourceCopy>,
    authored_extent: Option<[u32; 2]>,
    authored_sampling: Option<crate::TextureSampling>,
    effect_plan: Vec<EffectPreparation>,
    direct_draw: Option<&'a shape::DirectDraw>,
    /// Start the chain from the scene behind the layer.
    copy_background: bool,
}

/// Loads one layer's ordered effects: native effects and authored local pass graphs.
#[allow(clippy::too_many_arguments)]
fn load_effect_chain(
    assets: &Assets,
    props: &Value,
    name: &str,
    options: Option<&crate::SceneLoadOptions<'_>>,
    layer_outputs: &std::collections::BTreeMap<u64, crate::LayerOutputRead>,
    imports: &mut imports::TextureImports<'_>,
    budget: &mut usize,
    property_modules: &mut Vec<crate::PropertyModule>,
    animation_routes: &mut std::collections::BTreeMap<(usize, usize), EffectAnimationRoute>,
    chain: EffectChain<'_>,
) -> Result<Vec<ImageEffect>, ContentError> {
    let EffectChain {
        mut authored_source,
        mut authored_extent,
        mut authored_sampling,
        ..
    } = chain;
    // The layer's logical allocation size is independent of the current
    // result: a targeted-only effect may leave a smaller input for the next.
    let mut authored_layer_extent = chain
        .direct_draw
        .map(|shape| shape.extent)
        .or(authored_extent);
    let mut local_chain = false;
    let mut current_anisotropy = 1;
    // Seeded first: script and property bindings record positions in the chain.
    let mut effects: Vec<_> = chain
        .copy_background
        .then_some(ImageEffect::CopyBackground)
        .into_iter()
        .collect();
    if let Some(values) = chain.object.get("effects") {
        let values = values
            .as_array()
            .ok_or_else(|| invalid(name, "effects must be an array"))?;
        if values.len() > 32 {
            return Err(invalid(name, "more than 32 effects"));
        }
        for (effect_index, effect) in values.iter().enumerate() {
            check_preparation(options, name)?;
            let direct_draw = chain.direct_draw.filter(|_| effect_index == 0);
            let effect = direct_draw.map_or(effect, |shape| &shape.first_effect);
            let normalized = graph::without_own_slot_zero(effect, chain.own_id);
            let effect = normalized.as_ref().unwrap_or(effect);
            let file = text(effect, "file", name)?;
            let identity = (chain.object_index, effect_index);
            let route = chain.effect_plan.get(effect_index);
            let native_tint =
                file == "effects/tint/effect.json" && route != Some(&EffectPreparation::Authored);
            // Native Tint retains a disabled instance for its script/live binding.
            if !native_tint && !boolean(effect.get("visible"), true, props, name)? {
                let conditional = effect["visible"]
                    .get("user")
                    .and_then(|user| condition_met(user, props))
                    == Some(false);
                animation_routes.insert(
                    identity,
                    if conditional {
                        EffectAnimationRoute::ConditionFalse
                    } else {
                        EffectAnimationRoute::Disabled
                    },
                );
                continue;
            }
            let animation_route = match file {
                "effects/godrays/effect.json" if route == Some(&EffectPreparation::Native) => {
                    effects.push(ImageEffect::Godrays(godrays(
                        assets, effect, props, budget,
                    )?));
                    EffectAnimationRoute::Native
                }
                "effects/tint/effect.json" if native_tint => {
                    let (mut tint, source) =
                        tint_native::load(assets, effect, props, imports, budget, options)?;
                    if let Some(source) = source {
                        if !property_modules.is_empty() {
                            return Err(unsupported(name, "more than one property module"));
                        }
                        let module = crate::PropertyModule::tint_color(
                            crate::PropertyIdentity {
                                object_index: chain.object_index as u64,
                                effect_index: effect_index as u64,
                                pass_index: 0,
                            },
                            crate::Vec3Target::TintColor {
                                image: chain.image_index,
                                effect: effects.len(),
                            },
                            source,
                            tint.color,
                        )?;
                        tint.slot = Some(module.slot);
                        property_modules.push(module);
                    }
                    effects.push(ImageEffect::Tint(tint));
                    EffectAnimationRoute::Native
                }
                "effects/pulse/effect.json" if route == Some(&EffectPreparation::Native) => {
                    effects.push(ImageEffect::AudioPulse(audio_pulse(
                        assets, effect, props, budget,
                    )?));
                    EffectAnimationRoute::NativeAudioPulse
                }
                "effects/waterripple/effect.json" if route == Some(&EffectPreparation::Native) => {
                    effects.push(ImageEffect::WaterRipple(water_ripple(
                        assets, effect, props, budget,
                    )?));
                    EffectAnimationRoute::Native
                }
                _ => {
                    let options = options.ok_or_else(|| unsupported(file, "image effect"))?;
                    let explicit_pulse = pulse_legacy::authored_instance(assets, effect, props)?;
                    let effect = explicit_pulse.as_ref().unwrap_or(effect);
                    // The first authored pass carries initial source metadata even
                    // when native effects precede it. Renderer preparation hoists
                    // that one normalization before all ordered effects; this pass
                    // always consumes the immediately preceding logical target.
                    let source_copy = authored_source.take();
                    let extent = if let Some(copy) = &source_copy {
                        if chain.size != [copy.info.logical[0] as f32, copy.info.logical[1] as f32]
                        {
                            return Err(unsupported(
                                file,
                                "authored pass quad size differs from logical texture extent",
                            ));
                        }
                        copy.info.logical
                    } else {
                        authored_extent
                            .ok_or_else(|| invalid(file, "missing authored source extent"))?
                    };
                    let layer_extent = *authored_layer_extent.get_or_insert(extent);
                    let mut plans = std::collections::BTreeMap::new();
                    animation_routes.insert(identity, EffectAnimationRoute::Authored);
                    let prepared = crate::shader::pass::load_graph_with_texture_resolver(
                        assets,
                        effect,
                        props,
                        options,
                        extent,
                        layer_extent,
                        authored_sampling
                            .ok_or_else(|| invalid(file, "missing source sampler policy"))?,
                        chain.local_target_sampling,
                        current_anisotropy,
                        // A separate ingress extent is available in the local
                        // pass context used for the first DIRECTDRAW effect.
                        local_chain || direct_draw.is_some(),
                        local_chain,
                        source_copy,
                        chain.base_builtins,
                        effect_index as u32,
                        budget,
                        &mut |draw, slot, name, budget, options| {
                            if let Some(read) =
                                graph::resolve_output(name, chain.own_id, layer_outputs, file)
                            {
                                return read;
                            }
                            if let std::collections::btree_map::Entry::Vacant(entry) =
                                plans.entry(draw)
                            {
                                entry.insert(imports::BindingPlan::effect_pass(
                                    assets, effect, props, options, draw,
                                )?);
                            }
                            plans[&draw].resolve(imports, assets, slot, name, budget, options)
                        },
                    )?;
                    if prepared
                        .iter()
                        .any(|effect| matches!(effect, ImageEffect::LocalCopy(_)))
                        && chain
                            .object
                            .get("visible")
                            .is_some_and(|value| !value.is_boolean())
                    {
                        return Err(unsupported(
                            file,
                            "history requires static object visibility",
                        ));
                    }
                    if prepared.iter().any(|pass| {
                        matches!(pass, ImageEffect::AuthoredPass(pass) if matches!(pass.context, crate::PassContext::LocalEffect(_)))
                    }) {
                        local_chain |= direct_draw.is_none_or(|shape| shape.has_local_graph);
                        authored_sampling = Some(chain.local_target_sampling);
                        current_anisotropy = crate::shader::pass::target_anisotropy(
                            chain.local_target_sampling,
                            file,
                        )?;
                    }
                    authored_extent = Some(
                        prepared
                            .iter()
                            .rev()
                            .find_map(|effect| match effect {
                                ImageEffect::AuthoredPass(pass) => Some(pass.output_extent),
                                _ => None,
                            })
                            .ok_or_else(|| invalid(file, "empty prepared local effect"))?,
                    );
                    effects.extend(prepared);
                    continue;
                }
            };
            animation_routes.insert(identity, animation_route);
        }
    }
    if matches!(effects[..], [ImageEffect::CopyBackground]) {
        // Without an effect the plain composite gives the same picture.
        effects.clear();
    }
    Ok(effects)
}

pub(crate) fn check_preparation(
    options: Option<&crate::SceneLoadOptions<'_>>,
    asset: &str,
) -> Result<(), ContentError> {
    if let Some(options) = options {
        if (options.cancel)() {
            return Err(invalid(asset, "scene preparation cancelled"));
        }
        if std::time::Instant::now() >= options.deadline {
            return Err(invalid(asset, "scene preparation deadline"));
        }
    }
    Ok(())
}

// Resolve once per image, before source-copy planning. Ordered loading consumes
// this same plan; a native execution error is never caught as an authored retry.
fn effect_preparations(
    assets: &Assets,
    object: &Value,
    props: &Value,
    asset: &str,
    options: Option<&crate::SceneLoadOptions<'_>>,
) -> Result<Vec<EffectPreparation>, ContentError> {
    let Some(effects) = object.get("effects") else {
        return Ok(Vec::new());
    };
    let effects = effects
        .as_array()
        .ok_or_else(|| invalid(asset, "effects must be an array"))?;
    if effects.len() > 32 {
        return Err(invalid(asset, "more than 32 effects"));
    }
    let mut plan = Vec::with_capacity(effects.len());
    for effect in effects {
        let file = text(effect, "file", asset)?;
        let visible = boolean(effect.get("visible"), true, props, asset)?;
        let mut route = if !visible {
            EffectPreparation::Native
        } else if options.is_some()
            && pulse_legacy::authored_instance(assets, effect, props)?.is_some()
        {
            EffectPreparation::Authored
        } else if file == "effects/pulse/effect.json"
            && let Some(options) = options
            && !native_pulse_sources(assets, effect, options)?
        {
            // Every pulse outside the closed native closures (non-audio, other
            // shader versions, other blend modes) compiles its supplied source.
            EffectPreparation::Authored
        } else if file == "effects/godrays/effect.json"
            && let Some(options) = options
            && !native_godrays_sources(assets, options)?
        {
            EffectPreparation::Authored
        } else if file == "effects/waterripple/effect.json"
            && let Some(options) = options
            && !native_effect_stages(assets, options, WATER_RIPPLE_NATIVE_STAGES)?
        {
            EffectPreparation::Authored
        } else if file == "effects/tint/effect.json"
            && let Some(options) = options
            && !tint_native::native_sources(assets, options)?
        {
            EffectPreparation::Authored
        } else {
            effect_preparation(effect, props, asset)?
        };
        if visible
            && route == EffectPreparation::Native
            && let Some(options) = options
            && native_effect_uses_media_thumbnails(assets, effect, file, options)?
        {
            route = EffectPreparation::Authored;
        }
        plan.push(route);
    }
    Ok(plan)
}

fn native_effect_uses_media_thumbnails(
    assets: &Assets,
    instance: &Value,
    file: &str,
    options: &crate::SceneLoadOptions<'_>,
) -> Result<bool, ContentError> {
    use crate::shader::input::has_media_thumbnail_binding;

    if instance
        .get("passes")
        .and_then(Value::as_array)
        .is_some_and(|passes| passes.iter().any(has_media_thumbnail_binding))
    {
        return Ok(true);
    }
    check_preparation(Some(options), file)?;
    let definition = assets.json_deferring_pass_constants(file)?;
    let draws = array(&definition, "passes", file)?;
    if draws.len() > 32 {
        return Err(unsupported(file, "more than 32 effect draws"));
    }
    for draw in draws {
        if draw.get("command").is_some() {
            continue;
        }
        let name = text(draw, "material", file)?;
        check_preparation(Some(options), name)?;
        let material = assets.json_deferring_pass_constants(name)?;
        if array(&material, "passes", name)?
            .iter()
            .any(has_media_thumbnail_binding)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Native pulse applies only to an explicit audio channel over one of the two
/// closed source closures with a blend mode that closure implements.
fn native_pulse_sources(
    assets: &Assets,
    effect: &Value,
    options: &crate::SceneLoadOptions<'_>,
) -> Result<bool, ContentError> {
    let Some([pass]) = effect
        .get("passes")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
    else {
        return Ok(false);
    };
    if !matches!(winning_instance_combo(pass, "AUDIOPROCESSING"), Some(1..=3)) {
        return Ok(false);
    }
    let blend = winning_instance_combo(pass, "BLENDMODE").unwrap_or(9);
    check_preparation(Some(options), "effects/pulse/effect.json")?;
    if pulse_legacy::closure_matches(assets)? {
        return Ok(blend == 7);
    }
    if ![0, 9, 31].contains(&blend) {
        return Ok(false);
    }
    // A missing stage is not native either: the authored path reports its own
    // material/shader resolution, with the effect's actual graph.
    let stages = PULSE_NATIVE_STAGES
        .iter()
        .map(|&(name, expected)| (format!("shaders/effects/{name}"), expected))
        .chain([(
            "shaders/common_blending.h".to_owned(),
            PULSE_NATIVE_BLENDING,
        )]);
    for (path, expected) in stages {
        let Some((source, _)) =
            assets.read_optional_with_origin_bounded(&path, crate::shader::input::STAGE_BYTES)?
        else {
            return Ok(false);
        };
        check_preparation(Some(options), &path)?;
        if fingerprint(&source) != expected {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Case-insensitive instance combo resolution with the frontend's precedence:
/// keys are uppercased in sorted order, so the greatest spelling wins.
fn winning_instance_combo(pass: &Value, name: &str) -> Option<i64> {
    pass.get("combos")
        .and_then(Value::as_object)
        .and_then(|combos| {
            combos
                .iter()
                .filter(|(key, _)| key.eq_ignore_ascii_case(name))
                .max_by(|(left, _), (right, _)| left.cmp(right))
        })
        .and_then(|(_, value)| value.as_i64())
}

fn native_godrays_sources(
    assets: &Assets,
    options: &crate::SceneLoadOptions<'_>,
) -> Result<bool, ContentError> {
    if !native_effect_stages(assets, options, GODRAYS_NATIVE_STAGES)? {
        return Ok(false);
    }
    let path = "shaders/effects/godrays_cast.frag";
    check_preparation(Some(options), path)?;
    let (source, _) = assets.read_with_origin_bounded(path, crate::shader::input::STAGE_BYTES)?;
    check_preparation(Some(options), path)?;
    Ok(GODRAYS_NATIVE_CAST.contains(&fingerprint(&source)))
}

fn native_effect_stages(
    assets: &Assets,
    options: &crate::SceneLoadOptions<'_>,
    stages: &[(&str, u64)],
) -> Result<bool, ContentError> {
    for &(name, expected) in stages {
        let path = format!("shaders/effects/{name}");
        check_preparation(Some(options), &path)?;
        let (source, _) =
            assets.read_with_origin_bounded(&path, crate::shader::input::STAGE_BYTES)?;
        check_preparation(Some(options), &path)?;
        if fingerprint(&source) != expected {
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(test)]
fn authored_requested(object: &Value, props: &Value, asset: &str) -> Result<bool, ContentError> {
    let Some(effects) = object.get("effects") else {
        return Ok(false);
    };
    let effects = effects
        .as_array()
        .ok_or_else(|| invalid(asset, "effects must be an array"))?;
    if effects.len() > 32 {
        return Err(invalid(asset, "more than 32 effects"));
    }
    for effect in effects {
        // Disabled effects still require a valid file identity, as before.
        text(effect, "file", asset)?;
        if boolean(effect.get("visible"), true, props, asset)?
            && effect_preparation(effect, props, asset)? == EffectPreparation::Authored
        {
            return Ok(true);
        }
    }
    Ok(false)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EffectPreparation {
    Native,
    Authored,
}

// Parameter-only baseline. The cached effect plan adds bounded source admission
// for godrays before either logical source-copy planning or ordered loading.
fn effect_preparation(
    effect: &Value,
    props: &Value,
    asset: &str,
) -> Result<EffectPreparation, ContentError> {
    match text(effect, "file", asset)? {
        "effects/pulse/effect.json" => {
            if !boolean(effect.get("visible"), true, props, asset)? {
                return Ok(EffectPreparation::Native);
            }
            let passes = array(effect, "passes", asset)?;
            let [pass] = passes else {
                return Ok(EffectPreparation::Native);
            };
            // input::combos collects into a BTreeMap; frontend::prepare visits each
            // sorted map and uppercases keys, with instance overrides last.
            // An explicit winning zero therefore overrides material/metadata
            // defaults without reading a shader or assuming an absent default.
            let audio = winning_instance_combo(pass, "AUDIOPROCESSING");
            Ok(if audio == Some(0) {
                EffectPreparation::Authored
            } else {
                EffectPreparation::Native
            })
        }
        "effects/godrays/effect.json"
        | "effects/tint/effect.json"
        | "effects/waterripple/effect.json" => Ok(EffectPreparation::Native),
        _ => Ok(EffectPreparation::Authored),
    }
}

pub(crate) fn image_alignment(object: &Value, asset: &str) -> Result<[f32; 2], ContentError> {
    let Some(value) = object
        .get("horizontalalign")
        .or_else(|| object.get("alignment"))
    else {
        return Ok([0.0; 2]);
    };
    let alignment = value
        .as_str()
        .ok_or_else(|| invalid(asset, "image alignment must be a string"))?;
    // Accept the finite set of anchor names, not arbitrary substring matches.
    match alignment {
        "center" => Ok([0.0, 0.0]),
        "left" => Ok([1.0, 0.0]),
        "right" => Ok([-1.0, 0.0]),
        "top" => Ok([0.0, -1.0]),
        "bottom" => Ok([0.0, 1.0]),
        "topleft" | "top left" => Ok([1.0, -1.0]),
        "topright" | "top right" => Ok([-1.0, -1.0]),
        "bottomleft" | "bottom left" => Ok([1.0, 1.0]),
        "bottomright" | "bottom right" => Ok([-1.0, 1.0]),
        _ => Err(unsupported(asset, format!("image alignment {alignment}"))),
    }
}

fn load_native_image_source(
    assets: &Assets,
    bytes: &[u8],
    path: &str,
    budget: &mut usize,
    checkpoint: crate::texture::Checkpoint<'_>,
) -> Result<(crate::ImageSource, [f32; 2]), ContentError> {
    let mut limits = assets.limits;
    limits.decoded_bytes = limits
        .decoded_bytes
        .min(limits.scene_decoded_bytes.saturating_sub(*budget));
    let texture = crate::texture::decode_texture_source(bytes, path, limits, Some(checkpoint))
        .map_err(|error| error.with_scene_budget_context(*budget, assets.limits))?;
    let image = texture
        .mips
        .into_iter()
        .next()
        .ok_or_else(|| invalid(path, "missing decoded mip zero"))?;
    let charged = budget
        .checked_add(image.bytes.len())
        .filter(|total| *total <= limits.scene_decoded_bytes)
        .ok_or_else(|| invalid(path, "scene image budget exceeded"))?;
    let size = [
        texture.info.logical[0] as f32,
        texture.info.logical[1] as f32,
    ];
    let source =
        if texture.texels.is_block_compressed() || texture.info.logical != texture.info.storage {
            crate::ImageSource::TextureWithInfo {
                image,
                copy: crate::SourceCopy {
                    info: texture.info,
                    texels: texture.texels,
                    additional_mips: Vec::new(),
                },
            }
        } else {
            crate::ImageSource::Texture(image.into_rgba(texture.texels, path)?)
        };
    *budget = charged;
    Ok((source, size))
}

/// Decodes an authored-chain layer source (mip zero only, decision `scene/image-source-mip0-only`) and
/// charges the retained level to the scene budget.
fn decode_layer_source(
    assets: &Assets,
    bytes: &[u8],
    path: &str,
    budget: &mut usize,
    checkpoint: crate::texture::Checkpoint<'_>,
) -> Result<(DecodedImage, crate::SourceCopy), ContentError> {
    let mut limits = assets.limits;
    limits.decoded_bytes = limits
        .decoded_bytes
        .min(limits.scene_decoded_bytes.saturating_sub(*budget));
    let mut texture =
        crate::texture::decode_layer_source_page(bytes, path, limits, Some(checkpoint))
            .map_err(|error| error.with_scene_budget_context(*budget, assets.limits))?;
    let total = texture.mips.iter().try_fold(*budget, |n, mip| {
        n.checked_add(mip.bytes.len())
            .ok_or_else(|| invalid(path, "scene mip budget overflow"))
    })?;
    if total > limits.scene_decoded_bytes {
        return Err(invalid(path, "scene decoded mip budget exceeded"));
    }
    let image = texture.take_first_rgba_mip(path)?;
    *budget = total;
    Ok((
        image,
        crate::SourceCopy {
            info: texture.info,
            texels: crate::TexelLayout::Rgba8,
            additional_mips: texture.mips,
        },
    ))
}

fn load_texture(
    assets: &Assets,
    name: &str,
    budget: &mut usize,
) -> Result<DecodedImage, ContentError> {
    load_texture_with_options(assets, name, budget, None)
}

fn load_texture_with_options(
    assets: &Assets,
    name: &str,
    budget: &mut usize,
    options: Option<&crate::SceneLoadOptions<'_>>,
) -> Result<DecodedImage, ContentError> {
    let path = format!("materials/{name}.tex");
    check_preparation(options, &path)?;
    let bytes = assets.read(&path)?;
    check_preparation(options, &path)?;
    let mut limits = assets.limits;
    limits.decoded_bytes = limits
        .decoded_bytes
        .min(limits.scene_decoded_bytes.saturating_sub(*budget));
    let texture = decode_texture(&bytes, &path, limits).map_err(|error| {
        crate::texture::with_scene_budget_context(error, *budget, assets.limits)
    })?;
    check_preparation(options, &path)?;
    *budget = budget
        .checked_add(texture.rgba.len())
        .ok_or_else(|| invalid(&path, "scene image budget overflow"))?;
    if *budget > assets.limits.scene_decoded_bytes {
        return Err(invalid(&path, "scene decoded image budget exceeded"));
    }
    Ok(texture)
}

/// Loads an opacity mask cropped to its logical extent (see [`crate::texture::decode_mask`]).
fn load_mask(
    assets: &Assets,
    name: &str,
    budget: &mut usize,
) -> Result<DecodedImage, ContentError> {
    let path = format!("materials/{name}.tex");
    let bytes = assets.read(&path)?;
    let mut limits = assets.limits;
    limits.decoded_bytes = limits
        .decoded_bytes
        .min(limits.scene_decoded_bytes.saturating_sub(*budget));
    let mask = crate::texture::decode_mask(&bytes, &path, limits).map_err(|error| {
        crate::texture::with_scene_budget_context(error, *budget, assets.limits)
    })?;
    *budget = budget
        .checked_add(mask.rgba.len())
        .ok_or_else(|| invalid(&path, "scene image budget overflow"))?;
    if *budget > assets.limits.scene_decoded_bytes {
        return Err(invalid(&path, "scene decoded image budget exceeded"));
    }
    Ok(mask)
}

const GODRAYS_NATIVE_STAGES: &[(&str, u64)] = &[
    ("godrays_cast.vert", 0xead0d46d6f71641d),
    ("godrays_combine.vert", 0x01e35ce3d7e3d7d9),
    ("godrays_downsample2.vert", 0x34f5fe21516ee9bd),
    ("godrays_gaussian.vert", 0xb4f2f43806c9c62d),
    ("godrays_combine.frag", 0x4eba8af6a8805e6b),
    ("godrays_downsample2.frag", 0x5757cd93993d9a5f),
    ("godrays_gaussian.frag", 0xfc8f8ab6b28bf01c),
];
const GODRAYS_NATIVE_CAST: [u64; 2] = [0x321928dd3a9b3a61, 0xaff7bdff267ce743];

fn godrays(
    assets: &Assets,
    effect: &Value,
    props: &Value,
    budget: &mut usize,
) -> Result<Godrays, ContentError> {
    let name = "effects/godrays/effect.json";
    if boolean(effect.get("visible"), true, props, name)? {
        for pass in array(effect, "passes", name)? {
            reject_native_texture_imports(pass, props, name)?;
        }
    }
    verify_shaders(assets, GODRAYS_NATIVE_STAGES)?;
    let cast_hash = fingerprint(&assets.read("shaders/effects/godrays_cast.frag")?);
    if !GODRAYS_NATIVE_CAST.contains(&cast_hash) {
        return Err(unsupported(name, "modified godrays cast shader"));
    }
    let definition = assets.json(name)?;
    let defs = array(&definition, "passes", name)?;
    let passes = array(effect, "passes", name)?;
    if defs.len() != 5 || passes.len() != 5 {
        return Err(unsupported(name, "godrays pass count other than five"));
    }
    let shaders = [
        "effects/godrays_downsample2",
        "effects/godrays_cast",
        "effects/godrays_gaussian",
        "effects/godrays_gaussian",
        "effects/godrays_combine",
    ];
    let half_names = ["_rt_HalfCompoBuffer1", "_rt_HalfCompoBuffer2"];
    let fbos = array(&definition, "fbos", name)?;
    if fbos.len() != 2 {
        return Err(unsupported(name, "godrays target count other than two"));
    }
    for (fbo, expected) in fbos.iter().zip(half_names) {
        if text(fbo, "name", name)? != expected
            || integer(fbo, "scale", name)? != 2
            || text(fbo, "format", name)? != "rgba8888"
        {
            return Err(unsupported(name, "modified godrays render target"));
        }
    }
    for (index, (def, expected)) in defs.iter().zip(shaders).enumerate() {
        let target = def.get("target").and_then(Value::as_str);
        let expected_target = if index < 4 {
            Some(half_names[index % 2])
        } else {
            None
        };
        let binds = array(def, "bind", name)?;
        let expected_binds: &[(&str, u32)] = match index {
            0 => &[("previous", 0)],
            1 | 3 => &[("_rt_HalfCompoBuffer1", 0)],
            2 => &[("_rt_HalfCompoBuffer2", 0)],
            _ => &[("_rt_HalfCompoBuffer2", 0), ("previous", 1)],
        };
        if target != expected_target || binds.len() != expected_binds.len() {
            return Err(unsupported(name, "modified godrays target/bind graph"));
        }
        for (bind, (expected_name, expected_index)) in binds.iter().zip(expected_binds) {
            if text(bind, "name", name)? != *expected_name
                || integer(bind, "index", name)? != *expected_index
            {
                return Err(unsupported(name, "modified godrays texture binding"));
            }
        }
        let material_name = text(def, "material", name)?;
        let material = assets.json(material_name)?;
        let material_passes = array(&material, "passes", material_name)?;
        if material_passes.len() != 1
            || text(&material_passes[0], "shader", material_name)? != expected
        {
            return Err(unsupported(material_name, "modified godrays material"));
        }
        active_native_material(&material_passes[0], effect, props, material_name)?;
        if (index == 2 && combo(&material_passes[0], "VERTICAL", 0, material_name)? != 0)
            || (index == 3 && combo(&material_passes[0], "VERTICAL", 0, material_name)? != 1)
        {
            return Err(unsupported(
                material_name,
                "modified Gaussian material direction",
            ));
        }
    }
    let a = &passes[0]["constantshadervalues"];
    let b = &passes[1]["constantshadervalues"];
    let c = &passes[2]["constantshadervalues"];
    let direction = match combo(&passes[1], "CASTER", 0, name)? {
        0 => None,
        1 => {
            let angle = number(
                b.get("direction"),
                if cast_hash == 0xaff7bdff267ce743 {
                    std::f32::consts::PI
                } else {
                    0.
                },
                props,
                name,
            )? - if cast_hash == 0xaff7bdff267ce743 {
                std::f32::consts::PI
            } else {
                0.
            };
            Some([0.5 * angle.sin(), -0.5 * angle.cos()])
        }
        _ => return Err(unsupported(name, "godrays caster variant")),
    };
    let samples = match combo(&passes[1], "SAMPLES", 0, name)? {
        0 => 30,
        1 => 50,
        _ => return Err(unsupported(name, "godrays sample selector")),
    };
    let kernel = blur_variant(&passes[2], &passes[3], name)?;
    let blend_mode = combo(&passes[4], "BLENDMODE", 9, name)?;
    if ![7, 9].contains(&blend_mode) {
        return Err(unsupported(
            name,
            format!("godrays blend mode {blend_mode}"),
        ));
    }
    let blur_scale = vector(c.get("blurscale"), [1.0; 2], props, name)?;
    if vector(
        passes[3]["constantshadervalues"].get("blurscale"),
        [1.0; 2],
        props,
        name,
    )? != blur_scale
    {
        return Err(unsupported(
            name,
            "distinct horizontal and vertical blur scale",
        ));
    }
    let textures = passes[0].get("textures").and_then(Value::as_array);
    let noise_name = textures
        .and_then(|v| v.get(2))
        .and_then(Value::as_str)
        .unwrap_or("util/clouds_256");
    let mask_name = textures
        .and_then(|v| v.get(1))
        .and_then(Value::as_str)
        .unwrap_or("util/white");
    let mask = load_mask(assets, mask_name, budget)?;
    Ok(Godrays {
        mask: Some(mask.into()),
        direction,
        noise: load_texture(assets, noise_name, budget)?.into(),
        noise_amount: number(a.get("noiseamount"), 0.4, props, name)?,
        noise_scale: number(a.get("noisescale"), 3.0, props, name)?,
        noise_smoothness: number(a.get("noisesmoothness"), 0.2, props, name)?,
        noise_speed: number(a.get("noisespeed"), 0.15, props, name)?,
        threshold: number(a.get("raythreshold"), 0.5, props, name)?,
        center: vector(b.get("center"), [0.5; 2], props, name)?,
        color: vector(b.get("color"), [1.0; 3], props, name)?,
        intensity: number(b.get("rayintensity"), 1.0, props, name)?,
        length: number(b.get("raylength"), 0.5, props, name)?,
        blur_scale,
        samples,
        kernel,
        blend_mode,
    })
}

#[cfg(test)]
fn tint_values(
    effect: &Value,
    props: &Value,
    name: &str,
) -> Result<(Tint, Option<String>), ContentError> {
    let passes = array(effect, "passes", name)?;
    if passes.len() != 1 {
        return Err(unsupported(name, "tint pass count other than one"));
    }
    tint_values_resolved(effect, &passes[0], &Value::Null, props, name)
}

fn tint_values_resolved(
    effect: &Value,
    pass: &Value,
    material: &Value,
    props: &Value,
    name: &str,
) -> Result<(Tint, Option<String>), ContentError> {
    let value = |key| {
        pass["constantshadervalues"]
            .get(key)
            .or_else(|| material["constantshadervalues"].get(key))
    };
    let color = value("color").unwrap_or(&Value::Null);
    let blend_mode = tint_native::effective_combos(pass, material)?.0;
    let script = match color.get("script") {
        None | Some(Value::Null) => None,
        Some(Value::String(source)) => {
            if source.is_empty() || source.len() > 4 << 20 {
                return Err(invalid(
                    name,
                    "property module source must contain 1..4MiB UTF-8 bytes",
                ));
            }
            // JSON owns the input tree; the scene must own its one source after that tree drops.
            Some(source.to_owned())
        }
        Some(_) => return Err(invalid(name, "tint color script must be a string or null")),
    };
    if color.get("user").is_some_and(|value| !value.is_string()) {
        return Err(unsupported(name, "conditional tint color user binding"));
    }
    let color_value = resolved_value(value("color"), props, Some(name));
    Ok((
        Tint {
            mask: None,
            alpha: number(value("alpha"), 1.0, props, name)?,
            color: parse_vector(color_value, [1.0, 0.0, 0.0], name)?,
            slot: None,
            enabled: boolean(effect.get("visible"), true, props, name)?,
            blend_mode,
        },
        script,
    ))
}

/// Replacement pixels never redefine authored model/object geometry. Without
/// either explicit size source this initial import profile refuses autosizing.
fn raw_quad_size(
    object: &Value,
    model: &Value,
    props: &Value,
    asset: &str,
) -> Result<[f32; 2], ContentError> {
    if object.get("size").is_some() {
        return Ok([1.; 2]);
    } // Resolved by the existing object-size path below.
    if model.get("width").is_none() || model.get("height").is_none() {
        return Err(unsupported(
            asset,
            "imported image needs explicit object size or model dimensions",
        ));
    }
    Ok([
        number(model.get("width"), 0., props, asset)?,
        number(model.get("height"), 0., props, asset)?,
    ])
}

/// A solid layer (`"solidlayer": true` model, no texture) whose object size
/// is exactly `0 0` covers no area and draws nothing (decision `scene/solid-zero-size-noop`). Authors
/// use such layers as holders of scene scripts and script properties; the
/// workshop previews of 3047405322 and 2866203962 show no fill from their
/// white, opaque `Player Options` layers.
fn zero_area_solid(
    object: &Value,
    model: &Value,
    props: &Value,
    asset: &str,
) -> Result<bool, ContentError> {
    if object.get("size").is_none() || !boolean(model.get("solidlayer"), false, props, asset)? {
        return Ok(false);
    }
    let size = vector(object.get("size"), [1.; 2], props, asset)?;
    Ok(size == [0.; 2])
}

fn base_extent(
    object: &Value,
    model: &Value,
    props: &Value,
    asset: &str,
    texture_extent: impl FnOnce() -> Result<Option<[u32; 2]>, ContentError>,
) -> Result<[u32; 2], ContentError> {
    let size = if object.get("size").is_some() {
        vector(object.get("size"), [0.; 2], props, asset)?
    } else if model.get("width").is_none() && model.get("height").is_none() {
        // No authored size at all (an `autosize` model, a script-created layer):
        // the quad takes the logical size of the slot-zero texture, as upstream
        // `CImage::resolveGeometrySize` does with the texture's real size.
        match texture_extent()? {
            Some(extent) => [extent[0] as f32, extent[1] as f32],
            None => [0.; 2],
        }
    } else {
        [
            number(model.get("width"), 0., props, asset)?,
            number(model.get("height"), 0., props, asset)?,
        ]
    };
    if size
        .iter()
        .any(|side| *side <= 0. || *side > 8192. || side.fract() != 0.)
    {
        return Err(unsupported(
            asset,
            "authored base needs integral local size in 1..8192 from object size or model dimensions",
        ));
    }
    Ok([size[0] as u32, size[1] as u32])
}

/// Logical image size of the effective slot-zero binding.
/// Import sizing uses the same decoded image cache as the pass binding.
fn slot_zero_extent(
    assets: &Assets,
    binding: Option<&TextureBinding>,
    imports: &mut imports::TextureImports<'_>,
    budget: &mut usize,
    options: Option<&crate::SceneLoadOptions<'_>>,
) -> Result<Option<[u32; 2]>, ContentError> {
    let name = match binding {
        Some(TextureBinding::Asset(name)) if !crate::shader::pass::is_render_target_name(name) => {
            name
        }
        Some(TextureBinding::Import { property, relative }) => {
            let image = imports.load(property, relative, assets, budget, options)?;
            return Ok(Some(image.extent()));
        }
        _ => return Ok(None),
    };
    let path = crate::texture::asset_path(name);
    let Some((bytes, _)) =
        assets.read_optional_with_origin_bounded(&path, assets.limits.asset_bytes)?
    else {
        return Ok(None);
    };
    crate::texture::logical_extent(&bytes, &path, assets.limits).map(Some)
}

/// Detects pointer use without loading the scene for rendering.
/// Camera parallax (`general.cameraparallax` with property bindings resolved),
/// scripts that name the cursor ([`crate::SceneScriptPlan::reads_cursor`]),
/// shaders that name a pointer uniform ([`POINTER_UNIFORMS`]), and particle
/// control points linked to the pointer all count, on the objects that take part in the scene
/// ([`find_in_scene`]). These scenes require per-output input (decision `shared/auto-topology`).
///
/// # Errors
/// The scene or a referenced asset cannot be read or parsed by the scan.
pub fn scene_reads_pointer(
    resolved: &crate::ResolvedProject,
    assets_dir: Option<&Path>,
) -> Result<bool, ContentError> {
    let project = resolved.project();
    if project.kind() != crate::ProjectKind::Scene {
        return Ok(false);
    }
    let assets = Assets::open(resolved.base_root(), assets_dir, Limits::default())?;
    let name = project.file();
    let props = project.properties();
    if scene_parallax(&assets.json(name)?["general"], props, name)?.is_some() {
        return Ok(true);
    }
    let scripts = crate::SceneScriptPlan::read(resolved, assets_dir)?;
    if scripts
        .as_ref()
        .is_some_and(crate::SceneScriptPlan::reads_cursor)
    {
        return Ok(true);
    }
    let mut scan = PointerScan {
        assets: &assets,
        props,
        asset: name,
        reads: 0,
        seen: BTreeSet::new(),
    };
    let found = find_in_scene(resolved, &assets, scripts.as_ref(), |part| {
        Ok(scan.part(part)?.then_some(()))
    })?;
    Ok(found.is_some())
}

/// Host uniforms that carry the pointer: the last observed position and the
/// camera-smoothed one ([`crate::HostUniformKind`]).
pub const POINTER_UNIFORMS: [&str; 2] = ["g_PointerPosition", "g_ParallaxPosition"];

/// Maximum number of asset files read by a pointer scan.
const MAX_POINTER_FILES: usize = 1024;
/// Nesting of particle children and of shader includes a pointer check
/// follows.
const MAX_POINTER_DEPTH: usize = 16;

/// The files one pointer check reads, bounded by [`MAX_POINTER_FILES`]: particle control points and
/// the shaders of image, effect and particle materials. The shader text search follows `#include`s
/// from the project's `shaders/` and counts names in dead branches too.
struct PointerScan<'a> {
    assets: &'a Assets,
    props: &'a Value,
    asset: &'a str,
    reads: usize,
    /// Materials and shader files that were read and do not name the pointer.
    seen: BTreeSet<String>,
}

impl PointerScan<'_> {
    fn count(&mut self) -> Result<(), ContentError> {
        self.reads += 1;
        if self.reads > MAX_POINTER_FILES {
            return Err(invalid(self.asset, "pointer check exceeds 1024 files"));
        }
        Ok(())
    }

    fn json(&mut self, name: &str) -> Result<Value, ContentError> {
        self.count()?;
        self.assets.json(name)
    }

    fn part(&mut self, part: ScenePart<'_>) -> Result<bool, ContentError> {
        match part {
            ScenePart::Object(object) => {
                if let Some(model) = object.get("image").and_then(Value::as_str) {
                    let model = self.json(model)?;
                    if self.material_of(&model)? {
                        return Ok(true);
                    }
                }
                match object.get("particle").and_then(Value::as_str) {
                    Some(particle) => self.particle(particle, 0),
                    None => Ok(false),
                }
            }
            ScenePart::Effect(effect) => {
                let Some(file) = effect.get("file").and_then(Value::as_str) else {
                    return Ok(false);
                };
                let definition = self.json(file)?;
                for pass in passes(&definition) {
                    if self.material_of(pass)? {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
        }
    }

    /// Whether the material that `user` (a model, an effect pass, a particle system) names has a
    /// shader that reads the pointer.
    fn material_of(&mut self, user: &Value) -> Result<bool, ContentError> {
        let Some(material) = user.get("material").and_then(Value::as_str) else {
            return Ok(false);
        };
        if self.seen.contains(material) {
            return Ok(false);
        }
        let data = self.json(material)?;
        for pass in passes(&data) {
            let Some(shader) = pass.get("shader").and_then(Value::as_str) else {
                continue;
            };
            for extension in ["frag", "vert"] {
                if self.shader(&format!("shaders/{shader}.{extension}"), 0)? {
                    return Ok(true);
                }
            }
        }
        self.seen.insert(material.to_owned());
        Ok(false)
    }

    /// Whether a particle tree has a pointer-linked control point or such a material.
    fn particle(&mut self, name: &str, depth: usize) -> Result<bool, ContentError> {
        if depth > MAX_POINTER_DEPTH {
            return Err(invalid(name, "particle children nest too deep"));
        }
        let data = self.json(name)?;
        // Instance overrides only affect control point offsets.
        let points = particles::control_points(
            &data,
            &[None; crate::PARTICLE_CONTROL_POINTS],
            self.props,
            name,
        )?;
        if points.iter().any(|point| point.follows_pointer) || self.material_of(&data)? {
            return Ok(true);
        }
        for child in data
            .get("children")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let (child, _) = particles::child_reference(child, self.props, name)?;
            if self.particle(child, depth + 1)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether shader file `name` or a file it includes names a pointer
    /// uniform. Includes resolve from the project's `shaders/` (as the
    /// shader front end resolves them); each file is read once.
    fn shader(&mut self, name: &str, depth: usize) -> Result<bool, ContentError> {
        if depth > MAX_POINTER_DEPTH {
            return Err(invalid(name, "shader includes nest too deep"));
        }
        if !self.seen.insert(name.to_owned()) {
            return Ok(false);
        }
        self.count()?;
        let limit = self.assets.limits.asset_bytes;
        let Some((bytes, _)) = self.assets.read_optional_with_origin_bounded(name, limit)? else {
            return Ok(false);
        };
        let source = String::from_utf8_lossy(&bytes).into_owned();
        if POINTER_UNIFORMS
            .iter()
            .any(|uniform| source.contains(uniform))
        {
            return Ok(true);
        }
        for line in source.lines() {
            let Some(rest) = line.trim_start().strip_prefix("#include") else {
                continue;
            };
            let Some((include, _)) = rest
                .trim()
                .strip_prefix('"')
                .and_then(|v| v.split_once('"'))
            else {
                continue;
            };
            if include.is_empty() || include.contains("..") || include.starts_with('/') {
                continue;
            }
            if self.shader(&format!("shaders/{include}"), depth + 1)? {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// The `passes` of a material or an effect file.
fn passes(data: &Value) -> impl Iterator<Item = &Value> {
    data.get("passes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
}

fn scene_parallax(
    general: &Value,
    props: &Value,
    asset: &str,
) -> Result<Option<crate::CameraParallax>, ContentError> {
    if !boolean(general.get("cameraparallax"), false, props, asset)? {
        return Ok(None);
    }
    let settings = crate::CameraParallax {
        amount: number(general.get("cameraparallaxamount"), 1., props, asset)?,
        delay: number(general.get("cameraparallaxdelay"), 0., props, asset)?,
        mouse_influence: number(
            general.get("cameraparallaxmouseinfluence"),
            1.,
            props,
            asset,
        )?,
    };
    if [settings.amount, settings.delay]
        .iter()
        .any(|value| !(0. ..=64.).contains(value))
        || !(-64. ..=64.).contains(&settings.mouse_influence)
    {
        return Err(invalid(
            asset,
            "camera parallax amount/delay outside 0..64 or influence outside -64..64",
        ));
    }
    Ok(Some(settings))
}

/// What camera parallax reads from a layer: its topmost parent's depth and
/// origin, so that attached layers move with it as one (decision
/// `scene/parallax-layer-position`).
#[derive(Clone, Copy, Debug)]
struct LayerParallax {
    depth: [f32; 2],
    pivot: [f32; 2],
}

impl LayerParallax {
    /// The frame itself never moves with the camera.
    fn frame([width, height]: [u32; 2]) -> Self {
        Self {
            depth: [0.; 2],
            pivot: [width as f32 * 0.5, height as f32 * 0.5],
        }
    }
}

/// For a layer that is drawn; other objects may carry unreadable fields.
fn layer_parallax(
    context: &ImageLoadContext<'_>,
    scene: &Scene,
    planned: &PlannedObjects<'_>,
    index: usize,
) -> Result<LayerParallax, ContentError> {
    let (props, name) = (context.props, context.name);
    let size = [scene.width, scene.height];
    let index = planned.world.root(index);
    if planned.groups.is_frame(index) {
        return Ok(LayerParallax::frame(size));
    }
    let root = planned
        .world
        .place_live(planned.objects, index, size, props, name)?;
    let default = if root.get("particle").is_some() {
        [0.; 3]
    } else {
        [size[0] as f32 * 0.5, size[1] as f32 * 0.5, 0.]
    };
    let origin = vector(root.get("origin"), default, props, name)?;
    Ok(LayerParallax {
        depth: if scene.parallax.is_some() {
            parallax_depth(&root, props, name)?
        } else {
            [0.; 2]
        },
        pivot: [origin[0], origin[1]],
    })
}

fn parallax_depth(object: &Value, props: &Value, asset: &str) -> Result<[f32; 2], ContentError> {
    let value = resolved_vector(object.get("parallaxDepth"), props, asset)?;
    let depth = parse_vector(value.filter(|value| !value.is_null()), [0.; 2], asset)?;
    if depth.iter().any(|value| !(-64. ..=64.).contains(value)) {
        return Err(invalid(asset, "camera parallax depth outside -64..64"));
    }
    Ok(depth)
}

/// Static camera zoom (decision `scene/camera-zoom-scene-centre`). Keyframes are
/// camera paths and are refused before the static fallback value could hide them.
fn scene_zoom(
    general: &Value,
    props: &Value,
    asset: &str,
) -> Result<crate::CameraZoom, ContentError> {
    let authored = general.get("zoom");
    let animated = |value: &Value| value.get("animation").is_some_and(|keys| !keys.is_null());
    if authored.is_some_and(animated) || resolved(authored, props, asset)?.is_some_and(animated) {
        return Err(unsupported(asset, "animated camera zoom"));
    }
    let zoom = number(authored, 1.0, props, asset)?;
    if zoom < 1.0 {
        return Err(unsupported(asset, "camera zoom below 1"));
    }
    crate::CameraZoom::new(zoom).ok_or_else(|| invalid(asset, "camera zoom above 16"))
}

fn scene_bloom(
    general: &Value,
    props: &Value,
    asset: &str,
) -> Result<Option<crate::BloomSettings>, ContentError> {
    if !boolean(general.get("bloom"), false, props, asset)? {
        return Ok(None);
    }
    // This is the pinned LDR graph: unrelated bloomhdr* metadata does not select
    // HDR or alter these controls. Disabled settings are never eagerly resolved.
    let settings = crate::BloomSettings {
        strength: number(general.get("bloomstrength"), 0.0, props, asset)?,
        threshold: number(general.get("bloomthreshold"), 0.0, props, asset)?,
    };
    if !(0.0..=64.0).contains(&settings.strength) || !(0.0..=1.0).contains(&settings.threshold) {
        return Err(invalid(
            asset,
            "LDR bloom strength/threshold outside finite supported ranges",
        ));
    }
    Ok(Some(settings))
}

fn particle_flags(value: Option<&Value>, name: &str) -> Result<u32, ContentError> {
    let Some(value) = value.filter(|v| !v.is_null()) else {
        // The authored null representation has the same upstream default as absence.
        return Ok(0);
    };
    if let Some(number) = value.as_u64() {
        return u32::try_from(number)
            .map_err(|_| invalid(name, "particle flags must be an exact u32 number or null"));
    }
    if value.is_f64()
        && let Some(number) = value.as_f64()
        && number.is_finite()
        && (0.0..=f64::from(u32::MAX)).contains(&number)
        && number.fract() == 0.0
    {
        // Every integer in this range is exactly representable by f64. The range
        // and integrality checks make this cast lossless, without truncation.
        return Ok(number as u32);
    }
    Err(invalid(
        name,
        "particle flags must be an exact u32 number or null",
    ))
}

fn fingerprint(data: &[u8]) -> u64 {
    // Identity guard for the deliberately narrow native implementations, not a security hash.
    // CRLF and LF are equivalent line endings. A lone CR is significant (including JS ASI).
    data.iter()
        .enumerate()
        .filter(|&(index, &b)| b != b'\r' || data.get(index + 1) != Some(&b'\n'))
        .fold(0xcbf29ce484222325, |hash, (_, &b)| {
            (hash ^ u64::from(b)).wrapping_mul(0x100000001b3)
        })
}

fn verify_identity(
    data: &[u8],
    known: &[u64],
    asset: &str,
    feature: &str,
) -> Result<(), ContentError> {
    if !known.contains(&fingerprint(data)) {
        return Err(unsupported(asset, feature));
    }
    Ok(())
}

/// A shader that differs from the native reference cannot be compared without
/// the isolated compiler.
const UNVERIFIED_SHADER: &str = "modified shader requires the shader worker";

fn blur_variant(horizontal: &Value, vertical: &Value, asset: &str) -> Result<u32, ContentError> {
    let kernel = combo(horizontal, "KERNEL", 1, asset)?;
    if kernel > 2
        || combo(vertical, "KERNEL", 1, asset)? != kernel
        || combo(horizontal, "VERTICAL", 0, asset)? != 0
        || combo(vertical, "VERTICAL", 1, asset)? != 1
    {
        return Err(unsupported(asset, "godrays blur kernel/direction variant"));
    }
    Ok(kernel)
}

fn verify_shaders(assets: &Assets, expected: &[(&str, u64)]) -> Result<(), ContentError> {
    for (file, hash) in expected {
        let path = format!("shaders/effects/{file}");
        verify_identity(
            &assets.read(&path)?,
            &[*hash],
            &path,
            "modified shader has no native implementation",
        )?;
    }
    Ok(())
}
fn first_texture(pass: &Value, props: &Value, asset: &str) -> Result<String, ContentError> {
    let mut names = crate::shader::input::texture_names(pass, props).map_err(|error| {
        if error.feature.starts_with("scene_texture") {
            unsupported(asset, error.to_string())
        } else {
            invalid(asset, error.to_string())
        }
    })?;
    names
        .remove(&0)
        .ok_or_else(|| invalid(asset, "missing first texture"))
}
// These fixed native effects do not yet retain timed Raw auxiliary resources.
// Never silently retain a mask/noise TEX when a bound replacement was selected.
fn reject_native_texture_imports(
    pass: &Value,
    props: &Value,
    asset: &str,
) -> Result<(), ContentError> {
    let bindings = crate::shader::input::texture_bindings(pass, props)
        .map_err(|error| unsupported(asset, error.to_string()))?;
    if bindings
        .textures
        .values()
        .any(|binding| matches!(binding, crate::shader::input::TextureBinding::Import { .. }))
    {
        return Err(unsupported(
            asset,
            "scene texture imports in native auxiliary bindings",
        ));
    }
    Ok(())
}

fn effect_material_state(pass: &Value, asset: &str) -> Result<(), ContentError> {
    for (field, expected) in [
        ("blending", "normal"),
        ("depthtest", "disabled"),
        ("depthwrite", "disabled"),
        ("cullmode", "nocull"),
    ] {
        if text(pass, field, asset)? != expected {
            return Err(unsupported(asset, format!("effect material {field}")));
        }
    }
    Ok(())
}
fn active_native_material(
    pass: &Value,
    effect: &Value,
    props: &Value,
    asset: &str,
) -> Result<(), ContentError> {
    // Preserve material validation even for the disabled Tint that Scene retains.
    // Only an effective active consumer admits/rejects replacement resources.
    effect_material(pass, asset)?;
    if boolean(effect.get("visible"), true, props, asset)? {
        reject_native_texture_imports(pass, props, asset)?;
    }
    Ok(())
}

fn effect_material(pass: &Value, asset: &str) -> Result<(), ContentError> {
    effect_material_state(pass, asset)?;
    if pass.get("textures").is_some() || pass.get("constantshadervalues").is_some() {
        return Err(unsupported(
            asset,
            "effect material texture/constants override",
        ));
    }
    Ok(())
}
fn combo(pass: &Value, key: &str, default: u32, asset: &str) -> Result<u32, ContentError> {
    match pass["combos"].get(key) {
        None => Ok(default),
        Some(v) => v
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(|| invalid(asset, format!("combo {key} must be u32"))),
    }
}
fn array<'a>(value: &'a Value, key: &str, asset: &str) -> Result<&'a [Value], ContentError> {
    value
        .get(key)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .ok_or_else(|| invalid(asset, format!("{key} must be an array")))
}
/// An absent key is an empty array (no override); any other non-array is invalid.
fn optional_array<'a>(
    value: &'a Value,
    key: &str,
    asset: &str,
) -> Result<&'a [Value], ContentError> {
    match value.get(key) {
        None => Ok(&[]),
        Some(_) => array(value, key, asset),
    }
}
fn text<'a>(value: &'a Value, key: &str, asset: &str) -> Result<&'a str, ContentError> {
    value
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| invalid(asset, format!("{key} must be a string")))
}
fn integer(value: &Value, key: &str, asset: &str) -> Result<u32, ContentError> {
    value
        .get(key)
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
        .ok_or_else(|| invalid(asset, format!("{key} must be u32")))
}
pub(crate) fn resolved<'a>(
    value: Option<&'a Value>,
    props: &'a Value,
    asset: &str,
) -> Result<Option<&'a Value>, ContentError> {
    match value {
        Some(value) => Ok(resolve_parameter(value, props, asset)?.value()),
        None => Ok(None),
    }
}

pub(crate) fn resolve_parameter<'a>(
    value: &'a Value,
    props: &'a Value,
    asset: &str,
) -> Result<BindingResolution<'a>, ContentError> {
    let binding = resolve_property_binding(value, props, Some(asset), |node| {
        if node.get("script").is_some_and(|script| !script.is_null()) {
            return Err(unsupported(asset, "script outside supported tint color"));
        }
        Ok(())
    })?;
    Ok(binding.resolution)
}

pub(crate) enum BindingResolution<'a> {
    Value(&'a Value),
    MissingValue,
    DepthExceeded,
}

impl<'a> BindingResolution<'a> {
    fn value(self) -> Option<&'a Value> {
        match self {
            Self::Value(value) => Some(value),
            Self::MissingValue | Self::DepthExceeded => None,
        }
    }
}

fn has_user_binding(value: &Value) -> bool {
    matches!(value.get("user"), Some(Value::String(_) | Value::Object(_)))
}

/// Follows authored fallbacks through at most eight wrappers. The caller can
/// validate visited nodes and decide whether each user binding supplies a value.
pub(crate) fn walk_bindings<'a, E>(
    mut value: &'a Value,
    mut visit: impl FnMut(&'a Value) -> Result<(), E>,
    mut lookup: impl FnMut(&'a Value) -> Result<Option<&'a Value>, E>,
) -> Result<BindingResolution<'a>, E> {
    for _ in 0..MAX_BINDING_DEPTH {
        visit(value)?;
        let Value::Object(map) = value else {
            return Ok(BindingResolution::Value(value));
        };
        if let Some(user) = map.get("user")
            && let Some(bound) = lookup(user)?
        {
            return Ok(BindingResolution::Value(bound));
        }
        let Some(fallback) = map.get("value") else {
            return Ok(BindingResolution::MissingValue);
        };
        if !has_user_binding(fallback) {
            visit(fallback)?;
            return Ok(BindingResolution::Value(fallback));
        }
        value = fallback;
    }
    Ok(BindingResolution::DepthExceeded)
}

/// Resolves an authored value through up to eight property wrappers.
/// With a warning asset, reports the first unresolved binding in the chain.
pub(crate) fn resolved_value<'a>(
    value: Option<&'a Value>,
    props: &'a Value,
    warning_asset: Option<&str>,
) -> Option<&'a Value> {
    resolve_authored_property(value?, props, warning_asset)
        .resolution
        .value()
}

/// Whether the selected binding is a conditional user property that is false.
pub(crate) fn conditional_binding_is_false(value: &Value, props: &Value) -> bool {
    resolve_authored_property(value, props, None).condition == Some(false)
}

struct PropertyBinding<'a> {
    resolution: BindingResolution<'a>,
    condition: Option<bool>,
}

fn resolve_authored_property<'a>(
    value: &'a Value,
    props: &'a Value,
    warning_asset: Option<&str>,
) -> PropertyBinding<'a> {
    match resolve_property_binding(value, props, warning_asset, |_| {
        Ok::<_, std::convert::Infallible>(())
    }) {
        Ok(resolution) => resolution,
        Err(never) => match never {},
    }
}

fn resolve_property_binding<'a, E>(
    value: &'a Value,
    props: &'a Value,
    mut warning_asset: Option<&str>,
    visit: impl FnMut(&'a Value) -> Result<(), E>,
) -> Result<PropertyBinding<'a>, E> {
    let mut condition = None;
    let resolution = walk_bindings(value, visit, |user| {
        match user {
            Value::Object(_) => {
                if let Some(met) = condition_met(user, props) {
                    condition = Some(met);
                    return Ok(Some(condition_value(met)));
                }
                if let Some(asset) = warning_asset.take() {
                    crate::warning::warn(
                        asset,
                        "conditional user binding cannot be resolved; using the scene value",
                    );
                }
            }
            Value::String(key) => {
                if let Some(property) = props.get(key).and_then(|p| p.get("value")) {
                    return Ok(Some(property));
                }
                if let Some(asset) = warning_asset.take() {
                    // Upstream keeps the authored scene value when the binding has no
                    // project property (a0ddce58, Data/Parsers/UserSettingParser.cpp).
                    crate::warning::warn(
                        asset,
                        format!("user property {key:?} is not defined; using the scene value"),
                    );
                }
            }
            _ => {}
        }
        Ok(None)
    })?;
    Ok(PropertyBinding {
        resolution,
        condition,
    })
}
static CONDITION_TRUE: Value = Value::Bool(true);
static CONDITION_FALSE: Value = Value::Bool(false);

fn condition_value(met: bool) -> &'static Value {
    if met {
        &CONDITION_TRUE
    } else {
        &CONDITION_FALSE
    }
}

/// Conditional user binding `{"user": {"name": <property>, "condition": <value>}}`
/// (decision `audio/conditional-user-binding`): a boolean that is true while the property's effective value
/// equals the condition. Every corpus binding is on a combo, whose values and
/// conditions are strings; a number or boolean property compares by value
/// (`"1"` = 1, `"true"` = true). `None` when the binding is malformed or the
/// property is not declared.
pub(crate) fn condition_met(user: &Value, props: &Value) -> Option<bool> {
    let name = user.get("name")?.as_str()?;
    let condition = match user.get("condition")? {
        Value::String(text) => text.trim().to_owned(),
        Value::Number(number) => number.to_string(),
        Value::Bool(flag) => flag.to_string(),
        _ => return None,
    };
    let value = props.get(name)?.get("value")?;
    Some(match value {
        Value::String(text) => text.trim() == condition,
        Value::Number(number) => condition
            .parse::<f64>()
            .is_ok_and(|wanted| number.as_f64() == Some(wanted)),
        Value::Bool(flag) => match condition.as_str() {
            "true" | "1" => *flag,
            "false" | "0" => !*flag,
            _ => false,
        },
        _ => false,
    })
}

/// How a layer that reads the composed scene below it takes part in the frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PrefixRead {
    /// A fullscreen passthrough layer is the frame itself, whether or not
    /// `copybackground` is written (decision `scene/fullscreen-passthrough-prefix`,
    /// as upstream, which has no such key).
    Frame,
    /// A composition layer over the scene under its own quad.
    Quad,
    /// Without `copybackground` a composition layer reads its own target: its
    /// descendants composed over transparency (decision `text/composition-group-buffer`).
    Group,
}

/// `None` for a layer that does not read the scene below it.
fn prefix_read(
    object: &Value,
    model: &Value,
    pass: &ImagePass<'_>,
    props: &Value,
    model_name: &str,
    name: &str,
) -> Result<Option<PrefixRead>, ContentError> {
    let fullscreen = boolean(model.get("fullscreen"), false, props, model_name)?;
    if !reads_scene_prefix(model, pass, props, model_name)? {
        return Ok(None);
    }
    let copies = boolean(object.get("copybackground"), false, props, name)?;
    Ok(Some(match (fullscreen, copies) {
        (true, _) => PrefixRead::Frame,
        (false, true) => PrefixRead::Quad,
        (false, false) => PrefixRead::Group,
    }))
}

/// The same for an object that is only planned. An unreadable model reads
/// nothing here, the object's own load reports it.
fn planned_prefix_read(
    assets: &Assets,
    object: &Value,
    props: &Value,
    name: &str,
) -> Option<PrefixRead> {
    let model_name = object.get("image").and_then(Value::as_str)?;
    let model = assets.json(model_name).ok()?;
    if zero_area_solid(object, &model, props, name).unwrap_or(true) {
        return None;
    }
    let material_name = text(&model, "material", model_name).ok()?;
    let material = assets.json_deferring_pass_constants(material_name).ok()?;
    // Hidden groups still determine which members to skip. Peek at the prefix
    // texture here and leave instance validation to preparation of drawn layers.
    let pass = ImagePass::new(&material, material_name, object.get("instance")).ok()?;
    prefix_read(object, &model, &pass, props, model_name, name).ok()?
}

pub(crate) fn number(
    value: Option<&Value>,
    default: f32,
    props: &Value,
    asset: &str,
) -> Result<f32, ContentError> {
    let v = resolved(value, props, asset)?;
    match v {
        None => Ok(default),
        Some(v) => {
            if v.get("script").is_some_and(|s| !s.is_null()) {
                return Err(unsupported(asset, "numeric script"));
            }
            let n = v
                .as_f64()
                .ok_or_else(|| invalid(asset, "expected finite number"))?
                as f32;
            if !n.is_finite() || n.abs() > 1.0e8 {
                return Err(invalid(asset, "number outside finite supported range"));
            }
            Ok(n)
        }
    }
}

fn color_blend_mode(
    object: &Value,
    props: &Value,
    asset: &str,
) -> Result<Option<u32>, ContentError> {
    let Some(authored) = object.get("colorBlendMode") else {
        return Ok(None);
    };
    let unsupported_mode = || unsupported(asset, "colorBlendMode must be an integer in 0..=32");
    let value = match resolve_parameter(authored, props, asset)? {
        BindingResolution::Value(value) => value,
        BindingResolution::MissingValue => return Err(unsupported_mode()),
        BindingResolution::DepthExceeded => return Ok(None),
    };
    let mode = number(Some(value), 0.0, &Value::Null, asset).map_err(|_| unsupported_mode())?;
    // Check the original precision as well: number() rounds to f32.
    if mode.fract() != 0.0
        || !(0.0..=32.0).contains(&mode)
        || value.as_f64() != Some(f64::from(mode))
    {
        return Err(unsupported_mode());
    }
    Ok((mode != 0.0).then_some(mode as u32))
}

/// The built-in prefix composite implements the shared blend pass and library.
fn check_color_blend_pass(
    assets: &Assets,
    options: Option<&crate::SceneLoadOptions<'_>>,
) -> Result<(), ContentError> {
    use tint_native::{LIBRARY, LIBRARY_SHA};

    for asset in [
        "materials/util/effectpassthrough.json",
        "shaders/genericimage3.vert",
        "shaders/genericimage3.frag",
        LIBRARY,
    ] {
        check_preparation(options, asset)?;
        let resource =
            assets.read_optional_with_origin_bounded(asset, assets.limits.asset_bytes)?;
        check_preparation(options, asset)?;
        if let Some((bytes, origin)) = resource
            && (origin != "shared"
                || (asset == LIBRARY && crate::shader::input::digest(&bytes) != LIBRARY_SHA))
        {
            return Err(unsupported(
                asset,
                format!("colorBlendMode override of {asset}"),
            ));
        }
    }
    Ok(())
}

pub(crate) fn boolean(
    value: Option<&Value>,
    default: bool,
    props: &Value,
    asset: &str,
) -> Result<bool, ContentError> {
    // Upstream reads an absent or null boolean as its default (JSON::optional).
    resolved(value, props, asset)?
        .filter(|v| !v.is_null())
        .map_or(Ok(default), |v| {
            v.as_bool()
                .ok_or_else(|| invalid(asset, "expected boolean"))
        })
}
// Authored host color is normalized RGB/RGBA; opacity is independently
// supplied as g_Alpha. Legacy Texture/Tint vector syntax is intentionally unchanged.
fn authored_color4(
    value: Option<&Value>,
    props: &Value,
    asset: &str,
) -> Result<[f32; 4], ContentError> {
    let Some(value) = resolved(value, props, asset)? else {
        return Ok([1.; 4]);
    };
    let values: Vec<f32> = if let Some(text) = value.as_str() {
        if text.len() > 1024 {
            return Err(invalid(asset, "authored color exceeds1024 bytes"));
        }
        text.split_whitespace()
            .map(|part| {
                part.parse::<f32>()
                    .map_err(|_| invalid(asset, "authored color component"))
            })
            .collect::<Result<_, _>>()?
    } else if let Some(array) = value.as_array() {
        if !matches!(array.len(), 3 | 4) {
            return Err(invalid(asset, "authored color requires RGB/RGBA"));
        }
        array
            .iter()
            .map(|value| {
                value
                    .as_f64()
                    .map(|n| n as f32)
                    .ok_or_else(|| invalid(asset, "authored color component"))
            })
            .collect::<Result<_, _>>()?
    } else {
        return Err(invalid(
            asset,
            "authored color requires normalized RGB/RGBA string or array",
        ));
    };
    if !matches!(values.len(), 3 | 4)
        || values
            .iter()
            .any(|n| !n.is_finite() || !(0.0..=1.0).contains(n))
    {
        return Err(invalid(
            asset,
            "authored color requires3/4 finite normalized components",
        ));
    }
    Ok([
        values[0],
        values[1],
        values[2],
        values.get(3).copied().unwrap_or(1.),
    ])
}

pub(crate) fn vector<const N: usize>(
    value: Option<&Value>,
    default: [f32; N],
    props: &Value,
    asset: &str,
) -> Result<[f32; N], ContentError> {
    parse_vector(resolved_vector(value, props, asset)?, default, asset)
}

fn resolved_vector<'a>(
    value: Option<&'a Value>,
    props: &'a Value,
    asset: &str,
) -> Result<Option<&'a Value>, ContentError> {
    if value
        .and_then(|v| v.get("script"))
        .is_some_and(|s| !s.is_null())
    {
        return Err(unsupported(
            asset,
            "vector script outside supported tint color",
        ));
    }
    resolved(value, props, asset)
}
fn parse_vector<const N: usize>(
    value: Option<&Value>,
    default: [f32; N],
    asset: &str,
) -> Result<[f32; N], ContentError> {
    let Some(v) = value else { return Ok(default) };
    let components: Vec<f32> = if let Some(s) = v.as_str() {
        if s.len() > 1024 {
            return Err(invalid(asset, "vector string exceeds limit"));
        }
        s.split_whitespace()
            .map(|s| {
                s.parse::<f32>()
                    .map_err(|_| invalid(asset, "invalid vector component"))
            })
            .collect::<Result<_, _>>()?
    } else if let Some(a) = v.as_array() {
        a.iter()
            .map(|v| {
                v.as_f64()
                    .map(|n| n as f32)
                    .ok_or_else(|| invalid(asset, "invalid vector component"))
            })
            .collect::<Result<_, _>>()?
    } else if let Some(n) = v.as_f64() {
        vec![n as f32; N]
    } else {
        return Err(invalid(asset, "expected vector string, array, or number"));
    };
    if components.len() != N || components.iter().any(|n| !n.is_finite() || n.abs() > 1.0e8) {
        return Err(invalid(
            asset,
            format!("expected {N} finite vector components"),
        ));
    }
    let mut out = [0.0; N];
    out.copy_from_slice(&components);
    Ok(out)
}
fn range(
    value: &Value,
    min: &str,
    max: &str,
    default: [f32; 2],
    props: &Value,
    asset: &str,
) -> Result<[f32; 2], ContentError> {
    Ok([
        number(value.get(min), default[0], props, asset)?,
        number(value.get(max), default[1], props, asset)?,
    ])
}

const PULSE_NATIVE_STAGES: &[(&str, u64)] = &[
    ("pulse.vert", 0x5e61ba3a38c31fb5),
    ("pulse.frag", 0x80934515dfd86a1d),
];
const PULSE_NATIVE_BLENDING: u64 = 0xaebb3ad5d452cb7b;

fn audio_pulse(
    assets: &Assets,
    effect: &Value,
    props: &Value,
    budget: &mut usize,
) -> Result<AudioPulse, ContentError> {
    let name = "effects/pulse/effect.json";
    if boolean(effect.get("visible"), true, props, name)? {
        for pass in array(effect, "passes", name)? {
            reject_native_texture_imports(pass, props, name)?;
        }
    }
    if let Some(pulse) = pulse_legacy::load(assets, effect, props, budget)? {
        return Ok(pulse);
    }
    verify_shaders(assets, PULSE_NATIVE_STAGES)?;
    verify_identity(
        &assets.read("shaders/common_blending.h")?,
        &[PULSE_NATIVE_BLENDING],
        "shaders/common_blending.h",
        "modified pulse blending include",
    )?;
    let definition = assets.json(name)?;
    let definitions = array(&definition, "passes", name)?;
    if definitions.len() != 1
        || definitions[0].get("target").is_some()
        || definitions[0].get("bind").is_some()
    {
        return Err(unsupported(name, "modified pulse graph"));
    }
    let material_name = text(&definitions[0], "material", name)?;
    let material = assets.json(material_name)?;
    let material_passes = array(&material, "passes", material_name)?;
    if material_passes.len() != 1
        || text(&material_passes[0], "shader", material_name)? != "effects/pulse"
    {
        return Err(unsupported(name, "modified pulse material"));
    }
    active_native_material(&material_passes[0], effect, props, material_name)?;
    let passes = array(effect, "passes", name)?;
    if passes.len() != 1 {
        return Err(unsupported(name, "pulse pass count other than one"));
    }
    let pass = &passes[0];
    let channel = combo(pass, "AUDIOPROCESSING", 0, name)?;
    if !(1..=3).contains(&channel) {
        return Err(unsupported(name, "non-audio pulse variant"));
    }
    let blend_mode = combo(pass, "BLENDMODE", 9, name)?;
    if ![0, 9, 31].contains(&blend_mode) {
        return Err(unsupported(name, "pulse blend variant"));
    }
    let alpha = combo(pass, "PULSEALPHA", 0, name)?;
    let color = combo(pass, "PULSECOLOR", 1, name)?;
    if alpha > 1 || color > 1 {
        return Err(invalid(name, "pulse boolean combo outside zero or one"));
    }
    let values = &pass["constantshadervalues"];
    let low = number(values.get("frequencymin"), 0., props, name)?;
    let high = number(values.get("frequencymax"), 1., props, name)?;
    if low.fract() != 0. || high.fract() != 0. || low < 0. || high < low || high > 15. {
        return Err(invalid(
            name,
            "pulse frequency range outside ordered integer bands 0..15",
        ));
    }
    let bounds = vector(values.get("audiobounds"), [0.5, 1.], props, name)?;
    let exponent = number(values.get("audioexponent"), 1., props, name)?;
    let amount = number(values.get("audioamount"), 1., props, name)?;
    if bounds[0] >= bounds[1] || exponent < 0. || exponent > 4. || !(0. ..=2.).contains(&amount) {
        return Err(invalid(name, "pulse response parameters outside bounds"));
    }
    // A pass without `textures` overrides no slot: the pulse material binds
    // no mask by default (its slot 2 has no `default`), the same as `null`.
    let textures = optional_array(pass, "textures", name)?;
    let mask = textures
        .get(2)
        .filter(|v| !v.is_null())
        .map(|v| {
            let path = v
                .as_str()
                .ok_or_else(|| invalid(name, "pulse mask must be a texture name"))?;
            load_mask(assets, path, budget).map(Into::into)
        })
        .transpose()?;
    Ok(AudioPulse {
        mask_uv_scale: [1.; 2],
        mask,
        channel,
        frequencies: [low as usize, high as usize],
        bounds,
        exponent,
        amount,
        blend_mode,
        tints: [
            vector(values.get("tintlow"), [1.; 3], props, name)?,
            vector(values.get("tinthigh"), [1.; 3], props, name)?,
        ],
        pulse_alpha: alpha == 1,
        pulse_color: color == 1,
    })
}

/// JSON a sound object is read from.
#[derive(Clone, Copy)]
enum SoundSource {
    /// Authored scene: scripts still in place; the scene-wide analysis said
    /// whether a script controls this object (decision `audio/script-control-whole-scene-scripts`).
    Raw { script_controlled: bool },
    /// Plan-applied JSON without scripts; the plan defers script-controlled
    /// sounds after loading.
    ScriptFree,
}

/// Parses one visible sound object into its model and, when the scene
/// sound player plays it from load, its owned encoded ranges.
#[allow(clippy::too_many_arguments)]
fn sound(
    assets: &Assets,
    object: &Value,
    props: &Value,
    name: &str,
    total: &mut u64,
    tracks: &mut usize,
    cancel: Option<&AtomicBool>,
    source: SoundSource,
) -> Result<Option<(crate::SoundLayer, crate::SceneSound)>, ContentError> {
    let mode = match object.get("playbackmode") {
        None => "single",
        Some(value) => value
            .as_str()
            .ok_or_else(|| invalid(name, "sound playback mode must be a string"))?,
    };
    let playback_mode = match mode {
        "loop" => crate::SoundPlaybackMode::Loop,
        "single" => crate::SoundPlaybackMode::Single,
        "random" => crate::SoundPlaybackMode::Random,
        _ => return Err(unsupported(name, format!("sound playback mode {mode}"))),
    };
    // The sounds-only loader reads the raw scene: a script on a sound field
    // starts from its authored value, and later values reach playback through
    // the SceneScript sound seam (decision `audio/isoundlayer-api`). The full loader receives
    // script-free JSON from the plan; a script there stays a refusal.
    let authored = |key: &str| {
        if matches!(source, SoundSource::Raw { .. }) {
            resolved_value(object.get(key), props, Some(name))
        } else {
            object.get(key)
        }
    };
    let volume = number(authored("volume"), 1., props, name)?;
    if !(0.0..=MAX_SOUND_VOLUME as f32).contains(&volume) {
        return Err(invalid(
            name,
            format!("sound volume outside 0..{MAX_SOUND_VOLUME}"),
        ));
    }
    let start_silent = boolean(authored("startsilent"), false, props, name)?
        || (matches!(source, SoundSource::Raw { .. })
            && crate::sound_layer::gated_off_by_condition(object, props));
    let min_time = number(authored("mintime"), 0., props, name)?;
    let max_time = number(authored("maxtime"), min_time, props, name)?;
    if min_time < 0. || max_time < min_time || max_time > 86400. {
        return Err(invalid(
            name,
            "sound delay outside ordered 0..86400 seconds",
        ));
    }
    let names = array(object, "sound", name)?;
    let admitted_tracks = tracks
        .checked_add(names.len())
        .filter(|count| *count <= 8)
        .ok_or_else(|| invalid(name, "more than eight authored audio streams"))?;
    let mut loaded = Vec::with_capacity(names.len());
    for value in names {
        let path = value
            .as_str()
            .ok_or_else(|| invalid(name, "sound asset must be a string"))?;
        // Resolve an owned descriptor/range without reading encoded payload.
        // Include start-silent and deferred sources in admission: a playback
        // actor may start them later (decision `audio/deferred-layer-silent-warning`).
        let Some(source) = sound_step(cancel, path, || assets.media_range_optional(path))? else {
            // Wallpaper Engine shows the scene without the missing track. The
            // path is still validated; malformed or oversized sources stay errors.
            crate::warning::warn(path, "sound asset not found; the sound is skipped");
            continue;
        };
        let admitted_bytes = total
            .checked_add(source.len())
            .ok_or_else(|| invalid(path, "sound byte budget overflow"))?;
        if admitted_bytes > 256 << 20 {
            return Err(invalid(path, "scene encoded audio exceeds 256 MiB budget"));
        }
        loaded.push(crate::SceneSoundAsset {
            name: path.to_owned(),
            source,
        });
        *total = admitted_bytes;
    }
    *tracks = admitted_tracks;
    if loaded.is_empty() && !names.is_empty() {
        return Ok(None);
    }
    let id = object.get("id").and_then(Value::as_u64).unwrap_or(0);
    let label = object
        .get("name")
        .and_then(Value::as_str)
        .map(|label| label.chars().take(256).collect())
        .unwrap_or_default();
    // Random mode chooses among its tracks; several tracks in loop or single
    // mode are an ordered playlist the player does not implement yet.
    let deferred = if start_silent {
        None
    } else if matches!(
        source,
        SoundSource::Raw {
            script_controlled: true
        }
    ) {
        Some(crate::SoundDeferral::ScriptControlled)
    } else if loaded.len() > 1 && playback_mode != crate::SoundPlaybackMode::Random {
        Some(crate::SoundDeferral::Playlist)
    } else {
        None
    };
    // No warning here: an attached playback actor plays deferred layers; the
    // host warns only while none is attached (decision `audio/not-implemented-warning-until-actor`).
    let layer = crate::SoundLayer {
        id,
        name: label,
        tracks: loaded.iter().map(|asset| asset.name.clone()).collect(),
        mode: playback_mode,
        volume,
        start_silent,
        min_time,
        max_time,
        deferred,
    };
    let sound = crate::SceneSound {
        id,
        assets: loaded,
        volume,
        playback_mode,
        start_silent,
        min_time,
        max_time,
    };
    Ok(Some((layer, sound)))
}

const WATER_RIPPLE_NATIVE_STAGES: &[(&str, u64)] = &[
    ("waterripple.vert", 0xef5fcf0575faf9bc),
    ("waterripple.frag", 0xeeca18996ac33888),
];

fn water_ripple(
    assets: &Assets,
    effect: &Value,
    props: &Value,
    budget: &mut usize,
) -> Result<crate::WaterRipple, ContentError> {
    let name = "effects/waterripple/effect.json";
    if boolean(effect.get("visible"), true, props, name)? {
        for pass in array(effect, "passes", name)? {
            reject_native_texture_imports(pass, props, name)?;
        }
    }
    verify_shaders(assets, WATER_RIPPLE_NATIVE_STAGES)?;
    let definition = assets.json(name)?;
    let definitions = array(&definition, "passes", name)?;
    if definitions.len() != 1
        || definitions[0].get("target").is_some()
        || definitions[0].get("bind").is_some()
    {
        return Err(unsupported(name, "modified ripple graph"));
    }
    let material_name = text(&definitions[0], "material", name)?;
    let material = assets.json(material_name)?;
    let materials = array(&material, "passes", material_name)?;
    if materials.len() != 1
        || text(&materials[0], "shader", material_name)? != "effects/waterripple"
    {
        return Err(unsupported(name, "modified ripple material"));
    }
    reject_native_texture_imports(&materials[0], props, material_name)?;
    effect_material_state(&materials[0], material_name)?;
    if materials[0].get("textures")
        != Some(&serde_json::json!([
            null,
            null,
            "effects/waterripplenormal"
        ]))
        || materials[0].get("constantshadervalues").is_some()
    {
        return Err(unsupported(
            name,
            "modified ripple default textures/constants",
        ));
    }
    let passes = array(effect, "passes", name)?;
    if passes.len() != 1 || combo(&passes[0], "SPECULAR", 0, name)? != 0 {
        return Err(unsupported(name, "ripple pass or specular variant"));
    }
    let pass = &passes[0];
    let values = &pass["constantshadervalues"];
    let (mask, normal) = ripple_textures(assets, pass, budget)?;
    let result = crate::WaterRipple {
        mask: mask.into(),
        normal: normal.into(),
        animation_speed: number(values.get("animationspeed"), 0.15, props, name)?,
        scale: number(values.get("scale"), 1., props, name)?,
        scroll_speed: number(values.get("scrollspeed"), 0., props, name)?,
        direction: number(values.get("scrolldirection"), 0., props, name)?,
        ratio: number(values.get("ratio"), 1., props, name)?,
        strength: number(values.get("ripplestrength"), 0.1, props, name)?,
    };
    if !(0. ..=0.5).contains(&result.animation_speed)
        || !(0. ..=10.).contains(&result.scale)
        || !(0. ..=0.5).contains(&result.scroll_speed)
        || !(0. ..=10.).contains(&result.ratio)
        || !(0. ..=1.).contains(&result.strength)
    {
        return Err(invalid(name, "ripple values outside authored controls"));
    }
    Ok(result)
}

fn ripple_textures(
    assets: &Assets,
    pass: &Value,
    budget: &mut usize,
) -> Result<(DecodedImage, DecodedImage), ContentError> {
    let textures = pass.get("textures").and_then(Value::as_array);
    let name = |index: usize, default: &'static str| {
        textures
            .and_then(|v| v.get(index))
            .and_then(Value::as_str)
            .unwrap_or(default)
    };
    // Each decode receives only the remaining scene budget, including the first
    // retained texture before validating or allocating the second one. The mask
    // is sampled at the layer UV (cropped); the repeating normal map keeps storage.
    let mask = load_mask(assets, name(1, "util/white"), budget)?;
    let normal = load_texture(assets, name(2, "effects/waterripplenormal"), budget)?;
    Ok((mask, normal))
}

fn blend(pass: &Value, asset: &str) -> Result<BlendMode, ContentError> {
    match pass
        .get("blending")
        .and_then(Value::as_str)
        .unwrap_or("normal")
    {
        "normal" => Ok(BlendMode::Opaque),
        "translucent" => Ok(BlendMode::Translucent),
        "additive" => Ok(BlendMode::Additive),
        mode => Err(unsupported(asset, format!("material blending {mode}"))),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn object_alpha_detects_bindings_through_nested_values() {
        use serde_json::json;

        let at_limit =
            (0..super::MAX_BINDING_DEPTH).fold(json!(0), |value, _| json!({"value": value}));
        let over_limit = json!({"value": &at_limit});
        for (case, alpha, dynamic) in [
            ("plain opacity", json!(0), false),
            ("outer user", json!({"user":"opacity","value":0}), true),
            (
                "nested user",
                json!({"value":{"user":"opacity","value":0.5}}),
                true,
            ),
            (
                "nested script",
                json!({"value":{"script":"export function update(value) { return value; }","value":0}}),
                true,
            ),
            (
                "nested animation",
                json!({"value":{"animation":{},"value":0}}),
                true,
            ),
            (
                "nested values without bindings",
                json!({"value":{"value":0}}),
                false,
            ),
            (
                "null bindings",
                json!({"value":{"user":null,"script":null,"animation":null,"value":0}}),
                false,
            ),
            ("at the depth limit", at_limit, false),
            ("beyond the depth limit", over_limit, true),
        ] {
            assert_eq!(
                super::object_alpha_is_dynamic(&json!({"alpha": alpha})),
                dynamic,
                "{case}"
            );
        }
    }

    #[test]
    fn image_visibility_uses_the_nested_user_binding_fallback() {
        use serde_json::json;

        let image = json!({"image":"models/plain.json","visible":{
            "user":"missing_outer","value":{"user":"missing_inner","value":false}
        }});
        let (visible, warnings) = crate::collect_warnings(|| {
            super::boolean(
                image.get("visible"),
                true,
                &super::Value::Null,
                "scene.json",
            )
        });
        assert!(!visible.unwrap());
        assert_eq!(warnings.len(), 1);
        assert_eq!(
            warnings[0].message,
            "user property \"missing_outer\" is not defined; using the scene value"
        );
    }

    #[test]
    fn authored_host_color_preserves_rgba_independently_without_changing_texture_rgb_syntax() {
        use serde_json::json;
        let props = json!({"color":{"value":[0.5,0.75,0.25,0.5]}});
        assert_eq!(
            super::authored_color4(None, &props, "scene").unwrap(),
            [1.; 4]
        );
        for value in [json!("0.5 0.75 0.25"), json!([0.5, 0.75, 0.25])] {
            assert_eq!(
                super::authored_color4(Some(&value), &props, "scene").unwrap(),
                [0.5, 0.75, 0.25, 1.]
            );
        }
        for value in [
            json!("0.5 0.75 0.25 0.5"),
            json!([0.5, 0.75, 0.25, 0.5]),
            json!({"user":"color"}),
        ] {
            assert_eq!(
                super::authored_color4(Some(&value), &props, "scene").unwrap(),
                [0.5, 0.75, 0.25, 0.5]
            );
        }
        for value in [
            json!(1),
            json!("128 64 32"),
            json!([-0.1, 0., 1.]),
            json!([0., 1., 1.1]),
            json!([0., 1.]),
            json!([0., 1., 0., 1., 0.]),
            json!("NaN 1 1"),
            json!("inf 1 1"),
        ] {
            assert!(
                super::authored_color4(Some(&value), &props, "scene").is_err(),
                "{value}"
            );
        }
        // An undefined binding keeps the authored value, else the default (upstream).
        let (colors, warnings) = crate::collect_warnings(|| {
            [
                json!({"user":"missing","value":[0.5, 0.75, 0.25, 0.5]}),
                json!({"user":"missing"}),
            ]
            .map(|value| super::authored_color4(Some(&value), &props, "scene").unwrap())
        });
        assert_eq!(colors, [[0.5, 0.75, 0.25, 0.5], [1.; 4]]);
        assert_eq!(warnings.len(), 2);
        // The separate Texture parser still accepts its historical RGB shape.
        assert_eq!(
            super::vector::<3>(Some(&json!("128 64 32")), [1.; 3], &props, "scene").unwrap(),
            [128., 64., 32.]
        );
        assert!(
            super::vector::<3>(
                Some(&json!([0.5, 0.75, 0.25, 0.5])),
                [1.; 3],
                &props,
                "scene"
            )
            .is_err()
        );
    }
    #[test]
    fn signed_camera_influence_keeps_independent_amount_and_delay_bounds() {
        use serde_json::json;
        let props = json!({"influence":{"value":-0.51}});
        let general = json!({"cameraparallax":true,"cameraparallaxamount":0.5,
            "cameraparallaxdelay":0.1,"cameraparallaxmouseinfluence":{"user":"influence"}});
        let settings = super::scene_parallax(&general, &props, "scene.json")
            .unwrap()
            .unwrap();
        assert_eq!(settings.mouse_influence, -0.51);
        assert_eq!((settings.amount, settings.delay), (0.5, 0.1));
        for influence in [-64., -1., 0., 1., 64.] {
            let mut value = general.clone();
            value["cameraparallaxmouseinfluence"] = json!(influence);
            assert_eq!(
                super::scene_parallax(&value, &props, "scene.json")
                    .unwrap()
                    .unwrap()
                    .mouse_influence,
                influence
            );
        }
        for (key, value) in [
            ("cameraparallaxmouseinfluence", -64.01),
            ("cameraparallaxmouseinfluence", 64.01),
            ("cameraparallaxamount", -0.1),
            ("cameraparallaxdelay", -0.1),
            ("cameraparallaxamount", 64.1),
            ("cameraparallaxdelay", 64.1),
        ] {
            let mut bad = general.clone();
            bad[key] = json!(value);
            assert!(
                matches!(super::scene_parallax(&bad,&props,"scene.json"),Err(crate::ContentError::Invalid{asset,..}) if asset=="scene.json"),
                "{key}={value}"
            );
        }
    }

    use super::*;

    #[test]
    fn authored_base_extent_uses_explicit_size_then_model_and_refuses_unmeasured_defaults() {
        let props = serde_json::json!({"extent":{"value":"614 30"}});
        assert_eq!(
            base_extent(
                &serde_json::json!({"size":{"user":"extent"}}),
                &serde_json::json!({"width":"unused-invalid"}),
                &props,
                "scene",
                || Ok(None)
            )
            .unwrap(),
            [614, 30]
        );
        assert_eq!(
            base_extent(
                &serde_json::json!({}),
                &serde_json::json!({"width":2048,"height":1024}),
                &props,
                "scene",
                || Ok(None)
            )
            .unwrap(),
            [2048, 1024]
        );
        for (object, model) in [
            (serde_json::json!({}), serde_json::json!({})),
            (serde_json::json!({"size":[0,1]}), serde_json::json!({})),
            (serde_json::json!({"size":[8193,1]}), serde_json::json!({})),
            (serde_json::json!({"size":[1.5,2]}), serde_json::json!({})),
            (
                serde_json::json!({"size":{"script":"return [4,2]","value":[4,2]}}),
                serde_json::json!({}),
            ),
        ] {
            assert!(base_extent(&object, &model, &props, "scene", || Ok(None)).is_err());
        }
    }

    #[test]
    fn authored_base_without_any_size_takes_the_slot_zero_texture_extent() {
        let props = serde_json::json!({});
        let sized =
            |object, model| base_extent(&object, &model, &props, "scene", || Ok(Some([37, 512])));
        // Neither object size nor model dimensions: the texture decides.
        assert_eq!(
            sized(serde_json::json!({}), serde_json::json!({"autosize": true})).unwrap(),
            [37, 512]
        );
        // Any authored size still wins over the texture.
        assert_eq!(
            sized(serde_json::json!({"size": "4 4"}), serde_json::json!({})).unwrap(),
            [4, 4]
        );
        assert!(sized(serde_json::json!({}), serde_json::json!({"width": 8})).is_err());
        // A texture outside the profile is refused like any other size.
        assert!(
            base_extent(
                &serde_json::json!({}),
                &serde_json::json!({}),
                &props,
                "scene",
                || { Ok(Some([8193, 1])) }
            )
            .is_err()
        );
    }

    #[test]
    fn sound_step_observes_cancellation_before_and_after_the_actual_operation() {
        let cancel = AtomicBool::new(true);
        let mut calls = 0;
        let result = sound_step(Some(&cancel), "sound.bin", || {
            calls += 1;
            Ok(Vec::<u8>::new())
        });
        assert!(matches!(result, Err(ContentError::Cancelled { .. })));
        assert_eq!(calls, 0);
        cancel.store(false, Ordering::Release);
        let result = sound_step(Some(&cancel), "sound.bin", || {
            calls += 1;
            cancel.store(true, Ordering::Release);
            Ok(vec![1, 2, 3])
        });
        assert!(matches!(result, Err(ContentError::Cancelled { asset }) if asset == "sound.bin"));
        assert_eq!(
            calls, 1,
            "completed bytes must not escape after cancellation"
        );
        // Full visual loading does not acquire a new cancellation dependency.
        assert_eq!(sound_step(None, "sound.bin", || Ok(7)).unwrap(), 7);
    }

    #[test]
    fn global_bloom_resolves_properties_defaults_and_strength_above_ui_slider() {
        let props = serde_json::json!({"enabled":{"value":true},"strength":{"value":5.0},"threshold":{"value":0.88}});
        let general = serde_json::json!({"bloom":{"user":"enabled","value":false},"bloomstrength":{"user":"strength","value":1},"bloomthreshold":{"user":"threshold","value":0.5},"bloomhdrstrength":2.0});
        assert_eq!(
            scene_bloom(&general, &props, "scene").unwrap(),
            Some(crate::BloomSettings {
                strength: 5.0,
                threshold: 0.88
            })
        );
        assert_eq!(
            scene_bloom(&serde_json::json!({"bloom":true}), &props, "scene").unwrap(),
            Some(crate::BloomSettings {
                strength: 0.0,
                threshold: 0.0
            })
        );
        for disabled in [
            serde_json::json!({}),
            serde_json::json!({"bloom":false,"bloomstrength":{"script":"unused","value":999},"bloomthreshold":"unused"}),
        ] {
            assert_eq!(scene_bloom(&disabled, &props, "scene").unwrap(), None);
        }
    }
    #[test]
    fn global_bloom_rejects_active_scripts_wrong_types_and_finite_range_violations() {
        let props = serde_json::json!({});
        for general in [
            serde_json::json!({"bloom":{"value":true,"script":"x"}}),
            serde_json::json!({"bloom":true,"bloomstrength":{"value":1,"script":"x"}}),
            serde_json::json!({"bloom":true,"bloomthreshold":{"value":0.5,"script":"x"}}),
        ] {
            assert!(matches!(
                scene_bloom(&general, &props, "scene"),
                Err(ContentError::Unsupported { .. })
            ));
        }
        for general in [
            serde_json::json!({"bloom":17}),
            serde_json::json!({"bloom":true,"bloomstrength":-0.1}),
            serde_json::json!({"bloom":true,"bloomstrength":64.1}),
            serde_json::json!({"bloom":true,"bloomthreshold":1.1}),
            serde_json::json!({"bloom":true,"bloomthreshold":-0.1}),
            serde_json::json!({"bloom":true,"bloomstrength":1e100}),
            serde_json::json!({"bloom":true,"bloomthreshold":"0.5"}),
        ] {
            assert!(matches!(
                scene_bloom(&general, &props, "scene"),
                Err(ContentError::Invalid { .. })
            ));
        }
    }

    #[test]
    fn tint_source_is_generic_and_uses_effective_property_value() {
        let source = "export function update(v) { return [0.3, v.y, 0.7]; }";
        let effect = serde_json::json!({"visible":false,"passes":[{"combos":{"BLENDMODE":0},"constantshadervalues":{"color":{"value":"1 0 0","user":"scheme","script":source},"alpha":0.4}}]});
        let props = serde_json::json!({"scheme":{"value":"0.2 0.4 0.6"}});
        let (tint, owned) = tint_values(&effect, &props, "tint").unwrap();
        assert_eq!(owned.as_deref(), Some(source));
        assert_eq!(tint.color, [0.2, 0.4, 0.6]);
        assert_eq!(tint.alpha, 0.4);
        assert!(!tint.enabled);
        assert_eq!(tint.slot, None);
        assert_eq!(tint.blend_mode, 0);
    }

    #[test]
    fn tint_source_types_and_bounds_are_explicit() {
        let props = serde_json::json!({});
        for script in [
            serde_json::json!(true),
            serde_json::json!(17),
            serde_json::json!([]),
            serde_json::json!({}),
            serde_json::json!(""),
        ] {
            let effect = serde_json::json!({"passes":[{"combos":{"BLENDMODE":0},"constantshadervalues":{"color":{"value":"1 0 0","script":script}}}]});
            assert!(matches!(
                tint_values(&effect, &props, "tint"),
                Err(ContentError::Invalid { .. })
            ));
        }
        for color in [
            serde_json::json!("1 0 0"),
            serde_json::json!({"value":"1 0 0","script":null}),
        ] {
            let effect = serde_json::json!({"passes":[{"combos":{"BLENDMODE":0},"constantshadervalues":{"color":color}}]});
            assert!(tint_values(&effect, &props, "tint").unwrap().1.is_none());
        }
        let outside = serde_json::json!({"passes":[{"combos":{"BLENDMODE":0},"constantshadervalues":{"alpha":{"value":1,"script":"x"}}}]});
        assert!(matches!(
            tint_values(&outside, &props, "tint"),
            Err(ContentError::Unsupported { .. })
        ));
    }

    #[test]
    fn tint_omitted_blend_combo_resolves_the_authored_tint_default() {
        let effect = serde_json::json!({"passes":[{"constantshadervalues":{"color":"1 0 0"}}]});
        let (tint, _) = tint_values(&effect, &serde_json::json!({}), "tint").unwrap();
        assert_eq!(tint.blend_mode, 30);
        let hsl = serde_json::json!({"passes":[{"combos":{"BLENDMODE":26}}]});
        let (tint, _) = tint_values(&hsl, &serde_json::json!({}), "tint").unwrap();
        assert_eq!(tint.blend_mode, 26);
    }

    #[test]
    fn mixed_orders_plan_authored_source_metadata_without_reordering_native_effects() {
        let native = serde_json::json!({"file":"effects/tint/effect.json"});
        let authored = serde_json::json!({"file":"renamed-first-party-effect.json"});
        for effects in [
            serde_json::json!([native, authored]),
            serde_json::json!([authored, native]),
        ] {
            let object = serde_json::json!({"effects":effects});
            assert!(authored_requested(&object, &serde_json::json!({}), "image").unwrap());
            assert_eq!(object["effects"], effects);
        }
        let disabled = serde_json::json!({"effects":[
            {"file":"effects/tint/effect.json","visible":false},
            {"file":"renamed-first-party-effect.json"}
        ]});
        assert!(authored_requested(&disabled, &serde_json::json!({}), "image").unwrap());
    }

    /// 2866203962 shape: an audio pulse pass without `textures` binds no mask.
    #[test]
    fn absent_texture_overrides_are_empty_but_malformed_ones_are_invalid() {
        let pass = serde_json::json!({"constantshadervalues":{}});
        assert!(optional_array(&pass, "textures", "p").unwrap().is_empty());
        let null = serde_json::json!({"textures":null});
        assert!(optional_array(&null, "textures", "p").is_err());
        let listed = serde_json::json!({"textures":[null,null,"m"]});
        assert_eq!(optional_array(&listed, "textures", "p").unwrap().len(), 3);
    }

    #[test]
    fn property_animation_native_audio_pulse_reports_inactive_controls_once() {
        let objects = [serde_json::json!({
            "name": "Pulse layer",
            "effects": [{
                "file": "effects/pulse/effect.json",
                "passes": [{
                    "combos": {"AUDIOPROCESSING": 3},
                    "constantshadervalues": {
                        "amount": {"value": 1, "animation": {}},
                        "noiseamount": {"value": 0, "animation": {}},
                        "audioamount": {"value": 1, "animation": {}}
                    }
                }]
            }]
        })];
        let ((), warnings) = crate::collect_warnings(|| {
            drop(EffectAnimationDiagnostics {
                objects: &objects,
                asset: "scene.json",
                routes: std::collections::BTreeMap::from([(
                    (0, 0),
                    EffectAnimationRoute::NativeAudioPulse,
                )]),
                skipped_layers: std::collections::BTreeMap::new(),
                failed_hidden: BTreeSet::new(),
            });
        });
        assert_eq!(warnings.len(), 3, "{warnings:?}");
        for (key, reason) in [
            (
                "amount",
                "Pulse reads this constant only when AUDIOPROCESSING is 0",
            ),
            (
                "noiseamount",
                "Pulse reads this constant only when AUDIOPROCESSING is 0",
            ),
            ("audioamount", "native effect uses static parameters"),
        ] {
            assert_eq!(
                warnings
                    .iter()
                    .filter(|warning| {
                        warning.asset == "Pulse layer"
                            && warning
                                .message
                                .contains(&format!("constantshadervalues.{key}: {reason}"))
                    })
                    .count(),
                1,
                "{warnings:?}"
            );
        }
    }

    #[test]
    fn non_audio_pulse_preparation_and_source_copy_share_winning_override() {
        let props = serde_json::json!({});
        for (combos, expected) in [
            (
                serde_json::json!({"AUDIOPROCESSING":0}),
                EffectPreparation::Authored,
            ),
            (
                serde_json::json!({"AUDIOPROCESSING":1}),
                EffectPreparation::Native,
            ),
            (serde_json::json!({}), EffectPreparation::Native),
            // SourceProgram sorts each map before the frontend folds keys.
            (
                serde_json::json!({"AUDIOPROCESSING":0,"audioprocessing":1}),
                EffectPreparation::Native,
            ),
            (
                serde_json::json!({"AUDIOPROCESSING":1,"audioprocessing":0}),
                EffectPreparation::Authored,
            ),
            (
                serde_json::json!({"AUDIOPROCESSING":"0"}),
                EffectPreparation::Native,
            ),
        ] {
            let effect = serde_json::json!({"file":"effects/pulse/effect.json","passes":[{"combos":combos}]});
            assert_eq!(
                effect_preparation(&effect, &props, "scene").unwrap(),
                expected
            );
            let object = serde_json::json!({"effects":[effect]});
            assert_eq!(
                authored_requested(&object, &props, "scene").unwrap(),
                expected == EffectPreparation::Authored
            );
        }
        let disabled = serde_json::json!({"effects":[{"visible":false,"file":"effects/pulse/effect.json","passes":[{"combos":{"AUDIOPROCESSING":0}}]}]});
        assert!(!authored_requested(&disabled, &props, "scene").unwrap());
        let multiple = serde_json::json!({"file":"effects/pulse/effect.json","passes":[{"combos":{"AUDIOPROCESSING":0}},{}]});
        assert_eq!(
            effect_preparation(&multiple, &props, "scene").unwrap(),
            EffectPreparation::Native
        );
    }

    #[test]
    fn ripple_second_texture_exceeding_remaining_budget_fails_before_payload_decode() {
        let root = std::env::temp_dir().join(format!(
            "wlr-ripple-budget-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(root.join("materials")).unwrap();
        let mut texture = b"TEXV0005\0TEXI0001\0".to_vec();
        for n in [0u32, 2, 2, 1, 2, 1, 0] {
            texture.extend_from_slice(&n.to_le_bytes());
        }
        texture.extend_from_slice(b"TEXB0002\0");
        for n in [1u32, 1, 2, 1, 0, 0, 8] {
            texture.extend_from_slice(&n.to_le_bytes());
        }
        texture.extend_from_slice(&[255; 8]);
        std::fs::write(root.join("materials/mask.tex"), &texture).unwrap();
        // A header with no container/payload would yield a truncation error if
        // decoding progressed beyond the dimensions rather than enforcing budget.
        std::fs::write(root.join("materials/normal.tex"), &texture[..42]).unwrap();
        let limits = Limits {
            scene_decoded_bytes: 12,
            decoded_bytes: 128,
            ..Limits::default()
        };
        let assets = Assets::open(&root, None, limits).unwrap();
        let pass = serde_json::json!({"textures":[null,"mask","normal"]});
        let mut used = 0;
        let error = ripple_textures(&assets, &pass, &mut used).unwrap_err();
        assert_eq!(used, 8, "first retained texture consumes the shared budget");
        assert!(
            matches!(error,ContentError::Invalid{asset,reason} if asset=="materials/normal.tex" && reason=="decoded image exceeds byte limit (requested RGBA bytes: 8, effective asset cap: 4) (scene used: 8, scene cap: 12, original asset cap: 128)"),
            "second image must fail at dimension preflight"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn source_identity_normalizes_crlf_but_rejects_lone_cr_return_asi_change() {
        let source = b"function update(value) {\n    return value;\n}\n";
        let known = [fingerprint(source)];
        let crlf = b"function update(value) {\r\n    return value;\r\n}\r\n";
        for canonical in [source.as_slice(), crlf.as_slice()] {
            verify_identity(
                canonical,
                &known,
                "script",
                "unrecognized SceneScript color program",
            )
            .unwrap();
        }
        let asi_change = b"function update(value) {\n    return \rvalue;\n}\n";
        assert!(matches!(
            verify_identity(
                asi_change,
                &known,
                "script",
                "unrecognized SceneScript color program"
            ),
            Err(ContentError::Unsupported { .. })
        ));
    }

    #[test]
    fn blur_requires_horizontal_then_vertical_with_matching_known_kernel() {
        for kernel in 0..=2 {
            let horizontal = serde_json::json!({"combos":{"KERNEL":kernel,"VERTICAL":0}});
            let vertical = serde_json::json!({"combos":{"KERNEL":kernel,"VERTICAL":1}});
            assert_eq!(
                blur_variant(&horizontal, &vertical, "blur").unwrap(),
                kernel
            );
            for invalid_direction in [1, 2, u32::MAX] {
                let changed =
                    serde_json::json!({"combos":{"KERNEL":kernel,"VERTICAL":invalid_direction}});
                assert!(matches!(
                    blur_variant(&changed, &vertical, "blur"),
                    Err(ContentError::Unsupported { .. })
                ));
            }
            for invalid_direction in [0, 2, u32::MAX] {
                let changed =
                    serde_json::json!({"combos":{"KERNEL":kernel,"VERTICAL":invalid_direction}});
                assert!(matches!(
                    blur_variant(&horizontal, &changed, "blur"),
                    Err(ContentError::Unsupported { .. })
                ));
            }
        }
        assert_eq!(
            blur_variant(&serde_json::json!({}), &serde_json::json!({}), "blur").unwrap(),
            1
        );
        assert!(matches!(
            blur_variant(
                &serde_json::json!({"combos":{"KERNEL":3}}),
                &serde_json::json!({}),
                "blur"
            ),
            Err(ContentError::Unsupported { .. })
        ));
        assert!(matches!(
            blur_variant(
                &serde_json::json!({"combos":{"KERNEL":0}}),
                &serde_json::json!({"combos":{"KERNEL":1}}),
                "blur"
            ),
            Err(ContentError::Unsupported { .. })
        ));
    }
}
