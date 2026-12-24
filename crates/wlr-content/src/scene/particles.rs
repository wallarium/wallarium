//! Bounded sprite particle parsing, independent of the graphics device.

use serde_json::Value;

use super::{
    array, blend, boolean, check_preparation, first_texture, integer, number, particle_flags,
    range, text, unless_interrupted, vector,
};
use crate::assets::{Assets, validate_name};
use crate::particle_atlas::is_spritesheet;
use crate::shader::model::Comparison;
use crate::shader::native::{NativeMatch, NativeRequest, NativeShader};
use crate::{
    BlendMode, ContentError, ParticleAlpha, ParticleAlphaChange, ParticleAlphaComposition,
    ParticleAlphaOscillation, ParticleAngularMotion, ParticleBlend, ParticleColorChange,
    ParticleControlPointAttract, ParticleControlPoints, ParticleEmitterShape, ParticleEventChild,
    ParticlePlacement, ParticleSizeChange, ParticleSizeOscillation, ParticleSystem, ParticleTrail,
    ParticleTurbulence, ParticleTurbulentVelocity, SceneLoadOptions, invalid, unsupported,
};

mod placement;

#[cfg(test)]
mod drag_tests;
#[cfg(test)]
mod tests;

const MAX_SYSTEMS: usize = 64;
const MAX_CHILD_DEPTH: usize = 8;
const MAX_SIZE_CHANGES: usize = 64;
const MAX_CONTROL_POINTS: usize = crate::PARTICLE_CONTROL_POINTS;
// Existing maximum half-size: endpoint1e6 * layer size1e6 / 2.
const MAX_HALF_SIZE: f64 = 500_000_000_000.;
// Shared finite ceiling of nonnegative opacity/RGB multipliers.
const MAX_LAYER_MULTIPLIER: f64 = 1_000_000.;
// genericparticle exposes overbright as a 0..5 slider; accept a wider finite range.
const MAX_OVERBRIGHT: f64 = 64.;

fn alpha_multiplier(instance: &Value, props: &Value, asset: &str) -> Result<f32, ContentError> {
    let Some(value) = super::resolved(instance.get("alpha"), props, asset)? else {
        return Ok(1.);
    };
    if value.get("script").is_some_and(|script| !script.is_null()) {
        return Err(unsupported(asset, "numeric script"));
    }
    let value = value
        .as_f64()
        .filter(|value| value.is_finite())
        .ok_or_else(|| invalid(asset, "particle instance alpha must be a finite number"))?;
    if value < 0. {
        return Err(invalid(
            asset,
            "particle instance alpha must be nonnegative",
        ));
    }
    // Opacity above one is authored (e.g. 2 or 5) and brightens soft sprite
    // edges: the shaded fragment is clamped by the UNORM target, as in GL.
    if value > MAX_LAYER_MULTIPLIER {
        return Err(invalid(asset, "particle instance alpha outside 0..1000000"));
    }
    Ok(value as f32)
}

/// The layer's Particle Instance settings (documented `IParticleSystemInstance`),
/// applied once at every node of the static graph. Of them event children take the
/// speed alone (decision `particles/layer-speed-reaches-event-children`).
#[derive(Clone, Copy, Debug)]
struct LayerModifiers {
    alpha: f32,
    lifetime: f32,
    /// Factor of every emitter's `rate`; bursts and `maxcount` ignore it.
    count: f32,
    /// Playback rate: the clock of the whole system.
    rate: f32,
    /// Factor of velocities and forces, not of angles or time.
    speed: f32,
    size: f32,
    /// Instance colour, which replaces the colour the system would draw.
    color: Option<[f32; 3]>,
    brightness: f32,
    /// Layer `controlpointN` offsets replacing the definition's authored offsets.
    control_points: [Option<[f32; 3]>; MAX_CONTROL_POINTS],
}

fn instance_modifiers(
    instance: &Value,
    props: &Value,
    asset: &str,
) -> Result<LayerModifiers, ContentError> {
    if !instance.is_null() && !instance.is_object() {
        return Err(invalid(
            asset,
            "particle instanceoverride must be an object or null",
        ));
    }
    for key in instance
        .as_object()
        .into_iter()
        .flat_map(|value| value.keys())
    {
        if !matches!(
            key.as_str(),
            "id" | "enabled"
                | "alpha"
                | "lifetime"
                | "count"
                | "rate"
                | "speed"
                | "size"
                | "color"
                | "colorn"
                | "brightness"
        ) && control_point_override(key).is_none()
        {
            return Err(unsupported(
                asset,
                format!("particle instance modifier {key}"),
            ));
        }
    }
    // `colorn` is the normalized override; the legacy `color` key stores the
    // same colour in 0..255 units (port policy: colorn wins when both exist).
    let authored = |key| instance.get(key).filter(|value| !value.is_null());
    let color = if let Some(colorn) = authored("colorn") {
        Some(vector(Some(colorn), [1.; 3], props, asset)?)
    } else if let Some(color) = authored("color") {
        Some(vector(Some(color), [255.; 3], props, asset)?.map(|value| value / 255.))
    } else {
        None
    };
    let brightness = number(instance.get("brightness"), 1., props, asset)?;
    if !brightness.is_finite() || !(0. ..=MAX_LAYER_MULTIPLIER as f32).contains(&brightness) {
        return Err(invalid(
            asset,
            "particle instance brightness outside 0..1000000",
        ));
    }
    let modifiers = LayerModifiers {
        alpha: alpha_multiplier(instance, props, asset)?,
        lifetime: number(instance.get("lifetime"), 1., props, asset)?,
        count: number(instance.get("count"), 1., props, asset)?,
        rate: number(instance.get("rate"), 1., props, asset)?,
        speed: number(instance.get("speed"), 1., props, asset)?,
        size: number(instance.get("size"), 1., props, asset)?,
        color,
        brightness,
        control_points: control_point_overrides(instance, props, asset)?,
    };
    if modifiers.lifetime <= 0. {
        return Err(invalid(
            asset,
            "particle instance lifetime must be positive",
        ));
    }
    if modifiers.rate < 0. {
        return Err(invalid(
            asset,
            "particle instance playback rate must be nonnegative",
        ));
    }
    if modifiers.rate > crate::PARTICLE_MAX_PLAYBACK_RATE {
        return Err(unsupported(
            asset,
            format!(
                "particle instance playback rate {} above {}",
                modifiers.rate,
                crate::PARTICLE_MAX_PLAYBACK_RATE
            ),
        ));
    }
    Ok(modifiers)
}

pub(super) type ChildReference<'a> = (&'a str, Option<(crate::ParticleEventTrigger, f32, u32)>);
/// Concurrent child systems of one event record (`maxcount`); the aggregate
/// node and particle budgets below bound the expanded graph.
const MAX_EVENT_SLOTS: f32 = 1024.;

pub(super) fn child_reference<'a>(
    child: &'a Value,
    props: &Value,
    asset: &str,
) -> Result<ChildReference<'a>, ContentError> {
    let object = child
        .as_object()
        .ok_or_else(|| invalid(asset, "particle child must be an object"))?;
    for key in object.keys() {
        if !matches!(
            key.as_str(),
            "id" | "particle"
                | "name"
                | "type"
                | "probability"
                | "origin"
                | "angles"
                | "scale"
                | "maxcount"
                | "controlpointstartindex"
                | "setcontrolpoints"
                | "flags"
        ) {
            return Err(unsupported(asset, format!("particle child field {key}")));
        }
    }
    let kind = child.get("type").map_or(Ok("static"), |value| {
        value
            .as_str()
            .ok_or_else(|| invalid(asset, "particle child type must be a string"))
    })?;
    let trigger = match kind {
        "static" => None,
        "eventdeath" => Some(crate::ParticleEventTrigger::Death),
        "eventspawn" => Some(crate::ParticleEventTrigger::Spawn),
        "eventfollow" => Some(crate::ParticleEventTrigger::Follow),
        _ => return Err(unsupported(asset, format!("particle child type {kind}"))),
    };
    let probability = number(child.get("probability"), 1., props, asset)?;
    let count = number(child.get("maxcount"), 20., props, asset)?;
    if kind == "static" {
        for (key, value, default) in [("probability", probability, 1.), ("maxcount", count, 20.)] {
            if value != default {
                return Err(unsupported(asset, format!("particle static child {key}")));
            }
        }
    } else if !(0. ..=1.).contains(&probability)
        || count.fract() != 0.
        || !(1. ..=MAX_EVENT_SLOTS).contains(&count)
    {
        return Err(invalid(
            asset,
            "particle child probability/count outside finite bounds",
        ));
    }
    if number(child.get("controlpointstartindex"), 0., props, asset)? != 0. {
        return Err(unsupported(
            asset,
            if kind == "static" {
                "particle static child controlpointstartindex"
            } else {
                "event child controlpoint inheritance"
            },
        ));
    }
    if number(child.get("flags"), 0., props, asset)? != 0. {
        return Err(unsupported(asset, "particle child nondefault flags"));
    }
    if boolean(child.get("setcontrolpoints"), false, props, asset)? {
        return Err(unsupported(
            asset,
            "particle child control point inheritance",
        ));
    }
    let selector = |key| -> Result<Option<&str>, ContentError> {
        child
            .get(key)
            .map(|value| {
                value
                    .as_str()
                    .ok_or_else(|| invalid(asset, format!("particle child {key} must be a string")))
            })
            .transpose()
            .map(|value| value.filter(|value| !value.is_empty()))
    };
    let particle = selector("particle")?;
    let name = selector("name")?;
    if particle
        .zip(name)
        .is_some_and(|(particle, name)| particle != name)
    {
        return Err(invalid(asset, "conflicting particle child selectors"));
    }
    let name = particle
        .or(name)
        .ok_or_else(|| invalid(asset, "missing particle child reference"))?;
    validate_name(name)?;
    Ok((
        name,
        trigger.map(|trigger| (trigger, probability, count as u32)),
    ))
}

/// Emission of an emitter without `rate` and `distancemax`, as upstream: the
/// engine's own presets omit them (`dust_motes_0`, `ember_small`).
const DEFAULT_RATE: f32 = 10.;
const DEFAULT_DISTANCE: f32 = 256.;
/// An emitter spreads over the plane of the scene unless it says otherwise. Depth
/// would not show in a flat scene, but the forces would: a point of attraction
/// measures it, and neighbours on the screen would drift apart in the turbulence.
const DEFAULT_DIRECTIONS: [f32; 3] = [1., 1., 0.];

fn box_shape(
    emitter: &Value,
    props: &Value,
    asset: &str,
) -> Result<ParticleEmitterShape, ContentError> {
    for key in emitter
        .as_object()
        .into_iter()
        .flat_map(|value| value.keys())
    {
        if !matches!(
            key.as_str(),
            "name"
                | "id"
                | "distancemin"
                | "distancemax"
                | "directions"
                | "origin"
                | "rate"
                | "sign"
                | "flags"
                | "controlpoint"
                | "delay"
                | "duration"
                | "instantaneous"
        ) && !AUDIO_RESPONSE_KEYS.contains(&key.as_str())
        {
            return Err(unsupported(asset, format!("particle box emitter {key}")));
        }
    }
    if vector(emitter.get("sign"), [0.; 3], props, asset)? != [0.; 3] {
        return Err(unsupported(asset, "particle box emitter hemisphere sign"));
    }
    let distance_min = vector(emitter.get("distancemin"), [0.; 3], props, asset)?;
    let distance_max = vector(
        emitter.get("distancemax"),
        [DEFAULT_DISTANCE, DEFAULT_DISTANCE, 0.],
        props,
        asset,
    )?;
    if distance_min
        .iter()
        .chain(&distance_max)
        .any(|value| !(0. ..=1_000_000.).contains(value))
    {
        return Err(invalid(
            asset,
            "particle box distances outside nonnegative bounded range",
        ));
    }
    Ok(ParticleEmitterShape::Box {
        distance_min,
        distance_max,
    })
}

/// The native particle path must compute what the resolved shader computes in
/// the variant the engine would select for this system.
fn check_native_shader(
    assets: &Assets,
    pass: &Value,
    props: &Value,
    asset: &str,
    system: &ParticleVariant,
    options: Option<&SceneLoadOptions<'_>>,
) -> Result<(), ContentError> {
    let shader = NativeShader::Particle;
    match native_request(assets, pass, props, asset, system, options)?.settle(options)? {
        NativeMatch::Same => Ok(()),
        NativeMatch::Different(difference) => Err(unsupported(
            asset,
            format!(
                "particle shader {} differs from its native implementation ({difference})",
                shader.name()
            ),
        )),
        NativeMatch::Unverified => Err(unsupported(shader.name(), super::UNVERIFIED_SHADER)),
    }
}

/// The request [`check_native_shader`] settles for this system.
fn native_request(
    assets: &Assets,
    pass: &Value,
    props: &Value,
    asset: &str,
    system: &ParticleVariant,
    options: Option<&SceneLoadOptions<'_>>,
) -> Result<NativeRequest, ContentError> {
    let textures = crate::shader::input::texture_names(pass, props)
        .map_err(|error| invalid(asset, error.to_string()))?;
    let format = |slot| match textures.get(&slot) {
        Some(name) => {
            let path = crate::texture::asset_path(name);
            let head = assets.read_head(&path)?;
            crate::texture::read_texture_storage(&head, &path, assets.limits)
                .map(|storage| Value::from(storage.format))
        }
        None => Ok(Value::from(0)),
    };
    let (sprite_format, normal_format, set) = (format(0)?, format(1)?, Value::from(1));
    let mut combos = crate::shader::input::layered_combos(pass.get("combos"), None);
    for (name, selected) in [
        ("SPRITESHEET", system.atlas),
        ("SPRITESHEETBLEND", system.atlas && system.frame_blend),
        ("THICKFORMAT", system.atlas || system.trail),
        ("TRAILRENDERER", system.trail),
        ("NORMALMAP", system.refraction && textures.contains_key(&1)),
    ] {
        if selected {
            combos.insert(name.to_owned(), &set);
        }
    }
    combos.insert("TEX0FORMAT".to_owned(), &sprite_format);
    if system.refraction && textures.contains_key(&1) {
        combos.insert("TEX1FORMAT".to_owned(), &normal_format);
    }
    let shader = NativeShader::Particle;
    shader.request(assets, shader.name(), &combos, &textures, options)
}

/// What the engine derives from a system when it selects shader combos.
struct ParticleVariant {
    atlas: bool,
    frame_blend: bool,
    trail: bool,
    refraction: bool,
}

impl ParticleVariant {
    /// `flags` of the system definition, `pass` the one material pass.
    fn new(flags: u32, atlas: bool, trail: bool, pass: &Value) -> Self {
        Self {
            atlas,
            // Flag 2 is "No frame blending".
            frame_blend: flags & 2 == 0,
            trail,
            refraction: requests_refraction(pass),
        }
    }
}

fn atlas_material_state(pass: &Value, asset: &str) -> Result<(), ContentError> {
    particle_material_state(pass, asset, false)
}
/// Prewarm bound of a continuous `eventspawn` child (decision `particles/eventspawn-continuous-child`).
const MAX_EVENT_PREWARM: f32 = 1.;

/// Bound of `ui_editor_properties_refract_amount` (decision `particles/refraction-wider-support`).
pub(crate) const MAX_REFRACT_AMOUNT: f64 = 8.;

/// `[COMBO]` defaults of `genericparticle.frag`. A combo that selects other
/// math still fails [`check_native_shader`], so the table only admits spellings.
const GENERICPARTICLE_COMBO_DEFAULTS: [(&str, i64); 8] = [
    ("LIGHTING", 0),
    ("DOUBLESIDEDLIGHTING", 0),
    ("FOG", 1),
    ("REFRACT", 0),
    ("CUTOUT", 0),
    ("AMBIENTLIGHTING", 1),
    ("SOFTBLENDING", 0),
    ("DEPTHOFFSET", 0),
];

fn is_genericparticle_combo_default(name: &str, value: &Value) -> bool {
    GENERICPARTICLE_COMBO_DEFAULTS
        .iter()
        .any(|&(combo, default)| combo == name && value.as_i64() == Some(default))
}

fn particle_material_state(
    pass: &Value,
    asset: &str,
    refraction: bool,
) -> Result<(), ContentError> {
    for (key, expected) in [
        ("cullmode", "nocull"),
        ("depthtest", "disabled"),
        ("depthwrite", "disabled"),
    ] {
        // Back-face culling never removes a camera-facing sprite; systems that
        // can turn sprites away (X/Y rotation) are refused after initializers.
        if key == "cullmode" && pass.get(key).and_then(Value::as_str) == Some("normal") {
            continue;
        }
        if pass.get(key).and_then(Value::as_str) != Some(expected) {
            return Err(unsupported(
                asset,
                format!("particle atlas material {key} outside explicit {expected} profile"),
            ));
        }
    }
    if let Some(combos) = pass.get("combos").filter(|v| !v.is_null()) {
        let combos = combos
            .as_object()
            .ok_or_else(|| invalid(asset, "particle atlas combos must be an object"))?;
        // A combo spelled at its shader default selects nothing (decision
        // `particles/combo-default-inactive`); unknown names stay active.
        let mut active = combos
            .iter()
            .filter(|(name, value)| !is_genericparticle_combo_default(name, value));
        if if refraction {
            !matches!(
                (active.next(), active.next()),
                (Some((name, value)), None) if name.as_str() == "REFRACT" && value.as_i64() == Some(1)
            )
        } else {
            active.next().is_some()
        } {
            return Err(unsupported(
                asset,
                "particle atlas authored combos (including blended/lighting/refraction variants)",
            ));
        }
    }
    if let Some(constants) = pass.get("constantshadervalues").filter(|v| !v.is_null()) {
        let constants = constants
            .as_object()
            .ok_or_else(|| invalid(asset, "particle atlas constants must be an object"))?;
        for (name, value) in constants {
            if name == "ui_editor_properties_refract_amount" {
                let amount = value
                    .as_f64()
                    .ok_or_else(|| invalid(asset, "particle refract amount must be numeric"))?;
                // Without REFRACT the shader never declares this constant: it is
                // inert (like constants of other disabled combos), but still bounded.
                // The editor slider spans -1..1; typed values beyond it occur
                // (3047405322 halo_1_1: 2). Bounded displacement (decision `particles/refraction-wider-support`).
                if !(-MAX_REFRACT_AMOUNT..=MAX_REFRACT_AMOUNT).contains(&amount) {
                    return Err(invalid(asset, "particle refract amount outside -8..8"));
                }
                continue;
            }
            // Overbright is a plain RGB multiplier, folded into the layer color.
            if name != "ui_editor_properties_overbright"
                || !value
                    .as_f64()
                    .is_some_and(|value| (0. ..=MAX_OVERBRIGHT).contains(&value))
            {
                return Err(unsupported(
                    asset,
                    format!("particle atlas constant {name} outside fixed default profile"),
                ));
            }
        }
    }
    // Trailing null slots are unbound editor entries (e.g. an emptied normal
    // slot with REFRACT 0) and select nothing; inner null slots stay refused.
    if pass
        .get("textures")
        .and_then(Value::as_array)
        .map(|slots| {
            let bound = slots.iter().rposition(|slot| !slot.is_null());
            bound.map_or(0, |last| last + 1)
        })
        .is_none_or(|bound| {
            // Refraction: a normal slot is optional (decision `particles/refraction-atlas-no-normal`).
            !(1..=if refraction { 2 } else { 1 }).contains(&bound)
        })
    {
        return Err(unsupported(
            asset,
            "particle atlas requires exactly one source texture",
        ));
    }
    Ok(())
}

/// Ropetrail history resolution: one sample per 60 Hz frame (port policy).
const TRAIL_SAMPLES_PER_SECOND: f32 = 60.;

enum Renderer {
    Sprite(crate::ParticleOrientation),
    Trail(ParticleTrail),
    Rope(crate::ParticleRope),
}

fn parse_renderer(renderer: &Value, props: &Value, name: &str) -> Result<Renderer, ContentError> {
    let keys = |allowed: &[&str]| -> Result<(), ContentError> {
        for key in renderer
            .as_object()
            .into_iter()
            .flat_map(|value| value.keys())
        {
            if !allowed.contains(&key.as_str()) {
                return Err(unsupported(
                    name,
                    format!("particle {} {key}", text(renderer, "name", name)?),
                ));
            }
        }
        Ok(())
    };
    Ok(match text(renderer, "name", name)? {
        "rope" => {
            keys(&["name", "id", "subdivision"])?;
            let subdivision = number(renderer.get("subdivision"), 1., props, name)?;
            if subdivision.fract() != 0.
                || !(0. ..=crate::ParticleRope::MAX_SUBDIVISION as f32).contains(&subdivision)
            {
                return Err(invalid(name, "particle rope subdivision outside 0..16"));
            }
            Renderer::Rope(crate::ParticleRope::Chain {
                subdivision: subdivision as u32,
            })
        }
        "ropetrail" => {
            keys(&["name", "id", "length"])?;
            let length = number(renderer.get("length"), 0.05, props, name)?;
            if !length.is_finite() || !(0. ..=10.).contains(&length) || length == 0. {
                return Err(invalid(
                    name,
                    "particle ropetrail length outside (0,10] seconds",
                ));
            }
            Renderer::Rope(crate::ParticleRope::Trail {
                length,
                segments: ((length * TRAIL_SAMPLES_PER_SECOND).ceil() as u32)
                    .clamp(1, crate::ParticleRope::MAX_TRAIL_SEGMENTS),
            })
        }
        "sprite" => {
            keys(&["name", "id", "orientation", "axis", "flags"])?;
            let orientation = renderer
                .get("orientation")
                .filter(|value| !value.is_null())
                .map_or(Ok("screen"), |value| {
                    value.as_str().ok_or_else(|| {
                        invalid(name, "particle sprite orientation must be a string")
                    })
                })?;
            // Bit 0 is the documented renderer Worldspace toggle; others are unknown.
            let flags = renderer
                .get("flags")
                .filter(|value| !value.is_null())
                .map_or(Ok(0), |value| {
                    value
                        .as_u64()
                        .ok_or_else(|| invalid(name, "particle sprite flags must be an integer"))
                })?;
            if flags & !1 != 0 {
                return Err(unsupported(
                    name,
                    format!("particle sprite flags {flags:#x}"),
                ));
            }
            let world = flags & 1 != 0;
            let axis = || -> Result<[f32; 3], ContentError> {
                let axis = vector(renderer.get("axis"), [0., 0., 1.], props, name)?;
                if axis.iter().any(|v| !v.is_finite()) || axis == [0.; 3] {
                    return Err(invalid(
                        name,
                        "particle sprite axis must be a nonzero vector",
                    ));
                }
                Ok(axis)
            };
            Renderer::Sprite(match orientation {
                "screen" => crate::ParticleOrientation::Screen { world },
                "upright" if world => crate::ParticleOrientation::UprightInScene,
                "upright" => crate::ParticleOrientation::Upright { axis: axis()? },
                "fixed" => crate::ParticleOrientation::Fixed {
                    axis: axis()?,
                    world,
                },
                other => {
                    return Err(unsupported(
                        name,
                        format!("particle sprite orientation {other}"),
                    ));
                }
            })
        }
        "spritetrail" => {
            for key in renderer
                .as_object()
                .into_iter()
                .flat_map(|value| value.keys())
            {
                if !matches!(
                    key.as_str(),
                    "name" | "id" | "length" | "minlength" | "maxlength"
                ) {
                    return Err(unsupported(name, format!("particle spritetrail {key}")));
                }
            }
            // The editor stores an unset stretch bound as null: the default.
            let field = |key| renderer.get(key).filter(|value| !value.is_null());
            let trail = ParticleTrail {
                length: number(field("length"), 0.05, props, name)?,
                min_length: number(field("minlength"), 0., props, name)?,
                max_length: number(field("maxlength"), 10., props, name)?,
            };
            if !trail.is_valid() {
                return Err(invalid(
                    name,
                    "particle spritetrail requires finite ordered nonnegative stretch",
                ));
            }
            Renderer::Trail(trail)
        }
        _ => {
            return Err(unsupported(
                name,
                "particle renderer other than sprite, spritetrail, rope or ropetrail",
            ));
        }
    })
}

/// Whether a material TEX is a spritesheet (flag 4).
fn tex_is_spritesheet(assets: &Assets, texture_name: &str) -> Result<bool, ContentError> {
    let path = format!("materials/{texture_name}.tex");
    is_spritesheet(&assets.read_head(&path)?, &path)
}

/// The normal map of a refractive material as RGBA8 with X in alpha, Y in green
/// and the displacement mask in red, whatever the TEX stores.
fn refraction_normal(
    assets: &Assets,
    texture_name: &str,
    budget: &mut usize,
    options: Option<&SceneLoadOptions<'_>>,
) -> Result<crate::ParticleNormalMap, ContentError> {
    const TEX_RG88: u32 = 8;
    let path = format!("materials/{texture_name}.tex");
    check_preparation(options, &path)?;
    let bytes = assets.read(&path)?;
    let format = crate::texture::read_texture_storage(&bytes, &path, assets.limits)?.format;
    let encoding = match format {
        0 | TEX_RG88 => crate::NormalEncoding::Uncompressed,
        // BC3, BC2 and BC1.
        4 | 6 | 7 => crate::NormalEncoding::BlockCompressed,
        other => {
            return Err(unsupported(
                &path,
                format!("particle refraction normal in TEX format {other}"),
            ));
        }
    };
    let mut limits = assets.limits;
    limits.decoded_bytes = limits
        .decoded_bytes
        .min(limits.scene_decoded_bytes.saturating_sub(*budget));
    let mut texture = crate::texture::decode_material_texture(&bytes, &path, limits)?;
    if texture.info.logical != texture.info.storage {
        return Err(unsupported(&path, "padded particle refraction normal"));
    }
    if format == TEX_RG88 {
        // The engine reads X from green, Y from red and the mask from the
        // absent alpha, which samples as one.
        for texel in texture
            .mips
            .iter_mut()
            .flat_map(|mip| mip.bytes.as_chunks_mut::<4>().0)
        {
            *texel = [255, texel[0], 0, texel[1]];
        }
    }
    let size = texture
        .mips
        .iter()
        .try_fold(0usize, |sum, mip| sum.checked_add(mip.bytes.len()))
        .ok_or_else(|| invalid(&path, "particle normal byte charge overflow"))?;
    *budget = budget
        .checked_add(size)
        .filter(|n| *n <= assets.limits.scene_decoded_bytes)
        .ok_or_else(|| invalid(&path, "scene decoded particle normal budget exceeded"))?;
    check_preparation(options, &path)?;
    Ok(crate::ParticleNormalMap { texture, encoding })
}

/// What listens to the sound (decision `particles/sound-emitter-loudest-band`).
#[derive(Clone, Copy)]
enum Listener {
    /// Measured on Wallpaper Engine.
    Emitter,
    /// `vortex` and `turbulence`: the law of `effects/pulse`, not measured.
    Operator,
}

/// Audio response of a listener. Mode 0 (the combo default) leaves the other
/// fields inert. Absent bands and bounds take the defaults the engine documents
/// for an emitter (0..1 and 0.8..1).
fn audio_response(
    component: &Value,
    listener: Listener,
    props: &Value,
    asset: &str,
) -> Result<Option<crate::ParticleAudioResponse>, ContentError> {
    let mode = number(component.get("audioprocessingmode"), 0., props, asset)?;
    let channels = match mode {
        0. => return Ok(None),
        1. => crate::ParticleAudioChannels::Left,
        2. => crate::ParticleAudioChannels::Right,
        3. => crate::ParticleAudioChannels::Stereo,
        _ => return Err(invalid(asset, "particle audioprocessingmode outside 0..3")),
    };
    let band = |key, default| -> Result<u32, ContentError> {
        let value = number(component.get(key), default, props, asset)?;
        if value.fract() != 0. || !(0. ..=15.).contains(&value) {
            return Err(invalid(asset, format!("particle {key} outside 0..15")));
        }
        Ok(value as u32)
    };
    let (level, exponent) = match listener {
        Listener::Emitter => (crate::ParticleAudioLevel::Loudest, 2.),
        Listener::Operator => (crate::ParticleAudioLevel::Mean, 1.),
    };
    let audio = crate::ParticleAudioResponse {
        channels,
        bands: [
            band("audioprocessingfrequencystart", 0.)?,
            band("audioprocessingfrequencyend", 1.)?,
        ],
        level,
        bounds: vector::<2>(
            component.get("audioprocessingbounds"),
            [0.8, 1.],
            props,
            asset,
        )?,
        exponent: number(
            component.get("audioprocessingexponent"),
            exponent,
            props,
            asset,
        )?,
    };
    if !audio.is_valid() {
        return Err(invalid(
            asset,
            "particle audio emission bands, bounds or exponent outside limits",
        ));
    }
    Ok(Some(audio))
}

const AUDIO_RESPONSE_KEYS: [&str; 5] = [
    "audioprocessingmode",
    "audioprocessingbounds",
    "audioprocessingexponent",
    "audioprocessingfrequencystart",
    "audioprocessingfrequencyend",
];

/// The standard `vortex` with upstream's defaults for absent fields. The ring
/// shape and the kept distance are separate laws and stay refused.
fn vortex(
    op: &Value,
    points: &[crate::ParticleControlPoint; MAX_CONTROL_POINTS],
    placement: &ParticlePlacement,
    size: [u32; 2],
    props: &Value,
    asset: &str,
) -> Result<crate::ParticleVortex, ContentError> {
    const INFINITE_AXIS: f32 = 1.;
    let flags = number(op.get("flags"), 0., props, asset)?;
    if flags != 0. && flags != INFINITE_AXIS {
        return Err(unsupported(asset, format!("particle vortex flags {flags}")));
    }
    for key in op.as_object().into_iter().flat_map(|value| value.keys()) {
        let known = matches!(
            key.as_str(),
            "name"
                | "id"
                | "flags"
                | "controlpoint"
                | "axis"
                | "offset"
                | "distanceinner"
                | "distanceouter"
                | "speedinner"
                | "speedouter"
                // Inert without the ring shape and the kept distance.
                | "centerforce"
                | "ringradius"
                | "ringwidth"
                | "ringpulldistance"
                | "ringpullforce"
        );
        if !known && !AUDIO_RESPONSE_KEYS.contains(&key.as_str()) {
            return Err(unsupported(asset, format!("particle vortex {key}")));
        }
    }
    let index = number(op.get("controlpoint"), 0., props, asset)?;
    let point = points
        .get(index as usize)
        .filter(|_| index.fract() == 0. && index >= 0.)
        .ok_or_else(|| invalid(asset, "particle vortex control point outside 0..7"))?;
    if point.follows_pointer {
        return Err(unsupported(
            asset,
            "particle vortex on a pointer control point",
        ));
    }
    let center = resolve_point(*point, placement, size, asset)?;
    let offset = bounded_point(op.get("offset"), props, asset)?;
    let axis = vector(op.get("axis"), [0., 0., 1.], props, asset)?;
    let length = axis.iter().map(|value| value * value).sum::<f32>().sqrt();
    let vortex = crate::ParticleVortex {
        center: std::array::from_fn(|i| center[i] + offset[i]),
        // Upstream turns about Z when the axis has no direction.
        axis: if length > 0. {
            axis.map(|value| value / length)
        } else {
            [0., 0., 1.]
        },
        infinite_axis: flags == INFINITE_AXIS,
        distance: [
            number(op.get("distanceinner"), 500., props, asset)?,
            number(op.get("distanceouter"), 650., props, asset)?,
        ],
        speed: [
            number(op.get("speedinner"), 2500., props, asset)?,
            number(op.get("speedouter"), 0., props, asset)?,
        ],
        audio: audio_response(op, Listener::Operator, props, asset)?,
    };
    if !vortex.is_valid() {
        return Err(invalid(asset, "particle vortex outside bounded profile"));
    }
    Ok(vortex)
}

/// 1x1 normal whose zero red mask displaces nothing: refraction without a
/// normal slot only multiplies the sprite by the scene behind it.
fn flat_normal() -> crate::ParticleNormalMap {
    let texture = crate::MaterialTexture {
        texels: crate::TexelLayout::Rgba8,
        info: crate::TextureInfo {
            storage: [1, 1],
            logical: [1, 1],
            flags: 2,
            sampling: crate::TextureSampling {
                address: crate::TextureAddress::ClampToEdge,
                mag: crate::TextureFilter::Linear,
                min: crate::TextureFilter::Linear,
                mip: crate::TextureFilter::Linear,
            },
            mip_extents: vec![[1, 1]],
        },
        mips: vec![crate::MaterialLevel {
            width: 1,
            height: 1,
            bytes: vec![0, 128, 128, 128],
        }],
    };
    crate::ParticleNormalMap {
        texture,
        encoding: crate::NormalEncoding::Uncompressed,
    }
}

fn effective_rate(
    emitter: &Value,
    multiplier: f32,
    props: &Value,
    asset: &str,
) -> Result<f32, ContentError> {
    let authored = number(emitter.get("rate"), DEFAULT_RATE, props, asset)?;
    let effective = authored * multiplier;
    if authored < 0. || multiplier < 0. || !effective.is_finite() {
        return Err(invalid(
            asset,
            "particle effective rate must be finite nonnegative",
        ));
    }
    Ok(effective)
}

/// A finite rate above [`crate::PARTICLE_MAX_RATE`] (after the one-per-frame
/// ceiling) is a capability limit, not invalid content (decision `particles/shared-limits-frame-budget`).
fn bounded_rate(rate: f32, asset: &str) -> Result<f32, ContentError> {
    if rate > crate::PARTICLE_MAX_RATE {
        return Err(unsupported(
            asset,
            format!(
                "particle effective rate {rate} above {}",
                crate::PARTICLE_MAX_RATE
            ),
        ));
    }
    Ok(rate)
}

/// Live slots a system can ever occupy: the authored capacity; one above
/// [`crate::PARTICLE_MAX_CAPACITY`] is reduced to the steady-state bound of its
/// emission when that is smaller.
///
/// Rate emission places births on the `k / rate` grid and no particle outlives
/// `max_lifetime`, so at most `ceil(rate * max_lifetime)` particles live at once.
/// Two extra slots absorb f32/Duration rounding of a death that coincides with
/// a birth tick (the only way the bound can be crossed). Below that bound the
/// authored capacity is never reached, so the reduction changes no admission
/// (port policy: editors often author 100000 slots for a 500-particle system).
/// A finite burst emits `min(burst, capacity)`; a system with neither emits
/// nothing and keeps one slot.
fn live_capacity(
    authored: f64,
    rate: f32,
    max_lifetime: f32,
    burst: Option<u32>,
    asset: &str,
) -> Result<u32, ContentError> {
    let steady = match burst {
        Some(count) => f64::from(count),
        None if rate == 0. => 1.,
        None => {
            // Inflate by one ppm before ceil: the renderer's lifetime draw may
            // round one ulp above the authored maximum.
            (f64::from(rate) * f64::from(max_lifetime) * (1. + 1e-6)).ceil() + 2.
        }
    };
    // Capacities the renderer already admits stay authored (no change for any
    // scene that loaded before); only larger ones fall back to the bound.
    let live = if authored <= f64::from(crate::PARTICLE_MAX_CAPACITY) {
        authored
    } else {
        authored.min(steady)
    };
    if !live.is_finite() || live < 1. {
        return Err(invalid(asset, "particle capacity below 1"));
    }
    if live > f64::from(crate::PARTICLE_MAX_CAPACITY) {
        return Err(unsupported(
            asset,
            format!(
                "particle live capacity {live} above {}",
                crate::PARTICLE_MAX_CAPACITY
            ),
        ));
    }
    Ok(live as u32)
}

/// Upstream reference frame rate of the emitter "limit to one per frame" flag.
const ONE_PER_FRAME_RATE: f32 = 60.;

struct EmitterControl {
    rate_ceiling: Option<f32>,
    /// Resolved spawn shift in emitter-origin units (the selected control point).
    spawn_offset: [f32; 3],
    points: [crate::ParticleControlPoint; MAX_CONTROL_POINTS],
}

fn emitter_control(
    data: &Value,
    emitter: &Value,
    overrides: &[Option<[f32; 3]>; MAX_CONTROL_POINTS],
    props: &Value,
    asset: &str,
) -> Result<EmitterControl, ContentError> {
    for (key, default) in [("delay", 0.), ("duration", 0.)] {
        if number(emitter.get(key), default, props, asset)? != default {
            return Err(unsupported(
                asset,
                format!("particle emitter scheduling/control point {key}"),
            ));
        }
    }
    // Emitter flag 2 limits rate emission to one particle per (60 Hz) frame;
    // flag 4 (random periodic emission) and unknown bits are refused.
    let flags = number(emitter.get("flags"), 0., props, asset)?;
    if flags != 0. && flags != 2. {
        return Err(unsupported(
            asset,
            "particle emitter scheduling/control point flags",
        ));
    }
    let index = number(emitter.get("controlpoint"), -1., props, asset)?;
    if index.fract() != 0. || !(-1. ..MAX_CONTROL_POINTS as f32).contains(&index) {
        return Err(invalid(
            asset,
            "particle emitter controlpoint outside -1..7",
        ));
    }
    let points = control_points(data, overrides, props, asset)?;
    // Upstream: an unset emitter index follows a pointer-linked control point 0.
    let control_point = if index >= 0. {
        Some(index as usize)
    } else {
        points[0].follows_pointer.then_some(0)
    };
    let spawn_offset = match control_point.map(|index| points[index]) {
        // Spawning at a pointer point is unimplemented
        // (decision `particles/locktopointer-control-point`).
        None
        | Some(crate::ParticleControlPoint {
            follows_pointer: true,
            ..
        }) => [0.; 3],
        Some(crate::ParticleControlPoint {
            worldspace: true, ..
        }) => {
            return Err(unsupported(
                asset,
                "particle emitter on worldspace control point",
            ));
        }
        Some(point) => point.offset,
    };
    Ok(EmitterControl {
        rate_ceiling: (flags == 2.).then_some(ONE_PER_FRAME_RATE),
        spawn_offset,
        points,
    })
}

/// A control point in emitter-origin units. Worldspace points are scene pixel
/// positions (top-left origin, Y down, like object origins), mapped through the
/// inverse placement. Sequences require points resolved at load time.
fn resolve_point(
    point: crate::ParticleControlPoint,
    placement: &ParticlePlacement,
    size: [u32; 2],
    asset: &str,
) -> Result<[f32; 3], ContentError> {
    if point.follows_pointer {
        return Err(unsupported(
            asset,
            "particle sequence on a pointer control point",
        ));
    }
    if !point.worldspace {
        return Ok(point.offset);
    }
    let [x, y, z] = placement
        .scene_point_to_local(point.offset.map(f64::from), size)
        .ok_or_else(|| unsupported(asset, "particle worldspace point on a degenerate placement"))?;
    // Authored emitter origins flip Y relative to the placement's local frame.
    let authored = [x, -y, z];
    if authored
        .iter()
        .any(|v| !v.is_finite() || v.abs() > 1_000_000.)
    {
        return Err(invalid(
            asset,
            "particle control point outside finite bounds",
        ));
    }
    Ok(authored.map(|v| v as f32))
}

fn control_point_override(key: &str) -> Option<usize> {
    key.strip_prefix("controlpoint")
        .and_then(|index| index.parse::<usize>().ok())
        .filter(|index| *index < MAX_CONTROL_POINTS)
}

fn control_point_overrides(
    instance: &Value,
    props: &Value,
    asset: &str,
) -> Result<[Option<[f32; 3]>; MAX_CONTROL_POINTS], ContentError> {
    let mut overrides = [None; MAX_CONTROL_POINTS];
    for (key, value) in instance.as_object().into_iter().flatten() {
        if let Some(index) = control_point_override(key) {
            overrides[index] = Some(bounded_point(Some(value), props, asset)?);
        }
    }
    Ok(overrides)
}

fn bounded_point(
    value: Option<&Value>,
    props: &Value,
    asset: &str,
) -> Result<[f32; 3], ContentError> {
    let point = vector(value, [0.; 3], props, asset)?;
    if point
        .iter()
        .any(|value| !value.is_finite() || value.abs() > 1_000_000.)
    {
        return Err(invalid(
            asset,
            "particle control point outside finite bounds",
        ));
    }
    Ok(point)
}

pub(super) fn control_points(
    data: &Value,
    overrides: &[Option<[f32; 3]>; MAX_CONTROL_POINTS],
    props: &Value,
    asset: &str,
) -> Result<[crate::ParticleControlPoint; MAX_CONTROL_POINTS], ContentError> {
    let mut result = [crate::ParticleControlPoint::default(); MAX_CONTROL_POINTS];
    if let Some(points) = data.get("controlpoint").filter(|value| !value.is_null()) {
        let points = points
            .as_array()
            .ok_or_else(|| invalid(asset, "particle controlpoint must be an array or null"))?;
        if points.len() > MAX_CONTROL_POINTS {
            return Err(invalid(asset, "particle controlpoint count exceeds 8"));
        }
        for point in points {
            let fields = point
                .as_object()
                .ok_or_else(|| invalid(asset, "particle controlpoint must be an object"))?;
            if let Some(key) = fields.keys().find(|key| {
                !matches!(
                    key.as_str(),
                    "id" | "flags" | "offset" | "locktopointer" | "angles"
                )
            }) {
                return Err(unsupported(
                    asset,
                    format!("particle controlpoint field {key}"),
                ));
            }
            let id = number(point.get("id"), 0., props, asset)?;
            if id.fract() != 0. || !(0. ..MAX_CONTROL_POINTS as f32).contains(&id) {
                return Err(invalid(asset, "particle controlpoint id outside 0..7"));
            }
            let flags = number(point.get("flags"), 0., props, asset)?;
            if flags.fract() != 0. || !(0. ..=3.).contains(&flags) {
                return Err(unsupported(
                    asset,
                    "particle controlpoint flags outside mouse/worldspace",
                ));
            }
            // Orientation of a point is only observable by operators that
            // rotate around it; none is admitted, so only the identity passes.
            let angles = point.get("angles").filter(|value| !value.is_null());
            if vector(angles, [0.; 3], props, asset)? != [0.; 3] {
                return Err(unsupported(asset, "particle controlpoint angles"));
            }
            // `locktopointer` is the older spelling of flag bit 1 (some
            // definitions carry only it); either one links the point to the
            // pointer. Upstream reads only `flags`.
            let lock = boolean(point.get("locktopointer"), false, props, asset)?;
            let flags = flags as u32;
            result[id as usize] = crate::ParticleControlPoint {
                offset: bounded_point(point.get("offset"), props, asset)?,
                follows_pointer: flags & 1 != 0 || lock,
                worldspace: flags & 2 != 0,
            };
        }
    }
    for (point, offset) in result.iter_mut().zip(overrides) {
        if let Some(offset) = offset {
            point.offset = *offset;
        }
    }
    Ok(result)
}

pub(super) struct Context<'a, 'options> {
    pub props: &'a Value,
    pub general: &'a Value,
    pub parallax: super::LayerParallax,
    pub budget: &'a mut usize,
    pub atlases: &'a mut crate::particle_atlas::AtlasRegistry,
    pub options: Option<&'a SceneLoadOptions<'options>>,
}

#[derive(Default)]
pub(super) struct Traversal {
    nodes_used: usize,
    active_assets: Vec<String>,
}

pub(super) fn load<'a, 'options>(
    assets: &'a Assets,
    object: &Value,
    name: &str,
    context: Context<'a, 'options>,
    traversal: &'a mut Traversal,
) -> Result<Vec<ParticleSystem>, ContentError> {
    let _trace = crate::load_trace::span(crate::load_trace::Phase::Particles);
    check_preparation(context.options, name)?;
    if !layer_enabled(object, context.props, name)? {
        return Ok(Vec::new());
    }
    let instance = &object["instanceoverride"];
    let modifiers = instance_modifiers(instance, context.props, name)?;
    let mut loader = Loader {
        assets,
        modifiers,
        context,
        traversal,
        systems: Vec::new(),
    };
    loader.visit(object, name, None, None)?;
    validate_event_capacity(&loader.systems, 1, &mut (0u64, 0u64), name)?;
    Ok(loader.systems)
}

/// A disabled layer owns no systems or resources. Resolves the same typed
/// boolean/property wrapper before definition I/O or inactive modifiers.
fn layer_enabled(object: &Value, props: &Value, name: &str) -> Result<bool, ContentError> {
    let instance = &object["instanceoverride"];
    if !instance.is_null() && !instance.is_object() {
        return Err(invalid(
            name,
            "particle instanceoverride must be an object or null",
        ));
    }
    boolean(instance.get("enabled"), true, props, name)
}

// Charge actual concurrent slot products before renderer slot/GPU allocation.
fn validate_event_capacity(
    systems: &[ParticleSystem],
    weight: u64,
    counts: &mut (u64, u64),
    asset: &str,
) -> Result<(), ContentError> {
    for system in systems {
        counts.0 = counts
            .0
            .checked_add(weight)
            .filter(|n| *n <= 4096)
            .ok_or_else(|| invalid(asset, "particle runtime event nodes exceed4096"))?;
        counts.1 = counts
            .1
            .checked_add(
                weight
                    .checked_mul(u64::from(system.max_count))
                    .ok_or_else(|| invalid(asset, "particle event capacity overflow"))?,
            )
            .filter(|n| *n <= crate::PARTICLE_MAX_EVENT_SLOTS)
            .ok_or_else(|| invalid(asset, "particle aggregate event capacity exceeds1048576"))?;
        for record in &system.event_children {
            let weight = weight
                .checked_mul(u64::from(record.max_count))
                .ok_or_else(|| invalid(asset, "particle event slot product overflow"))?;
            validate_event_capacity(&record.systems, weight, counts, asset)?;
        }
    }
    Ok(())
}

struct Loader<'a, 'options> {
    assets: &'a Assets,
    modifiers: LayerModifiers,
    context: Context<'a, 'options>,
    traversal: &'a mut Traversal,
    systems: Vec<ParticleSystem>,
}

impl Loader<'_, '_> {
    fn visit(
        &mut self,
        object: &Value,
        name: &str,
        parent: Option<ParticlePlacement>,
        event: Option<crate::ParticleEventTrigger>,
    ) -> Result<(), ContentError> {
        check_preparation(self.context.options, name)?;
        validate_name(name)?;
        if self.traversal.active_assets.len() > MAX_CHILD_DEPTH {
            return Err(invalid(name, "particle child depth exceeds 8 edges"));
        }
        if self.traversal.nodes_used >= MAX_SYSTEMS {
            return Err(invalid(name, "scene expanded particle count exceeds 64"));
        }
        if self
            .traversal
            .active_assets
            .iter()
            .any(|active| active == name)
        {
            return Err(invalid(name, "particle child cycle in active asset path"));
        }
        self.traversal.nodes_used += 1;
        self.traversal.active_assets.push(name.to_owned());
        let result = self.visit_inner(object, name, parent, event);
        self.traversal.active_assets.pop();
        result
    }

    fn visit_inner(
        &mut self,
        object: &Value,
        name: &str,
        parent: Option<ParticlePlacement>,
        event: Option<crate::ParticleEventTrigger>,
    ) -> Result<(), ContentError> {
        let data = self.assets.json(name)?;
        check_preparation(self.context.options, name)?;
        let children = match data.get("children").filter(|value| !value.is_null()) {
            None => &[][..],
            Some(value) => value
                .as_array()
                .map(Vec::as_slice)
                .ok_or_else(|| invalid(name, "particle children must be an array or null"))?,
        };
        // The bounded DTO retains static DFS bundles and event-record order,
        // but does not pretend to represent interleaved static/event siblings.
        let events = children.iter().any(|child| {
            matches!(
                child.get("type").and_then(Value::as_str),
                Some("eventdeath" | "eventspawn" | "eventfollow")
            )
        });
        let statics = children.iter().any(|child| {
            child
                .get("type")
                .is_none_or(|kind| kind.as_str() == Some("static"))
        });
        if events && statics {
            return Err(unsupported(
                name,
                "mixed static/event child sibling ordering",
            ));
        }
        let general = self.context.general;
        let size = [
            integer(&general["orthogonalprojection"], "width", name)?,
            integer(&general["orthogonalprojection"], "height", name)?,
        ];
        let mut model = placement::compose(object, parent, size, self.context.props, name)?;
        model.parallax_depth = self.context.parallax.depth;
        model.pivot = self.context.parallax.pivot;
        let system = parse_node(
            self.assets,
            self.modifiers,
            name,
            &data,
            model,
            &mut self.context,
            event,
        )?;
        let parent_index = self.systems.len();
        self.systems.push(system);
        for child in children {
            check_preparation(self.context.options, name)?;
            let (child_asset, record) = child_reference(child, self.context.props, name)?;
            if let Some((trigger, probability, max_count)) = record {
                if self.systems[parent_index].audio_emission.is_some() {
                    return Err(unsupported(
                        name,
                        "event records under an audio-driven emitter",
                    ));
                }
                if self.systems[parent_index].emission_burst.is_none() && event.is_some() {
                    // A continuous follow child owns no further event records.
                    return Err(unsupported(
                        name,
                        "event records under a continuous event child",
                    ));
                }
                let first = self.systems.len();
                let old = self.modifiers;
                self.modifiers = LayerModifiers {
                    speed: old.speed,
                    ..instance_modifiers(&Value::Null, self.context.props, name)?
                };
                let result = self.visit(child, child_asset, Some(model), Some(trigger));
                self.modifiers = old;
                result?;
                let systems = self.systems.split_off(first);
                self.systems[parent_index]
                    .event_children
                    .push(ParticleEventChild {
                        trigger,
                        probability,
                        max_count,
                        systems,
                    });
            } else {
                self.visit(child, child_asset, Some(model), event)?;
            }
        }
        check_preparation(self.context.options, name)
    }
}

fn validate_trail_basis(
    placement: &ParticlePlacement,
    has_trail_or_rope: bool,
    name: &str,
) -> Result<(), ContentError> {
    // Local trails and ropes need to map the camera through the layer basis.
    // Worldspace trails and ropes face the camera directly in scene axes.
    if placement.worldspace || !has_trail_or_rope {
        return Ok(());
    }
    let [a, b, c] = [placement.model[0], placement.model[1], placement.model[2]];
    let determinant = f64::from(a[0])
        * (f64::from(b[1]) * f64::from(c[2]) - f64::from(b[2]) * f64::from(c[1]))
        + f64::from(a[1]) * (f64::from(b[2]) * f64::from(c[0]) - f64::from(b[0]) * f64::from(c[2]))
        + f64::from(a[2]) * (f64::from(b[0]) * f64::from(c[1]) - f64::from(b[1]) * f64::from(c[0]));
    if determinant == 0. {
        return Err(unsupported(
            name,
            "non-worldspace trail or rope particles on a zero-scale (singular) layer basis",
        ));
    }
    Ok(())
}

/// The one renderer of a system definition.
fn renderer(data: &Value, props: &Value, name: &str) -> Result<Renderer, ContentError> {
    let default_renderers = [serde_json::json!({"name":"sprite"})];
    // An absent or empty renderer list means the default sprite (as upstream).
    let renderers = if data
        .get("renderer")
        .is_none_or(|value| value.as_array().is_some_and(Vec::is_empty))
    {
        default_renderers.as_slice()
    } else {
        array(data, "renderer", name)?
    };
    if renderers.len() != 1 {
        return Err(unsupported(
            name,
            "particle renderer requires exactly one renderer",
        ));
    }
    parse_renderer(&renderers[0], props, name)
}

fn requests_refraction(pass: &Value) -> bool {
    pass.get("combos")
        .and_then(Value::as_object)
        .and_then(|combos| combos.get("REFRACT"))
        .is_some_and(|value| value.as_i64() != Some(0))
}

/// Plans the native shader comparisons the particle systems of one scene will
/// request, in loading order, without decoding textures. Definitions and the
/// system bound are shared by every layer, as the loader counts them per scene.
/// A definition the loader would refuse plans nothing below it: the loader reports it.
pub(super) struct NativePlanner<'a> {
    assets: &'a Assets,
    props: &'a Value,
    options: &'a SceneLoadOptions<'a>,
    /// A definition reached twice requests the same comparison.
    visited: Vec<String>,
    requests: Vec<Comparison>,
}

impl<'a> NativePlanner<'a> {
    pub(super) fn new(
        assets: &'a Assets,
        props: &'a Value,
        options: &'a SceneLoadOptions<'a>,
    ) -> Self {
        Self {
            assets,
            props,
            options,
            visited: Vec::new(),
            requests: Vec::new(),
        }
    }

    /// The comparisons new to this scene that an enabled layer `object` adds.
    ///
    /// # Errors
    /// Reports the preparation interruption observed while planning.
    pub(super) fn layer(
        &mut self,
        object: &Value,
        name: &str,
    ) -> Result<Vec<Comparison>, ContentError> {
        if layer_enabled(object, self.props, name).is_ok_and(|enabled| enabled) {
            self.visit(name, 0)?;
        }
        Ok(std::mem::take(&mut self.requests))
    }
}

impl NativePlanner<'_> {
    fn visit(&mut self, name: &str, depth: usize) -> Result<(), ContentError> {
        if depth > MAX_CHILD_DEPTH
            || self.visited.len() >= MAX_SYSTEMS
            || self.visited.iter().any(|visited| visited == name)
            || validate_name(name).is_err()
        {
            return Ok(());
        }
        check_preparation(Some(self.options), name)?;
        self.visited.push(name.to_owned());
        let Some(data) = unless_interrupted(self.assets.json(name))? else {
            return Ok(());
        };
        if let Some(NativeRequest::Compare(comparison)) =
            unless_interrupted(self.request(&data, name))?
        {
            self.requests.push(*comparison);
        }
        let Some(children) = data.get("children").and_then(Value::as_array) else {
            return Ok(());
        };
        for child in children {
            if let Ok((child, _)) = child_reference(child, self.props, name) {
                self.visit(child, depth + 1)?;
            }
        }
        Ok(())
    }

    /// Derives the variant as [`parse_node`] does for an accepted system.
    fn request(&self, data: &Value, name: &str) -> Result<NativeRequest, ContentError> {
        let flags = particle_flags(data.get("flags"), name)?;
        let trail = matches!(renderer(data, self.props, name)?, Renderer::Trail(_));
        let material_name = text(data, "material", name)?;
        let material = self.assets.json(material_name)?;
        let passes = array(&material, "passes", material_name)?;
        let [pass] = passes else {
            return Err(unsupported(material_name, "particle material passes"));
        };
        if text(pass, "shader", material_name)? != NativeShader::Particle.name() {
            return Err(unsupported(material_name, "particle material shader"));
        }
        let texture = first_texture(pass, self.props, material_name)?;
        let atlas = tex_is_spritesheet(self.assets, &texture)?;
        let variant = ParticleVariant::new(flags, atlas, trail, pass);
        native_request(
            self.assets,
            pass,
            self.props,
            material_name,
            &variant,
            Some(self.options),
        )
    }
}

fn parse_node(
    assets: &Assets,
    modifiers: LayerModifiers,
    name: &str,
    data: &Value,
    mut model: ParticlePlacement,
    context: &mut Context<'_, '_>,
    event: Option<crate::ParticleEventTrigger>,
) -> Result<ParticleSystem, ContentError> {
    let props = context.props;
    let general = context.general;
    let options = context.options;
    let budget = &mut *context.budget;
    let flags = particle_flags(data.get("flags"), name)?;
    // Flag 1 worldspace, flag 2 "No frame blending", flag 4 perspective.
    if flags & !7 != 0 {
        return Err(unsupported(
            name,
            "particle flags other than worldspace/no frame blending/perspective",
        ));
    }
    model.worldspace = flags & 1 != 0;
    if let Some(mode) = data.get("animationmode").filter(|value| !value.is_null()) {
        let mode = mode
            .as_str()
            .ok_or_else(|| invalid(name, "particle animationmode must be a string"))?;
        if mode != "sequence" && mode != "randomframe" {
            return Err(unsupported(name, format!("particle animationmode {mode}")));
        }
    }
    let random_frame = data.get("animationmode").and_then(Value::as_str) == Some("randomframe");
    let multiplier = data
        .get("sequencemultiplier")
        .filter(|value| !value.is_null());
    if multiplier.is_some_and(|value| {
        value.is_object() && value.get("value").is_none() && value.get("user").is_none()
    }) {
        return Err(invalid(
            name,
            "particle sequencemultiplier requires a number or property value",
        ));
    }
    let sequence_multiplier = number(multiplier, 1., props, name)?;
    if !sequence_multiplier.is_finite() || !(0. ..=1024.).contains(&sequence_multiplier) {
        return Err(unsupported(
            name,
            "particle sequencemultiplier requires finite0..1024",
        ));
    }
    let emitters = array(data, "emitter", name)?;
    if emitters.len() != 1 {
        return Err(unsupported(name, "particle emitter count other than one"));
    }
    let emitter = &emitters[0];
    let emitter_shape = match text(emitter, "name", name)? {
        "sphererandom" => ParticleEmitterShape::Sphere {
            distance: [
                number(emitter.get("distancemin"), 0., props, name)?,
                number(emitter.get("distancemax"), DEFAULT_DISTANCE, props, name)?,
            ],
        },
        "boxrandom" => box_shape(emitter, props, name)?,
        feature => return Err(unsupported(name, format!("particle emitter {feature}"))),
    };
    let control = emitter_control(data, emitter, &modifiers.control_points, props, name)?;
    let general_size = [
        integer(&general["orthogonalprojection"], "width", name)?,
        integer(&general["orthogonalprojection"], "height", name)?,
    ];
    let emitter_speed = range(emitter, "speedmin", "speedmax", [0.; 2], props, name)?;
    if emitter_speed
        .iter()
        .any(|value| !value.is_finite() || value.abs() > 1_000_000.)
        || (emitter_speed != [0.; 2]
            && !matches!(emitter_shape, ParticleEmitterShape::Sphere { .. }))
    {
        return Err(unsupported(
            name,
            "particle emitter speed outside bounded sphere profile",
        ));
    }
    let instantaneous = number(emitter.get("instantaneous"), 0., props, name)?;
    let rate = number(emitter.get("rate"), DEFAULT_RATE, props, name)?;
    let emission_burst = if event == Some(crate::ParticleEventTrigger::Follow)
        && instantaneous == 0.
        && rate > 0.
    {
        // Decision `particles/eventfollow-continuous-child`: a continuous follow child emits while its parent lives.
        if number(data.get("starttime"), 0., props, name)? != 0. {
            return Err(unsupported(name, "event child requires zero prewarm"));
        }
        None
    } else if event == Some(crate::ParticleEventTrigger::Spawn) && instantaneous == 0. && rate > 0.
    {
        // Decision `particles/eventspawn-continuous-child`: a continuous spawn child emits at its parent's birth
        // position while the parent lives; its prewarm ages its clock.
        let prewarm = number(data.get("starttime"), 0., props, name)?;
        if !prewarm.is_finite() || !(0. ..=MAX_EVENT_PREWARM).contains(&prewarm) {
            return Err(unsupported(
                name,
                "continuous eventspawn prewarm outside 0..1 s",
            ));
        }
        None
    } else if event.is_some() {
        if instantaneous.fract() != 0.
            || !(1. ..=crate::PARTICLE_MAX_CAPACITY as f32).contains(&instantaneous)
        {
            return Err(unsupported(
                name,
                "event child requires bounded positive instantaneous burst or continuous eventfollow/eventspawn",
            ));
        }
        if rate != 0. || number(data.get("starttime"), 0., props, name)? != 0. {
            return Err(unsupported(name, "event child requires zero rate/prewarm"));
        }
        Some(instantaneous as u32)
    } else {
        if instantaneous != 0. {
            return Err(unsupported(
                name,
                "instantaneous emitter outside finite event child",
            ));
        }
        None
    };
    if let ParticleEmitterShape::Sphere { distance } = emitter_shape
        && distance
            .iter()
            .any(|value| !(0. ..=1_000_000.).contains(value))
    {
        return Err(invalid(
            name,
            "particle sphere distances outside nonnegative bounded range",
        ));
    }
    let (trail, rope, orientation) = match renderer(data, props, name)? {
        Renderer::Sprite(orientation) => (None, None, orientation),
        Renderer::Trail(trail) => (
            Some(trail),
            None,
            crate::ParticleOrientation::Screen { world: false },
        ),
        Renderer::Rope(rope) => (
            None,
            Some(rope),
            crate::ParticleOrientation::Screen { world: false },
        ),
    };
    let material_name = text(data, "material", name)?;
    check_preparation(options, material_name)?;
    let material = assets.json(material_name)?;
    check_preparation(options, material_name)?;
    let passes = array(&material, "passes", material_name)?;
    if passes.len() != 1 || text(&passes[0], "shader", material_name)? != "genericparticle" {
        return Err(unsupported(
            material_name,
            "particle material other than ordinary genericparticle",
        ));
    }

    let particle_blend = match blend(&passes[0], material_name)? {
        BlendMode::Additive => ParticleBlend::Additive,
        BlendMode::Translucent => ParticleBlend::Translucent,
        _ => {
            return Err(unsupported(
                material_name,
                "particle material blend outside additive/translucent",
            ));
        }
    };
    let refraction_requested = requests_refraction(&passes[0]);
    // Additive and worldspace refraction (decision `particles/refraction-wider-support`): the fragment reads the
    // prefix at its own raster position, whatever the blend or birth basis.
    if refraction_requested && flags & 4 != 0 {
        return Err(unsupported(
            material_name,
            "particle refraction requires orthographic sprites",
        ));
    }
    if particle_blend == ParticleBlend::Translucent {
        // Reuse the established explicit ordinary atlas shader/state profile for
        // new static sprites too; the existing additive static path is unchanged.
        particle_material_state(&passes[0], material_name, refraction_requested)?;
        if material.get("fbos").is_some() {
            return Err(unsupported(
                material_name,
                "translucent particle material graph",
            ));
        }
        for key in passes[0]
            .as_object()
            .into_iter()
            .flat_map(|pass| pass.keys())
        {
            // `alphawriting: default` is the editor's spelling of the absent
            // field (2889673058 dust_motes_0); other values stay refused.
            if key == "alphawriting"
                && passes[0].get(key).and_then(Value::as_str) == Some("default")
            {
                continue;
            }
            if !matches!(
                key.as_str(),
                "shader"
                    | "blending"
                    | "textures"
                    | "cullmode"
                    | "depthtest"
                    | "depthwrite"
                    | "combos"
                    | "constantshadervalues"
            ) {
                return Err(unsupported(
                    material_name,
                    format!("translucent particle material field {key}"),
                ));
            }
        }
    }
    let authored = integer(data, "maxcount", name)?;
    // The authored count is only an upper bound; the live slot count is
    // resolved after rate and lifetime (`live_capacity`).
    if authored < 1 {
        return Err(invalid(name, "particle capacity below 1"));
    }
    let capacity = f64::from(authored);
    let prewarm = number(data.get("starttime"), 0., props, name)?;
    if !(0. ..=crate::PARTICLE_MAX_PREWARM).contains(&prewarm) {
        return Err(invalid(name, "particle prewarm outside 0..120 seconds"));
    }
    let overbright = number(
        passes[0]
            .get("constantshadervalues")
            .and_then(|values| values.get("ui_editor_properties_overbright")),
        1.,
        props,
        material_name,
    )?;
    if !(0. ..=MAX_OVERBRIGHT as f32).contains(&overbright) {
        return Err(invalid(material_name, "particle overbright outside 0..64"));
    }
    let texture = context.atlases.load(
        assets,
        &first_texture(&passes[0], props, material_name)?,
        budget,
        &mut || check_preparation(options, material_name),
    )?;
    if !refraction_requested
        && (matches!(&texture, crate::ParticleTexture::Atlas(_)) || trail.is_some())
    {
        atlas_material_state(&passes[0], material_name)?;
    }
    let refraction = if refraction_requested {
        particle_material_state(&passes[0], material_name, true)?;
        let names = crate::shader::input::texture_names(&passes[0], props)
            .map_err(|error| invalid(material_name, error.to_string()))?;
        // Decision `particles/refraction-atlas-no-normal`: no normal slot refracts nothing (genericparticle
        // without NORMALMAP multiplies by the scene at the fragment); an atlas
        // sprite needs a normal atlas of the same layout.
        let normal = match (names.get(&1), &texture) {
            (None, _) => crate::ParticleNormal::Texture(flat_normal()),
            // A static normal map under an atlas sprite is sampled at the
            // frame UVs, as the engine shader does (decision `particles/refraction-wider-support`).
            (Some(normal_name), crate::ParticleTexture::Atlas(_))
                if !tex_is_spritesheet(assets, normal_name)? =>
            {
                crate::ParticleNormal::Texture(refraction_normal(
                    assets,
                    normal_name,
                    budget,
                    options,
                )?)
            }
            (Some(normal_name), crate::ParticleTexture::Atlas(albedo)) => {
                let normal = context.atlases.load(assets, normal_name, budget, &mut || {
                    check_preparation(options, material_name)
                })?;
                match normal {
                    crate::ParticleTexture::Atlas(id)
                        if context.atlases.same_layout(*albedo, id) =>
                    {
                        crate::ParticleNormal::Atlas(id)
                    }
                    _ => {
                        return Err(unsupported(
                            material_name,
                            "particle refraction normal atlas differs from the sprite atlas layout",
                        ));
                    }
                }
            }
            (Some(normal_name), _) => crate::ParticleNormal::Texture(refraction_normal(
                assets,
                normal_name,
                budget,
                options,
            )?),
        };
        let amount = number(
            passes[0]
                .get("constantshadervalues")
                .and_then(|v| v.get("ui_editor_properties_refract_amount")),
            0.05,
            props,
            material_name,
        )?;
        Some(crate::ParticleRefraction { normal, amount })
    } else {
        None
    };
    // A requested refraction that the system cannot honour was refused above.
    let variant = ParticleVariant::new(
        flags,
        matches!(&texture, crate::ParticleTexture::Atlas(_)),
        trail.is_some(),
        &passes[0],
    );
    check_native_shader(assets, &passes[0], props, material_name, &variant, options)?;
    validate_trail_basis(&model, trail.is_some() || rope.is_some(), name)?;
    let mut angular_velocity_min = [0.; 3];
    let mut angular_velocity_max = [0.; 3];
    let mut angular_initializer = false;
    let mut system = ParticleSystem {
        blend: particle_blend,
        sequence_multiplier,
        random_frame,
        frame_blend: variant.frame_blend,
        perspective: flags & 4 != 0,
        refraction,
        trail,
        rope,
        orientation,
        angular_motion: None,
        rotation_min: [0.; 3],
        rotation_max: [0.; 3],
        texture,
        placement: model,
        perspective_fov: number(general.get("fov"), 50.0, props, name)?.to_radians(),
        near_z: number(general.get("nearz"), 0.1, props, name)?,
        far_z: number(general.get("farz"), 10000.0, props, name)?,
        // Resolved by `live_capacity` once lifetimes are known.
        max_count: 0,
        rate: {
            // Emissions per second of the system's own clock. The per-frame
            // ceiling and the capability limit belong to the scene clock.
            let rate = effective_rate(emitter, modifiers.count, props, name)?;
            let rate = control
                .rate_ceiling
                .map_or(rate, |ceiling| rate.min(ceiling / modifiers.rate));
            bounded_rate(rate * modifiers.rate.max(1.), name)?;
            rate
        },
        playback_rate: modifiers.rate,
        emission_burst,
        audio_emission: match audio_response(emitter, Listener::Emitter, props, name)? {
            Some(_) if event.is_some() => {
                return Err(unsupported(name, "audio-driven emitter in an event child"));
            }
            audio => audio,
        },
        event_children: Vec::new(),
        // As if the system had already run that long, at its playback rate.
        start_time: prewarm * modifiers.rate,
        speed: modifiers.speed,
        size_multiplier: modifiers.size,
        // Brightness scales RGB like the material overbright constant.
        color_multiplier: modifiers
            .color
            .unwrap_or([1.; 3])
            .map(|value| value * modifiers.brightness * overbright),
        emitter_origin: {
            let origin = vector(emitter.get("origin"), [0.0; 3], props, name)?;
            std::array::from_fn(|axis| origin[axis] + control.spawn_offset[axis])
        },
        emitter_shape,
        emitter_speed,
        control_points: ParticleControlPoints {
            points: control.points,
            attractions: Vec::new(),
            vortices: Vec::new(),
        },
        sequence: None,
        alpha: None,
        alpha_oscillation: None,
        alpha_change: None,
        alpha_composition: ParticleAlphaComposition::FadeThenOscillation,
        size_oscillation: None,
        color_change: None,
        alpha_multiplier: modifiers.alpha,
        directions: vector(emitter.get("directions"), DEFAULT_DIRECTIONS, props, name)?,
        sign: vector(emitter.get("sign"), [0.0; 3], props, name)?,
        lifetime: [1.0; 2],
        lifetime_exponent: 1.,
        size: [20.0; 2],
        size_exponent: 1.,
        size_changes: Vec::new(),
        turbulence: None,
        turbulent_velocity: None,
        velocity_min: [0.0; 3],
        velocity_max: [0.0; 3],
        color_min: [1.0; 3],
        color_max: [1.0; 3],
        gravity: [0.0; 3],
        linear_drag: 0.,
        oscillation_frequency: [0.0; 2],
        oscillation_phase: [0.0; 2],
        oscillation_scale: [0.0; 2],
        oscillation_mask: [0.0; 3],
        fade_in: 0.0,
        fade_out: 1.0,
    };
    for init in array(data, "initializer", name)? {
        let initializer = text(init, "name", name)?;
        if !matches!(initializer, "alpharandom" | "sizerandom" | "lifetimerandom")
            && number(init.get("exponent"), 1.0, props, name)? != 1.0
        {
            return Err(unsupported(
                name,
                "particle initializer exponent other than one",
            ));
        }
        match initializer {
            "alpharandom" => {
                if system.alpha.is_some() {
                    return Err(unsupported(name, "duplicate alpharandom initializer"));
                }
                for key in init.as_object().into_iter().flat_map(|value| value.keys()) {
                    if !matches!(key.as_str(), "name" | "id" | "min" | "max" | "exponent") {
                        return Err(unsupported(
                            name,
                            format!("particle alpha initializer {key}"),
                        ));
                    }
                }
                let alpha = ParticleAlpha {
                    min: number(init.get("min"), 0.05, props, name)?,
                    max: number(init.get("max"), 1., props, name)?,
                    exponent: number(init.get("exponent"), 1., props, name)?,
                };
                if !(0. ..=1.).contains(&alpha.min)
                    || !(0. ..=1.).contains(&alpha.max)
                    || alpha.exponent <= 0.
                    || alpha.exponent > 1_000_000.
                {
                    return Err(invalid(
                        name,
                        "particle alpha endpoints or exponent outside limits",
                    ));
                }
                system.alpha = Some(alpha);
            }
            "lifetimerandom" => {
                for key in init.as_object().into_iter().flat_map(|value| value.keys()) {
                    if !matches!(key.as_str(), "name" | "id" | "min" | "max" | "exponent") {
                        return Err(unsupported(
                            name,
                            format!("particle lifetime initializer {key}"),
                        ));
                    }
                }
                let lifetime = range(init, "min", "max", [1.0; 2], props, name)?;
                let exponent = number(init.get("exponent"), 1., props, name)?;
                // Same bias law as sizerandom: min + u^exponent * (max - min).
                if exponent <= 0.
                    || exponent > 1_000_000.
                    || (exponent != 1. && lifetime[0] > lifetime[1])
                {
                    return Err(invalid(
                        name,
                        "particle lifetime endpoints or exponent outside limits",
                    ));
                }
                system.lifetime = lifetime;
                system.lifetime_exponent = exponent;
            }
            "sizerandom" => {
                for key in init.as_object().into_iter().flat_map(|value| value.keys()) {
                    if !matches!(key.as_str(), "name" | "id" | "min" | "max" | "exponent") {
                        return Err(unsupported(
                            name,
                            format!("particle size initializer {key}"),
                        ));
                    }
                }
                let size = range(init, "min", "max", [20.0; 2], props, name)?;
                let exponent = number(init.get("exponent"), 1., props, name)?;
                if size.iter().any(|value| *value <= 0. || *value > 1_000_000.)
                    || exponent <= 0.
                    || exponent > 1_000_000.
                    || (exponent != 1. && size[0] > size[1])
                {
                    return Err(invalid(
                        name,
                        "particle size endpoints, multiplier or exponent outside limits",
                    ));
                }
                system.size = size;
                system.size_exponent = exponent;
            }
            "turbulentvelocityrandom" => {
                if system.turbulent_velocity.is_some() {
                    return Err(unsupported(
                        name,
                        "duplicate turbulentvelocityrandom initializer",
                    ));
                }
                for key in init.as_object().into_iter().flat_map(|value| value.keys()) {
                    if !matches!(
                        key.as_str(),
                        "name"
                            | "id"
                            | "speedmin"
                            | "speedmax"
                            | "scale"
                            | "offset"
                            | "forward"
                            | "right"
                            | "timescale"
                            | "phasemin"
                            | "phasemax"
                    ) {
                        return Err(unsupported(
                            name,
                            format!("particle turbulence initializer {key}"),
                        ));
                    }
                }
                let field = ParticleTurbulentVelocity {
                    speed: range(init, "speedmin", "speedmax", [100., 250.], props, name)?,
                    scale: number(init.get("scale"), 1., props, name)?,
                    offset: number(init.get("offset"), 0., props, name)?,
                    forward: vector(init.get("forward"), [0., 1., 0.], props, name)?,
                    right: vector(init.get("right"), [0., 0., 1.], props, name)?,
                    time_scale: number(init.get("timescale"), 1., props, name)?,
                    phase: range(init, "phasemin", "phasemax", [0., 1.], props, name)?,
                };
                if !field.is_valid() {
                    return Err(invalid(
                        name,
                        "particle turbulence outside finite supported bounds",
                    ));
                }
                system.turbulent_velocity = Some(field);
            }
            "velocityrandom" => {
                if system.turbulent_velocity.is_some() {
                    return Err(unsupported(
                        name,
                        "velocityrandom after turbulentvelocityrandom initializer",
                    ));
                }
                system.velocity_min = vector(init.get("min"), [0.0; 3], props, name)?;
                system.velocity_max = vector(init.get("max"), [0.0; 3], props, name)?;
            }
            "rotationrandom" => {
                system.rotation_min = vector(init.get("min"), [0.; 3], props, name)?;
                system.rotation_max = vector(
                    init.get("max"),
                    [0., 0., std::f32::consts::TAU],
                    props,
                    name,
                )?;
            }
            "angularvelocityrandom" => {
                if angular_initializer {
                    return Err(unsupported(
                        name,
                        "duplicate angularvelocityrandom initializer",
                    ));
                }
                for key in init.as_object().into_iter().flat_map(|value| value.keys()) {
                    if !matches!(key.as_str(), "name" | "id" | "min" | "max" | "exponent") {
                        return Err(unsupported(
                            name,
                            format!("particle angular initializer {key}"),
                        ));
                    }
                }
                angular_initializer = true;
                angular_velocity_min = vector(init.get("min"), [0., 0., -5.], props, name)?;
                angular_velocity_max = vector(init.get("max"), [0., 0., 5.], props, name)?;
            }
            "mapsequencebetweencontrolpoints" => {
                if system.sequence.is_some() {
                    return Err(unsupported(name, "duplicate control point sequence"));
                }
                for key in init.as_object().into_iter().flat_map(|value| value.keys()) {
                    if !matches!(
                        key.as_str(),
                        "name"
                            | "id"
                            | "count"
                            | "limitbehavior"
                            | "controlpointstart"
                            | "controlpointend"
                    ) {
                        return Err(unsupported(
                            name,
                            format!("particle control point sequence {key}"),
                        ));
                    }
                }
                let count = number(init.get("count"), 10., props, name)?;
                let indices = [
                    number(init.get("controlpointstart"), 0., props, name)?,
                    number(init.get("controlpointend"), 1., props, name)?,
                ];
                if count.fract() != 0.
                    || !(2. ..=1024.).contains(&count)
                    || indices.iter().any(|index| {
                        index.fract() != 0. || !(0. ..MAX_CONTROL_POINTS as f32).contains(index)
                    })
                {
                    return Err(invalid(
                        name,
                        "particle control point sequence outside bounded profile",
                    ));
                }
                let mirror = match init.get("limitbehavior").and_then(Value::as_str) {
                    None | Some("repeat") => false,
                    Some("mirror") => true,
                    Some(other) => {
                        return Err(unsupported(
                            name,
                            format!("particle control point sequence limitbehavior {other}"),
                        ));
                    }
                };
                let [start, end] = indices.map(|index| {
                    resolve_point(control.points[index as usize], &model, general_size, name)
                });
                system.sequence = Some(crate::ParticleSequence {
                    start: start?,
                    end: end?,
                    count: count as u32,
                    mirror,
                });
            }
            // The instance colour replaces the drawn one (decision
            // `particles/instance-color-replaces-colorrandom`).
            "colorrandom" if modifiers.color.is_some() => {}
            "colorrandom" => {
                system.color_min =
                    vector(init.get("min"), [255.0; 3], props, name)?.map(|v| v / 255.0);
                system.color_max =
                    vector(init.get("max"), [255.0; 3], props, name)?.map(|v| v / 255.0);
            }
            feature => return Err(unsupported(name, format!("particle initializer {feature}"))),
        }
    }
    // Resolve seconds once so admission, death and normalized fades share the
    // same effective lifetime. Instance speed never scales this clock.
    let lifetime_multiplier = f64::from(modifiers.lifetime);
    for endpoint in &mut system.lifetime {
        let effective = f64::from(*endpoint) * lifetime_multiplier;
        if !effective.is_finite() || effective <= 0. || effective > 3600. {
            return Err(invalid(
                name,
                "particle effective lifetime outside (0,3600] seconds",
            ));
        }
        *endpoint = effective as f32;
    }
    system.max_count = live_capacity(
        capacity,
        system.rate,
        system.lifetime[0].max(system.lifetime[1]),
        system.emission_burst,
        name,
    )?;
    let mut movement_seen = false;
    let operators = array(data, "operator", name)?;
    let has_continuous = operators.iter().any(|op| {
        matches!(
            op.get("name").and_then(Value::as_str),
            Some("turbulence" | "vortex")
        )
    });
    let movement_count = operators
        .iter()
        .filter(|op| op.get("name").and_then(Value::as_str) == Some("movement"))
        .count();
    if movement_count > 1
        && operators
            .iter()
            .any(|op| op.get("name").and_then(Value::as_str) == Some("controlpointattract"))
    {
        return Err(unsupported(
            name,
            "ordered duplicate movement with pointer attraction",
        ));
    }
    // oscillateposition rides on the integrated path; the renderer samples the
    // field at the displaced point (decision `particles/turbulence-with-oscillateposition`).
    if has_continuous && movement_count != 1 {
        return Err(unsupported(
            name,
            "continuous turbulence or vortex requires one movement",
        ));
    }
    let (fade_count, osc_count) =
        operators.iter().fold((0usize, 0usize), |(fade, osc), op| {
            match op.get("name").and_then(Value::as_str) {
                Some("alphafade") => (fade + 1, osc),
                Some("oscillatealpha") => (fade, osc + 1),
                _ => (fade, osc),
            }
        });
    if osc_count > 0 && fade_count > 1 {
        return Err(unsupported(
            name,
            "duplicate alphafade in oscillation profile",
        ));
    }
    // alphafade and alphachange both ASSIGN initial alpha times their ramp
    // (upstream operator law), so the later of the two overwrites the earlier.
    let last_index = |kind: &str| {
        operators
            .iter()
            .rposition(|op| op.get("name").and_then(Value::as_str) == Some(kind))
    };
    let (last_fade, last_change) = (last_index("alphafade"), last_index("alphachange"));
    if fade_count > 0 && last_change.is_some() && osc_count > 0 {
        // The oscillator composition enum describes one assignment only.
        return Err(unsupported(
            name,
            "mixed alphafade/alphachange with oscillatealpha",
        ));
    }
    for (index, op) in operators.iter().enumerate() {
        match text(op, "name", name)? {
            "sizechange" => {
                if system.size_changes.len() == MAX_SIZE_CHANGES {
                    return Err(invalid(name, "particle sizechange count exceeds 64"));
                }
                for key in op.as_object().into_iter().flat_map(|value| value.keys()) {
                    if !matches!(
                        key.as_str(),
                        "name" | "id" | "starttime" | "endtime" | "startvalue" | "endvalue"
                    ) {
                        return Err(unsupported(name, format!("particle sizechange {key}")));
                    }
                }
                system.size_changes.push(ParticleSizeChange {
                    start_time: number(op.get("starttime"), 0., props, name)?,
                    end_time: number(op.get("endtime"), 1., props, name)?,
                    start_value: number(op.get("startvalue"), 1., props, name)?,
                    end_value: number(op.get("endvalue"), 0., props, name)?,
                });
            }
            "movement" => {
                let drag = drag(op, props, name)?;
                if movement_seen && (drag != 0. || system.linear_drag != 0.) {
                    return Err(unsupported(
                        name,
                        "ordered duplicate movement with nonzero drag",
                    ));
                }
                if drag != 0. || model.worldspace {
                    for key in op.as_object().into_iter().flat_map(|value| value.keys()) {
                        if !matches!(key.as_str(), "name" | "id" | "drag" | "gravity") {
                            return Err(unsupported(name, format!("particle movement {key}")));
                        }
                    }
                }
                movement_seen = true;
                system.linear_drag = drag;
                system.gravity = vector(op.get("gravity"), [0.0; 3], props, name)?;
            }
            "turbulence" => {
                if system.turbulence.is_some() || !movement_seen {
                    return Err(unsupported(
                        name,
                        "continuous turbulence requires one preceding movement",
                    ));
                }
                for key in op.as_object().into_iter().flat_map(|value| value.keys()) {
                    if !matches!(
                        key.as_str(),
                        "name"
                            | "id"
                            | "scale"
                            | "speedmin"
                            | "speedmax"
                            | "timescale"
                            | "phasemin"
                            | "phasemax"
                            | "mask"
                    ) && !AUDIO_RESPONSE_KEYS.contains(&key.as_str())
                    {
                        return Err(unsupported(
                            name,
                            format!("particle continuous turbulence {key}"),
                        ));
                    }
                }
                let field = ParticleTurbulence {
                    speed: range(op, "speedmin", "speedmax", [500., 1000.], props, name)?,
                    phase: range(op, "phasemin", "phasemax", [0.; 2], props, name)?,
                    scale: number(op.get("scale"), 0.005, props, name)?,
                    time_scale: number(op.get("timescale"), 0.01, props, name)?,
                    mask: vector(op.get("mask"), [1., 1., 0.], props, name)?,
                    audio: audio_response(op, Listener::Operator, props, name)?,
                };
                if !field.is_valid() || system.linear_drag < 0. {
                    return Err(invalid(
                        name,
                        "continuous turbulence outside finite ordered nonnegative-drag profile",
                    ));
                }
                system.turbulence = Some(field);
            }
            "angularmovement" => {
                if system.angular_motion.is_some() {
                    return Err(unsupported(name, "duplicate angularmovement operator"));
                }
                let drag = drag(op, props, name)?;
                for key in op.as_object().into_iter().flat_map(|value| value.keys()) {
                    if !matches!(key.as_str(), "name" | "id" | "force" | "drag") {
                        return Err(unsupported(
                            name,
                            format!("particle angular movement {key}"),
                        ));
                    }
                }
                system.angular_motion = Some(ParticleAngularMotion {
                    velocity_min: angular_velocity_min,
                    velocity_max: angular_velocity_max,
                    acceleration: vector(op.get("force"), [0.; 3], props, name)?,
                    drag,
                });
            }
            "colorchange" => {
                if system.color_change.is_some() {
                    return Err(unsupported(name, "duplicate colorchange operator"));
                }
                for key in op.as_object().into_iter().flat_map(|value| value.keys()) {
                    if !matches!(
                        key.as_str(),
                        "name" | "id" | "starttime" | "endtime" | "startvalue" | "endvalue"
                    ) {
                        return Err(unsupported(name, format!("particle colorchange {key}")));
                    }
                }
                let change = ParticleColorChange {
                    start_time: number(op.get("starttime"), 0., props, name)?,
                    end_time: number(op.get("endtime"), 1., props, name)?,
                    start_value: vector(op.get("startvalue"), [1.; 3], props, name)?,
                    end_value: vector(op.get("endvalue"), [1.; 3], props, name)?,
                };
                if !change.is_valid() {
                    return Err(invalid(
                        name,
                        "particle colorchange requires finite normalized times/RGB and ordered time endpoints",
                    ));
                }
                system.color_change = Some(change);
            }
            "alphachange" => {
                if system.alpha_change.is_some() {
                    return Err(unsupported(name, "duplicate alphachange operator"));
                }
                for key in op.as_object().into_iter().flat_map(|value| value.keys()) {
                    if !matches!(
                        key.as_str(),
                        "name" | "id" | "starttime" | "endtime" | "startvalue" | "endvalue"
                    ) {
                        return Err(unsupported(name, format!("particle alphachange {key}")));
                    }
                }
                let change = ParticleAlphaChange {
                    time: [
                        number(op.get("starttime"), 0., props, name)?,
                        number(op.get("endtime"), 1., props, name)?,
                    ],
                    value: [
                        number(op.get("startvalue"), 1., props, name)?,
                        number(op.get("endvalue"), 0., props, name)?,
                    ],
                };
                if !change.is_valid() {
                    return Err(invalid(
                        name,
                        "particle alphachange requires finite normalized ordered times/values",
                    ));
                }
                if last_fade.is_some_and(|fade| fade > index) {
                    continue; // Overwritten by a later alphafade assignment.
                }
                system.alpha_change = Some(change);
                system.alpha_composition = if system.alpha_oscillation.is_some() {
                    ParticleAlphaComposition::OscillationThenChange
                } else {
                    ParticleAlphaComposition::ChangeThenOscillation
                };
            }
            "oscillatealpha" => {
                if system.alpha_oscillation.is_some() {
                    return Err(unsupported(name, "duplicate oscillatealpha operators"));
                }
                for key in op.as_object().into_iter().flat_map(|value| value.keys()) {
                    if !matches!(
                        key.as_str(),
                        "name"
                            | "id"
                            | "frequencymin"
                            | "frequencymax"
                            | "scalemin"
                            | "scalemax"
                            | "phasemin"
                            | "phasemax"
                            | "blendinstart"
                            | "blendinend"
                    ) {
                        return Err(unsupported(name, format!("particle oscillatealpha {key}")));
                    }
                }
                // Explicit bounded port profile: authored zero-width blend-in is
                // fully active from creation. Other generic blending is refused.
                if (op.get("blendinstart").is_some() || op.get("blendinend").is_some())
                    && (op.get("blendinstart").is_none()
                        || op.get("blendinend").is_none()
                        || number(op.get("blendinstart"), 0., props, name)? != 0.
                        || number(op.get("blendinend"), 0., props, name)? != 0.)
                {
                    return Err(unsupported(
                        name,
                        "particle oscillatealpha nonzero or incomplete blend-in",
                    ));
                }
                let envelope = ParticleAlphaOscillation {
                    frequency: range(op, "frequencymin", "frequencymax", [0., 10.], props, name)?,
                    scale: range(op, "scalemin", "scalemax", [0., 1.], props, name)?,
                    phase: range(
                        op,
                        "phasemin",
                        "phasemax",
                        [0., std::f32::consts::TAU],
                        props,
                        name,
                    )?,
                };
                if !envelope.is_valid() {
                    return Err(invalid(
                        name,
                        "particle oscillatealpha bounds outside finite ordered profile",
                    ));
                }
                system.alpha_oscillation = Some(envelope);
                if system.alpha_change.is_some() {
                    system.alpha_composition = ParticleAlphaComposition::ChangeThenOscillation;
                }
            }
            "vortex" => {
                if !movement_seen {
                    return Err(unsupported(name, "vortex before movement"));
                }
                let vortex = vortex(op, &control.points, &model, general_size, props, name)?;
                system.control_points.vortices.push(vortex);
            }
            "controlpointattract" => {
                for key in op.as_object().into_iter().flat_map(|value| value.keys()) {
                    if !matches!(
                        key.as_str(),
                        "name" | "id" | "controlpoint" | "origin" | "scale" | "threshold"
                    ) {
                        return Err(unsupported(
                            name,
                            format!("particle controlpointattract {key}"),
                        ));
                    }
                }
                let index = number(op.get("controlpoint"), 0., props, name)?;
                let scale = number(op.get("scale"), 100., props, name)?;
                let threshold = number(op.get("threshold"), 1000., props, name)?;
                let origin = bounded_point(op.get("origin"), props, name)?;
                let attraction = ParticleControlPointAttract {
                    control_point: index as usize,
                    origin,
                    scale,
                    threshold,
                    before_movement: movement_count != 0 && !movement_seen,
                };
                if index.fract() != 0.
                    || !(0. ..MAX_CONTROL_POINTS as f32).contains(&index)
                    || !attraction.is_valid()
                {
                    return Err(invalid(
                        name,
                        "particle controlpointattract outside bounded profile",
                    ));
                }
                if !control.points[attraction.control_point].follows_pointer {
                    return Err(unsupported(
                        name,
                        "particle controlpointattract on a static control point",
                    ));
                }
                system.control_points.attractions.push(attraction);
            }
            "oscillateposition" => {
                system.oscillation_frequency =
                    range(op, "frequencymin", "frequencymax", [1.0; 2], props, name)?;
                system.oscillation_phase =
                    range(op, "phasemin", "phasemax", [0.0; 2], props, name)?;
                system.oscillation_scale =
                    range(op, "scalemin", "scalemax", [0.0; 2], props, name)?;
                system.oscillation_mask = vector(op.get("mask"), [1.0; 3], props, name)?;
            }
            "oscillatesize" => {
                if system.size_oscillation.is_some() {
                    return Err(unsupported(name, "duplicate oscillatesize operators"));
                }
                for key in op.as_object().into_iter().flat_map(|value| value.keys()) {
                    if !matches!(
                        key.as_str(),
                        "name"
                            | "id"
                            | "frequencymin"
                            | "frequencymax"
                            | "scalemin"
                            | "scalemax"
                            | "phasemin"
                            | "phasemax"
                    ) {
                        return Err(unsupported(name, format!("particle oscillatesize {key}")));
                    }
                }
                let envelope = ParticleSizeOscillation {
                    frequency: range(op, "frequencymin", "frequencymax", [0., 10.], props, name)?,
                    scale: range(op, "scalemin", "scalemax", [0.8, 1.2], props, name)?,
                    phase: range(
                        op,
                        "phasemin",
                        "phasemax",
                        [0., std::f32::consts::TAU],
                        props,
                        name,
                    )?,
                };
                if !envelope.is_valid() {
                    return Err(invalid(
                        name,
                        "particle oscillatesize outside finite ordered profile",
                    ));
                }
                system.size_oscillation = Some(envelope);
            }
            "alphafade" => {
                if osc_count > 0 {
                    for key in op.as_object().into_iter().flat_map(|value| value.keys()) {
                        if !matches!(key.as_str(), "name" | "id" | "fadeintime" | "fadeouttime") {
                            return Err(unsupported(
                                name,
                                format!("particle alphafade oscillation profile {key}"),
                            ));
                        }
                    }
                    if system.alpha_oscillation.is_some() {
                        system.alpha_composition = ParticleAlphaComposition::OscillationThenFade;
                    }
                }
                // An omitted time is the engine default 0.5 of the normalized life
                // (upstream `ObjectParser.cpp:834`; decision `scene/alphafade-default-half-life`), not "no fade".
                let fade = [
                    number(op.get("fadeintime"), 0.5, props, name)?,
                    number(op.get("fadeouttime"), 0.5, props, name)?,
                ];
                if last_change.is_some_and(|change| change > index) {
                    // Overwritten by a later alphachange; bounds still apply.
                    if fade.iter().any(|value| !(0.0..=1.0).contains(value)) {
                        return Err(invalid(name, "particle alphafade outside 0..1"));
                    }
                    continue;
                }
                [system.fade_in, system.fade_out] = fade;
            }
            feature => return Err(unsupported(name, format!("particle operator {feature}"))),
        }
    }
    if let Some(envelope) = system.size_oscillation {
        if !system.size_changes.is_empty() {
            return Err(unsupported(name, "mixed sizechange/oscillatesize profile"));
        }
        let max = f64::from(system.size[0].max(system.size[1]))
            * f64::from(system.size_multiplier)
            * 0.5
            * f64::from(envelope.scale[1]);
        if !max.is_finite() || max > MAX_HALF_SIZE {
            return Err(invalid(
                name,
                "particle oscillatesize exceeds half-size budget",
            ));
        }
    }
    let max_life = system.lifetime[0].max(system.lifetime[1]);
    let pointer_acceleration_bound: f64 = system
        .control_points
        .attractions
        .iter()
        .map(|attraction| f64::from(attraction.scale.abs()))
        .sum();
    if !drag_fits_f32(
        system.linear_drag,
        system.speed,
        max_life,
        system.velocity_min.map(|v| {
            v - system.turbulent_velocity.map_or(0., |field| field.speed[1])
                - system.emitter_speed[0]
                    .abs()
                    .max(system.emitter_speed[1].abs())
        }),
        system.velocity_max.map(|v| {
            v + system.turbulent_velocity.map_or(0., |field| field.speed[1])
                + system.emitter_speed[0]
                    .abs()
                    .max(system.emitter_speed[1].abs())
        }),
        system
            .gravity
            .map(|axis| f64::from(axis.abs()) + pointer_acceleration_bound),
        !system.control_points.attractions.is_empty(),
    ) || system.angular_motion.is_some_and(|motion| {
        !drag_fits_f32(
            motion.drag,
            system.speed,
            max_life,
            motion.velocity_min,
            motion.velocity_max,
            motion.acceleration.map(|axis| f64::from(axis.abs())),
            false,
        )
    }) {
        return Err(invalid(
            name,
            "particle drag exceeds finite lifetime motion envelope",
        ));
    }
    if system
        .size
        .iter()
        .any(|value| *value <= 0. || *value > 1_000_000.)
        || system.size_multiplier <= 0.
        || system.size_multiplier > 1_000_000.
        || system.size_exponent <= 0.
        || system.size_exponent > 1_000_000.
        || (system.size_exponent != 1. && system.size[0] > system.size[1])
    {
        return Err(invalid(
            name,
            "particle size endpoints, multiplier or exponent outside limits",
        ));
    }
    let max_birth_size =
        f64::from(system.size[0].max(system.size[1])) * f64::from(system.size_multiplier) * 0.5;
    for change in &system.size_changes {
        if !(0. ..=1.).contains(&change.start_time)
            || !(change.start_time..=1.).contains(&change.end_time)
            || [change.start_value, change.end_value]
                .into_iter()
                .any(|value| {
                    !(0. ..=1_000_000.).contains(&value)
                        || !(max_birth_size * f64::from(value)).is_finite()
                        || max_birth_size * f64::from(value) > MAX_HALF_SIZE
                })
        {
            return Err(invalid(
                name,
                "particle sizechange times, values or effective half-size outside limits",
            ));
        }
    }
    if angular_velocity_min
        .iter()
        .chain(&angular_velocity_max)
        .chain(
            system
                .angular_motion
                .iter()
                .flat_map(|motion| &motion.acceleration),
        )
        .any(|value| value.abs() > 1_000_000.)
    {
        return Err(invalid(
            name,
            "particle angular parameters outside supported range",
        ));
    }
    if system.lifetime.iter().any(|v| *v <= 0.0 || *v > 3600.0)
        || !(0. ..=crate::PARTICLE_MAX_PREWARM * crate::PARTICLE_MAX_PLAYBACK_RATE)
            .contains(&system.start_time)
        || !(0.0..=crate::PARTICLE_MAX_RATE).contains(&system.rate)
        || system.near_z <= 0.0
        || system.far_z <= system.near_z
        || !(0.01..3.13).contains(&system.perspective_fov)
        || !(0.0..=1.0).contains(&system.fade_in)
        || !(0.0..=1.0).contains(&system.fade_out)
    {
        return Err(invalid(
            name,
            "particle lifetime, prewarm, or rate outside limits",
        ));
    }
    let culled = passes[0].get("cullmode").and_then(Value::as_str) == Some("normal");
    let turns = system.rotation_min[..2] != [0.; 2]
        || system.rotation_max[..2] != [0.; 2]
        || system.angular_motion.is_some_and(|motion| {
            motion.velocity_min[..2] != [0.; 2]
                || motion.velocity_max[..2] != [0.; 2]
                || motion.acceleration[..2] != [0.; 2]
        });
    if culled && turns {
        return Err(unsupported(
            material_name,
            "particle back-face culling with X/Y sprite rotation",
        ));
    }
    if let Some(rope) = system.rope {
        if system.texture.static_image().is_none() || system.refraction.is_some() {
            return Err(unsupported(
                name,
                "particle rope requires a static non-refractive sprite",
            ));
        }
        if matches!(rope, crate::ParticleRope::Trail { .. }) && system.turbulence.is_some() {
            return Err(unsupported(
                name,
                "particle ropetrail with continuous turbulence",
            ));
        }
        if matches!(rope, crate::ParticleRope::Trail { .. })
            && !system.control_points.attractions.is_empty()
        {
            return Err(unsupported(
                name,
                "particle ropetrail with pointer attraction",
            ));
        }
        if rope.segments(system.max_count) > crate::ParticleRope::MAX_SEGMENTS {
            return Err(invalid(name, "particle rope segments exceed 65536"));
        }
    }
    check_preparation(options, name)?;
    if event.is_some() && system.operators_read_audio() {
        return Err(unsupported(name, "audio-driven operator in an event child"));
    }
    Ok(system)
}

fn drag(op: &Value, props: &Value, asset: &str) -> Result<f32, ContentError> {
    let drag = number(op.get("drag"), 0., props, asset)?;
    if drag.abs() > 1_000_000. {
        return Err(invalid(
            asset,
            "particle drag outside finite supported range",
        ));
    }
    Ok(drag)
}

// A conservative lifetime envelope, not a clamp: |v| <= (|v0|+|a|T)e^growth
// and |offset| <= (|v0|T+|a|T²/2)e^growth. Reject before any particle can vanish
// through nonfinite output. The renderer repeats this check for direct DTO input.
fn drag_fits_f32(
    drag: f32,
    speed: f32,
    lifetime: f32,
    min: [f32; 3],
    max: [f32; 3],
    force_bound: [f64; 3],
    check_unscaled_velocity: bool,
) -> bool {
    if drag == 0. || (speed == 0. && !check_unscaled_velocity) {
        return true;
    }
    let t = f64::from(lifetime);
    let growth = (-f64::from(drag) * t).max(0.);
    let speed = f64::from(speed.abs());
    // Bound both the scaled output velocity and the unscaled continuous track velocity.
    let velocity_scale = if check_unscaled_velocity {
        speed.max(1.)
    } else {
        speed
    };
    (0..3).all(|axis| {
        let velocity = f64::from(min[axis].abs().max(max[axis].abs()));
        let force = force_bound[axis];
        [
            velocity_scale * (velocity + force * t),
            speed * t * (velocity + 0.5 * force * t),
        ]
        .into_iter()
        .all(|bound| bound == 0. || bound.ln() + growth <= f64::from(f32::MAX).ln())
    })
}

#[cfg(test)]
mod atlas_profile_tests {
    use super::atlas_material_state;
    use serde_json::json;

    #[test]
    fn default_native_atlas_material_is_explicit_and_unknown_semantics_refuse() {
        let pass = json!({"cullmode":"nocull","depthtest":"disabled",
            "depthwrite":"disabled","textures":["atlas/sheet"],"combos":{},
            "constantshadervalues":{"ui_editor_properties_overbright":1}});
        atlas_material_state(&pass, "atlas-material").unwrap();
        for (key, value) in [
            ("combos", json!({"BLENDMODE": 1})),
            ("combos", json!({"SPRITESHEETBLEND": 1})),
            ("combos", json!([])),
            (
                "constantshadervalues",
                json!({"ui_editor_properties_overbright":"2"}),
            ),
            ("constantshadervalues", json!({"unknown":0})),
            ("textures", json!(["atlas/sheet", "unexpected-mask"])),
            ("depthtest", json!("enabled")),
            ("cullmode", json!("back")),
        ] {
            let mut changed = pass.clone();
            changed[key] = value;
            assert!(
                atlas_material_state(&changed, "atlas-material").is_err(),
                "{key}"
            );
        }
    }
}
