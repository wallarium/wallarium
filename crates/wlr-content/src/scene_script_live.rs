//! Live SceneScript bindings. The scene is loaded once from the plan with the
//! script state after `init` applied (create/destroy/order, every property);
//! later script states change only per-layer dynamic values, which this module
//! turns into renderer image states. Text is rasterized again only when its
//! string or point size changes.
use std::{collections::BTreeMap, path::Path};

use serde_json::Value;
use wlr_script_protocol::{LayerChanges, SceneOutcome, ScriptValue};

use super::{AppliedScene, SceneScriptPlan};
use crate::{
    ContentError, DecodedImage, ImageSource, Limits, ResolvedProject, Scene, SceneCpuBudget,
    SceneImage,
    assets::Assets,
    invalid,
    scene::hierarchy::{Links, Placement, local_placement},
    shader::prefetch::{Extension, Helpers, Plan},
};

/// Dynamic state of one drawn image, in the loader's units.
#[derive(Clone, Debug, PartialEq)]
pub struct ImageLayerState {
    /// Quad centre in scene coordinates (alignment applied).
    pub origin: [f32; 3],
    /// The layer's own origin, as in [`SceneImage::pivot`].
    pub pivot: [f32; 2],
    /// Unscaled quad size.
    pub size: [f32; 2],
    pub scale: [f32; 3],
    /// Euler angles as authored (only Z is drawn).
    pub angles: [f32; 3],
    /// Object colour and alpha, both in `0..=1`.
    pub color: [f32; 4],
    pub visible: bool,
}

/// New state for one image; `texture` replaces its pixels (rebuilt text).
#[derive(Debug)]
pub struct LiveLayerUpdate {
    pub image: usize,
    pub state: ImageLayerState,
    pub texture: Option<DecodedImage>,
    /// Required extent of a text effect chain when a new canvas is uploaded.
    pub canvas: Option<[u32; 2]>,
    replay: Option<TextReplay>,
}

impl LiveLayerUpdate {
    /// Carries an earlier raster across a later placement-only update.
    pub fn inherit_texture(&mut self, previous: Self) {
        if self.texture.is_none() {
            self.texture = previous.texture;
            self.canvas = previous.canvas;
            self.replay = previous.replay;
        }
    }
}

/// Result of feeding one layer's cumulative script changes.
#[derive(Debug)]
pub enum LayerChange {
    Unchanged,
    Render(LiveLayerUpdate),
    /// A new text raster failed; the optional update applies other changes
    /// using the previous raster (decision `scenescript/live-text-new-string-retries`).
    TextFailed {
        error: ContentError,
        update: Option<LiveLayerUpdate>,
    },
    /// A light object changed: write [`LiveLayers::lighting`] to the renderer.
    Lights,
    /// The layer draws no image (invisible at load, particle, sound, created
    /// model missing): its live changes cannot be shown.
    NotDrawn,
}

/// Scene loaded for live scripts and the binding of script layers to images.
#[derive(Debug)]
pub struct LiveScene {
    pub scene: Scene,
    pub layers: LiveLayers,
    /// Uniforms written from program values (`constant_script`).
    pub constants: Vec<ConstantBinding>,
}

/// One scripted uniform of one image, driven by one program's value
/// (decisions `scenescript/constant-script-scene-program`, `scenescript/material-constant-script-shared`). Its value kind equals the uniform's components.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConstantBinding {
    /// Program index in setup order.
    pub program: usize,
    pub image: usize,
    pub owner: crate::ScriptOwner,
    pub key: String,
    /// 1 float, 2..=4 vecN.
    pub components: u8,
}

/// Per script layer (authored, then created) binding to a drawn image.
pub struct LiveLayers {
    targets: Vec<Option<Target>>,
    /// Parent links when the scene has any: script values of a parent move,
    /// scale, turn and hide its descendants (decision `scene/script-values-local-cascade`). Boxed like the
    /// fonts: only scenes with parents carry it.
    tree: Option<Box<Tree>>,
    assets: Assets,
    props: Value,
    scene_asset: String,
    scene_size: [u32; 2],
    decoded_bytes: usize,
    decoded_limit: usize,
    /// Boxed: rarely used, and the live scene sits inline in the playback state.
    system_fonts: Box<crate::scene::LiveSystemFonts>,
    /// Script-driven light objects, when the scene has any.
    lights: Option<Box<LiveLights>>,
}

/// Light objects driven by scripts: layer-bound values (origin, angle,
/// colour, visibility) and detached numbers (intensity, radius, exponent).
#[derive(Debug)]
struct LiveLights {
    /// Post-`init` state as loaded; script values replace it per field.
    base: crate::SceneLighting,
    current: crate::SceneLighting,
    /// Script layer → index into `lights`.
    layers: std::collections::BTreeMap<usize, usize>,
    /// Program → light index and detached numeric property.
    programs: std::collections::BTreeMap<usize, (usize, LightNumber)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LightNumber {
    Intensity,
    Radius,
    Exponent,
}

impl LiveLights {
    fn layer(&mut self, light: usize, changes: &LayerChanges) -> bool {
        let (Some(base), Some(current)) = (
            self.base.lights.get(light),
            self.current.lights.get_mut(light),
        ) else {
            return false;
        };
        let f3 = |v: [f64; 3]| v.map(|n| n as f32);
        let next = crate::SceneLight {
            origin: changes.origin.map_or(base.origin, f3),
            angle: changes.angles.map_or(base.angle, |a| a[2] as f32),
            color: changes.color.map_or(base.color, f3),
            visible: changes.visible.unwrap_or(base.visible),
            ..current.clone()
        };
        let finite = next
            .origin
            .iter()
            .chain(&next.color)
            .chain(std::iter::once(&next.angle))
            .all(|v| v.is_finite() && v.abs() <= 1.0e8);
        if !finite || next == *current {
            return false;
        }
        *current = next;
        true
    }

    fn program(&mut self, light: usize, property: LightNumber, value: f64) -> bool {
        let Some(current) = self.current.lights.get_mut(light) else {
            return false;
        };
        let value = value as f32;
        if !value.is_finite() || value.abs() > 1.0e8 {
            return false;
        }
        let slot = match property {
            LightNumber::Intensity => &mut current.intensity,
            LightNumber::Radius if value >= 0.0 => &mut current.radius,
            LightNumber::Exponent => &mut current.exponent,
            LightNumber::Radius => return false,
        };
        if *slot == value {
            return false;
        }
        *slot = value;
        true
    }
}

impl std::fmt::Debug for LiveLayers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LiveLayers")
            .field("targets", &self.targets)
            .field("scene_size", &self.scene_size)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug, PartialEq)]
struct Effective {
    origin: [f32; 3],
    /// As in [`SceneImage::pivot`]: its own origin until placed under a parent.
    pivot: [f32; 2],
    scale: [f32; 3],
    angles: [f32; 3],
    color: [f32; 3],
    alpha: f32,
    visible: bool,
}

impl Effective {
    /// Authored (post-init) values overlaid with the cumulative script values.
    /// Colour and alpha are clamped like the capture snapshot always did.
    fn with(&self, changes: &LayerChanges) -> Self {
        let f3 = |v: [f64; 3]| v.map(|n| n as f32);
        let origin = changes.origin.map_or(self.origin, f3);
        Self {
            origin,
            pivot: [origin[0], origin[1]],
            scale: changes.scale.map_or(self.scale, f3),
            angles: changes.angles.map_or(self.angles, f3),
            color: changes
                .color
                .map_or(self.color, |c| f3(c).map(|n| n.clamp(0.0, 1.0))),
            alpha: changes
                .alpha
                .map_or(self.alpha, |a| (a as f32).clamp(0.0, 1.0)),
            visible: changes.visible.unwrap_or(self.visible),
        }
    }
}

#[derive(Debug)]
struct Target {
    image: usize,
    anchor: [f32; 2],
    size: [f32; 2],
    fullscreen_snapshot: bool,
    /// Post-init values. A fullscreen snapshot keeps the loader's frame
    /// placement. Other children start with placement local to the parent.
    base: Effective,
    current: ImageLayerState,
    applied: ImageLayerState,
    refused: bool,
    text: Option<TextTarget>,
    /// Last cumulative changes of a layer in a hierarchy, replayed when an
    /// ancestor moves.
    changes: LayerChanges,
}

/// Local placement of prepared linked layers and their ancestors, keyed by
/// object position, and the binding of script layers to those positions.
#[derive(Debug)]
struct Tree {
    links: Links,
    base: Vec<Option<Placement>>,
    now: Vec<Option<Placement>>,
    position: Vec<Option<usize>>,
    layer: Vec<Option<usize>>,
}

impl Tree {
    fn linked(&self, layer: usize) -> Option<(usize, Placement)> {
        let position = self.position.get(layer).copied().flatten()?;
        self.base[position].map(|placement| (position, placement))
    }

    /// World placement of a layer that is part of a hierarchy, and the origin
    /// of its topmost parent, from which the camera measures it.
    fn world(&self, layer: usize) -> Option<(Placement, [f32; 2])> {
        let (position, _) = self.linked(layer)?;
        let root = self.now[self.links.root(position)]?.origin;
        let world = self.links.world(position, |i| self.now[i].ok_or(())).ok()?;
        Some((world, [root[0], root[1]]))
    }

    /// Records a layer's script values; true when its placement changed.
    fn set(&mut self, layer: usize, changes: &LayerChanges) -> bool {
        let Some((position, base)) = self.linked(layer) else {
            return false;
        };
        let f3 = |v: [f64; 3]| v.map(|n| n as f32);
        let next = Placement {
            origin: changes.origin.map_or(base.origin, f3),
            scale: changes.scale.map_or(base.scale, f3),
            angles: changes.angles.map_or(base.angles, f3),
            visible: changes.visible.unwrap_or(base.visible),
        };
        self.now[position].replace(next) != Some(next)
    }

    fn descendants(&self, layer: usize) -> Vec<usize> {
        self.position
            .get(layer)
            .copied()
            .flatten()
            .map(|position| {
                self.links
                    .descendants(position)
                    .into_iter()
                    .filter_map(|p| self.layer[p])
                    .collect()
            })
            .unwrap_or_default()
    }
}

#[derive(Debug)]
struct TextTarget {
    object: Value,
    /// String and point size of the post-init (loaded) raster.
    base: String,
    base_pointsize: f64,
    /// String and point size of the current raster.
    current: String,
    current_pointsize: f64,
    /// Last failed string and point size, skipped until another raster succeeds.
    failed: Option<(String, f64)>,
    /// Raster centre offset in unrotated, unscaled layer space.
    local: [f32; 2],
    /// Enough to replay the last successful upload, including its pixel alignment.
    applied: Option<TextReplay>,
    canvas: Option<Box<TextCanvas>>,
}

#[derive(Debug)]
struct TextReplay {
    string: String,
    pointsize: f64,
    placement: Option<CanvasPlacement>,
}

#[derive(Debug, Clone, Copy)]
struct CanvasPlacement {
    extent: [u32; 2],
    offset: [i64; 2],
}

#[derive(Debug)]
struct TextCanvas {
    extent: [u32; 2],
    /// Transparent border reserved for the effect on each axis.
    margin: [u32; 2],
    /// Canvas centre offset in unrotated, unscaled layer space.
    local: [f32; 2],
    // The loaded scene owns its initial pixels. The live recipe keeps only
    // the ordered effect data and the placement flags needed to rebuild it.
    effects: Vec<crate::ImageEffect>,
    parallax_depth: [f32; 2],
    perspective: bool,
    blend_mode: crate::BlendMode,
    color_blend_mode: Option<u32>,
}

impl TextCanvas {
    fn new(image: &SceneImage, local: [f32; 2], margin: [u32; 2]) -> Self {
        Self {
            extent: image.source.extent(),
            margin,
            local,
            effects: image.effects.clone(),
            parallax_depth: image.parallax_depth,
            perspective: image.perspective,
            blend_mode: image.blend_mode,
            color_blend_mode: image.color_blend_mode,
        }
    }

    fn image(
        &self,
        pixels: DecodedImage,
        state: &ImageLayerState,
    ) -> Result<SceneImage, ContentError> {
        // The initial recipe is also used when a renderer is attached again.
        let mut effects = self.effects.clone();
        crate::shader::pass::resize_text_effects(&mut effects, [pixels.width, pixels.height])?;
        Ok(SceneImage {
            source: ImageSource::Texture(pixels),
            initially_visible: true,
            origin: state.origin,
            pivot: state.pivot,
            parallax_depth: self.parallax_depth,
            perspective: self.perspective,
            size: state.size,
            scale: state.scale,
            angles: state.angles,
            color: state.color,
            blend_mode: self.blend_mode,
            color_blend_mode: self.color_blend_mode,
            effects,
            puppet: None,
            mesh: None,
        })
    }
}

impl Effective {
    fn placed(mut self, world: Option<(Placement, [f32; 2])>) -> Self {
        if let Some((world, root)) = world {
            self.pivot = root;
            self.origin = world.origin;
            self.scale = world.scale;
            self.angles = world.angles;
            self.visible = world.visible;
        }
        self
    }
}

impl Target {
    fn image_state(&self, effective: &Effective) -> ImageLayerState {
        // The frame stays fixed even when scripts or ancestors move it.
        // Visibility still follows the hierarchy through `effective`.
        let placement = if self.fullscreen_snapshot {
            &self.base
        } else {
            effective
        };
        let mut origin = placement.origin;
        // Same expression as the loader's alignment shift.
        origin[0] += self.anchor[0] * self.size[0] * placement.scale[0] * 0.5;
        origin[1] += self.anchor[1] * self.size[1] * placement.scale[1] * 0.5;
        ImageLayerState {
            origin,
            pivot: placement.pivot,
            size: self.size,
            scale: placement.scale,
            angles: placement.angles,
            color: [
                effective.color[0],
                effective.color[1],
                effective.color[2],
                effective.alpha,
            ],
            visible: effective.visible,
        }
    }

    fn text_state(&self, effective: &Effective, local: [f32; 2]) -> ImageLayerState {
        let (sin, cos) = effective.angles[2].sin_cos();
        let offset = [local[0] * effective.scale[0], local[1] * effective.scale[1]];
        let mut state = self.image_state(effective);
        state.origin[0] = effective.origin[0] + cos * offset[0] - sin * offset[1];
        state.origin[1] = effective.origin[1] + sin * offset[0] + cos * offset[1];
        state
    }

    fn update_state(
        &mut self,
        state: ImageLayerState,
        raster: Option<(DecodedImage, TextReplay)>,
    ) -> Option<LiveLayerUpdate> {
        if raster.is_none() && state == self.current {
            return None;
        }
        self.current = state.clone();
        let (texture, replay) = raster.unzip();
        let canvas = replay
            .as_ref()
            .and_then(|replay| replay.placement.map(|placement| placement.extent));
        Some(LiveLayerUpdate {
            image: self.image,
            state,
            texture,
            canvas,
            replay,
        })
    }

    fn text_failed(
        &mut self,
        string: String,
        pointsize: f64,
        effective: &Effective,
        error: ContentError,
    ) -> LayerChange {
        let text = self
            .text
            .as_mut()
            .expect("rasterization needs a text target");
        text.failed = Some((string, pointsize));
        let local = text.local;
        let state = self.text_state(effective, local);
        LayerChange::TextFailed {
            error,
            update: self.update_state(state, None),
        }
    }
}

fn canvas_bytes([width, height]: [u32; 2]) -> usize {
    width as usize * height as usize * 4
}

/// Resolves placement on the original pixel grid and grows symmetrically if
/// needed (decision `scenescript/live-text-canvas-grows`).
fn canvas_placement(
    before: [u32; 2],
    centre: [f32; 2],
    local: [f32; 2],
    raster: [u32; 2],
    margin: [u32; 2],
    max_bytes: usize,
) -> Option<CanvasPlacement> {
    let max_side = crate::scene::CANVAS_MAX_SIDE;
    let delta = [
        f64::from(local[0]) - f64::from(centre[0]),
        f64::from(centre[1]) - f64::from(local[1]),
    ];
    if delta
        .iter()
        .any(|d| !d.is_finite() || d.abs() > f64::from(max_side))
    {
        return None;
    }
    let offset: [i64; 2] = std::array::from_fn(|axis| {
        // Half ties go towards the positive direction on either side of the
        // canvas edge, so adding an integer margin never changes rounding.
        ((f64::from(before[axis]) - f64::from(raster[axis])) * 0.5 + delta[axis] + 0.5).floor()
            as i64
    });
    let minimum: [u32; 2] = std::array::from_fn(|axis| {
        let size = i64::from(before[axis]);
        let margin = i64::from(margin[axis]);
        let start = offset[axis] - margin;
        let end = offset[axis] + i64::from(raster[axis]) + margin;
        let overhang = (-start).max(end - size).max(0);
        (size + 2 * overhang) as u32
    });
    if minimum.iter().any(|&side| side > max_side) || canvas_bytes(minimum) > max_bytes {
        return None;
    }
    let extent = if minimum == before {
        before
    } else {
        let preferred = std::array::from_fn(|axis| {
            let parity = before[axis] % 2;
            let grown = (3 * before[axis]).div_ceil(2);
            let grown = grown + u32::from(grown % 2 != parity);
            minimum[axis].max(grown.min(max_side - parity))
        });
        if canvas_bytes(preferred) <= max_bytes {
            preferred
        } else {
            minimum
        }
    };
    Some(CanvasPlacement {
        extent,
        offset: std::array::from_fn(|axis| {
            offset[axis] + i64::from((extent[axis] - before[axis]) / 2)
        }),
    })
}

impl CanvasPlacement {
    fn pixels(self, raster: &DecodedImage, asset: &str) -> Result<DecodedImage, ContentError> {
        crate::scene::place_in_canvas(raster, self.extent, self.offset)
            .ok_or_else(|| invalid(asset, "live text raster outside its canvas"))
    }
}

fn format_vec(values: &[f32]) -> Value {
    Value::String(
        values
            .iter()
            .map(|n| format!("{n}"))
            .collect::<Vec<_>>()
            .join(" "),
    )
}

impl SceneScriptPlan {
    /// Loads the scene with the post-`init` script outcome applied and binds
    /// every script layer to the image it draws.
    ///
    /// # Errors
    /// Snapshot identity mismatch, missing models and ordinary loader errors.
    pub fn load_live(
        &self,
        resolved: &ResolvedProject,
        assets_dir: Option<&Path>,
        outcome: &SceneOutcome,
        budget: SceneCpuBudget,
        options: Option<&crate::SceneLoadOptions<'_>>,
    ) -> Result<LiveScene, ContentError> {
        let assets = Assets::open(resolved.base_root(), assets_dir, Limits::default())?;
        self.load_live_in(resolved, &assets, outcome, budget, options, None)
    }

    /// [`Self::load_live`] for an outcome `init` has yet to produce: the
    /// prefetch pool starts on the authored scene, `init` runs while it
    /// works, and the load then extends the pool with its exact plan. Only
    /// exact request bytes and texture payloads are ever served, so a wrong
    /// guess costs work, not results. `None` from `init` ends the load with
    /// `Ok(None)` after the pool retires.
    ///
    /// # Errors
    /// As [`Self::load_live`]; a guess that fails to plan is not an error,
    /// but a cancellation or deadline it observed ends the load.
    pub fn load_live_speculative<T>(
        &self,
        resolved: &ResolvedProject,
        assets_dir: Option<&Path>,
        budget: SceneCpuBudget,
        options: Option<&crate::SceneLoadOptions<'_>>,
        init: impl FnOnce() -> Option<T>,
        outcome: impl Fn(&T) -> &SceneOutcome,
    ) -> Result<Option<(LiveScene, T)>, ContentError> {
        let helpers = options.map_or_else(Helpers::default, |_| Helpers::for_scene());
        let Some(options) = options.filter(|_| helpers.is_enabled()) else {
            let Some(state) = init() else {
                return Ok(None);
            };
            let live = self.load_live(resolved, assets_dir, outcome(&state), budget, options)?;
            return Ok(Some((live, state)));
        };
        // The guess and the load are one preparation and read one snapshot.
        let assets = Assets::open(resolved.base_root(), assets_dir, Limits::default())?;
        // Planning is part of the preparation: an interruption it observed ends it.
        let guess = crate::scene::unless_interrupted(crate::warning::with_speculative(|| {
            self.plan_authored(resolved, &assets, budget, options)
        }))?
        .unwrap_or_default();
        guess.load_extendable(options, helpers, |options, pool| {
            let Some(state) = init() else {
                return Ok(None);
            };
            let live = self.load_live_in(
                resolved,
                &assets,
                outcome(&state),
                budget,
                Some(options),
                Some(pool),
            )?;
            Ok(Some((live, state)))
        })
    }

    /// The prefetch plan of the scene as authored, before any script ran.
    fn plan_authored(
        &self,
        resolved: &ResolvedProject,
        assets: &Assets,
        budget: SceneCpuBudget,
        options: &crate::SceneLoadOptions<'_>,
    ) -> Result<Plan, ContentError> {
        let applied =
            self.apply_indexed(&self.authored_outcome(), |asset| assets.json(asset).is_ok())?;
        crate::scene::plan_scripted(
            resolved,
            assets,
            budget,
            options,
            crate::scene::ScriptLoad {
                applied: &applied,
                validate_hidden: None,
                pool: None,
            },
        )
    }

    fn load_live_in(
        &self,
        resolved: &ResolvedProject,
        assets: &Assets,
        outcome: &SceneOutcome,
        budget: SceneCpuBudget,
        options: Option<&crate::SceneLoadOptions<'_>>,
        pool: Option<&Extension<'_>>,
    ) -> Result<LiveScene, ContentError> {
        if &self.project != resolved.project() {
            return Err(invalid("scene script", "snapshot project changed"));
        }
        let assets = assets.view(crate::scene::scene_limits(budget));
        let applied = self.apply_indexed(outcome, |asset| assets.json(asset).is_ok())?;
        let validate_hidden = |assets: &Assets, position, image: &SceneImage| {
            if scripted_uniforms(image, self.project.file())?.is_empty() {
                return Ok(());
            }
            let layer = applied.positions.iter().position(|p| *p == Some(position));
            let target = layer.map(|layer| (layer, &applied.data["objects"][position]));
            // The live binding pass reports successful fallback diagnostics once.
            crate::warning::with_speculative(|| {
                self.constant_bindings(assets, [(0, image, target)])
                    .map(drop)
            })
        };
        let mut image_objects = Vec::new();
        let (mut scene, decoded_bytes) = crate::scene::load_scene_scripted(
            resolved,
            &assets,
            budget,
            options,
            crate::scene::ScriptLoad {
                applied: &applied,
                validate_hidden: Some(&validate_hidden),
                pool,
            },
            Some(&mut image_objects),
        )?;
        let AppliedScene {
            data, positions, ..
        } = applied;
        self.defer_script_sounds(&mut scene);
        let name = self.project.file();
        let props = self.project.properties().clone();
        let objects = data["objects"]
            .as_array()
            .ok_or_else(|| invalid(name, "objects array"))?;
        let centre = [scene.width as f32 / 2.0, scene.height as f32 / 2.0, 0.0];
        let links = Links::parse(objects, name)?;
        let tree = if links.any() {
            let base = crate::warning::with_speculative(|| {
                let mut base = vec![None; objects.len()];
                for (index, binding) in image_objects.iter().enumerate() {
                    if binding.is_none() || !links.linked(index) {
                        continue;
                    }
                    for index in std::iter::once(index).chain(links.ancestors(index)) {
                        if base[index].is_none() {
                            base[index] = Some(local_placement(
                                &objects[index],
                                links.parent(index).is_some(),
                                centre,
                                &props,
                                name,
                            )?);
                        }
                    }
                }
                Ok::<_, ContentError>(base)
            })?;
            let mut layer = vec![None; objects.len()];
            for (index, position) in positions.iter().enumerate() {
                if let Some(position) = position {
                    layer[*position] = Some(index);
                }
            }
            Some(Box::new(Tree {
                links,
                now: base.clone(),
                base,
                position: positions.clone(),
                layer,
            }))
        } else {
            None
        };
        let mut targets = Vec::with_capacity(positions.len());
        // Image → (script layer, written object position), first layer wins.
        let mut image_layers = std::collections::BTreeMap::new();
        for (layer, &position) in positions.iter().enumerate() {
            let bound = position.and_then(|p| Some((p, image_objects.get_mut(p)?.take()?)));
            let Some((position, binding)) = bound else {
                targets.push(None);
                continue;
            };
            let image_index = binding.index;
            let fullscreen_snapshot = binding.fullscreen_snapshot;
            image_layers.entry(image_index).or_insert((layer, position));
            let object = &objects[position];
            let image = &scene.images[image_index];
            let local = tree.as_ref().and_then(|tree| tree.linked(layer));
            let (origin, scale, angles) = if fullscreen_snapshot {
                (image.origin, image.scale, image.angles)
            } else if let Some((_, local)) = local {
                (local.origin, local.scale, local.angles)
            } else {
                let origin = crate::scene::vector(object.get("origin"), centre, &props, name)?;
                (origin, image.scale, image.angles)
            };
            let base = Effective {
                origin,
                pivot: [origin[0], origin[1]],
                scale,
                angles,
                color: [image.color[0], image.color[1], image.color[2]],
                alpha: image.color[3],
                visible: image.initially_visible,
            };
            let world = tree.as_ref().and_then(|tree| tree.world(layer));
            let placed = base.clone().placed(world);
            let text = if let Some(raster) = binding.text {
                let pointsize = outcome.layers[layer]
                    .changes
                    .pointsize
                    .unwrap_or(f64::from(raster.pointsize));
                let canvas = raster
                    .canvas_margin
                    .map(|margin| Box::new(TextCanvas::new(image, raster.local, margin)));
                // Keep only the authored layout inputs for restore. World
                // placement already lives in ImageLayerState.
                let mut object = object.clone();
                object["origin"] = Value::from("0 0 0");
                object["scale"] = Value::from("1 1 1");
                object["angles"] = Value::from("0 0 0");
                Some(TextTarget {
                    object,
                    base: raster.string.clone(),
                    base_pointsize: pointsize,
                    current: raster.string,
                    // Track the script's size after fallback so unchanged updates keep the raster.
                    current_pointsize: pointsize,
                    failed: None,
                    local: raster.local,
                    applied: None,
                    canvas,
                })
            } else {
                None
            };
            let anchor = if text.is_some() || fullscreen_snapshot {
                [0.0; 2]
            } else {
                crate::scene::image_alignment(object, name)?
            };
            let initial = ImageLayerState {
                origin: image.origin,
                pivot: image.pivot,
                size: image.size,
                scale: image.scale,
                angles: image.angles,
                color: image.color,
                visible: image.initially_visible,
            };
            let mut target = Target {
                image: image_index,
                anchor,
                size: image.size,
                fullscreen_snapshot,
                base,
                current: initial.clone(),
                applied: initial,
                refused: false,
                text,
                changes: LayerChanges::default(),
            };
            if target.text.is_none() {
                target.current = target.image_state(&placed);
                target.applied = target.current.clone();
            }
            targets.push(Some(target));
        }
        let lights = self.live_lights(&data, &props, &positions)?;
        let constants = self.constant_bindings(
            &assets,
            scene.images.iter().enumerate().map(|(image_index, image)| {
                let target = image_layers
                    .get(&image_index)
                    .map(|&(layer, position)| (layer, &objects[position]));
                (image_index, image, target)
            }),
        )?;
        Ok(LiveScene {
            constants,
            layers: LiveLayers {
                targets,
                tree,
                assets: assets.into_live(),
                props,
                scene_asset: name.to_owned(),
                scene_size: [scene.width, scene.height],
                decoded_bytes,
                decoded_limit: budget.bytes(),
                system_fonts: Box::new(crate::scene::live_system_fonts()),
                lights,
            },
            scene,
        })
    }

    /// Binds script layers and detached numeric programs to the light
    /// objects of the loaded (post-`init`) scene.
    fn live_lights(
        &self,
        data: &Value,
        props: &Value,
        positions: &[Option<usize>],
    ) -> Result<Option<Box<LiveLights>>, ContentError> {
        let lighting = crate::scene::scene_lighting(data, props, self.project.file())?;
        if lighting.lights.is_empty() {
            return Ok(None);
        }
        let light_at = |position: usize| {
            lighting
                .lights
                .iter()
                .position(|light| light.object == position)
        };
        let layers = positions
            .iter()
            .enumerate()
            .filter_map(|(layer, position)| Some((layer, light_at((*position)?)?)))
            .collect();
        let mut programs = std::collections::BTreeMap::new();
        for (program, target) in self.program_targets().enumerate() {
            let Some((object, key)) = target else {
                continue;
            };
            let property = match key {
                Some("intensity") => LightNumber::Intensity,
                Some("radius") => LightNumber::Radius,
                Some("exponent") => LightNumber::Exponent,
                _ => continue,
            };
            if let Some(light) = positions.get(object).copied().flatten().and_then(light_at) {
                programs.insert(program, (light, property));
            }
        }
        Ok(Some(Box::new(LiveLights {
            base: lighting.clone(),
            current: lighting,
            layers,
            programs,
        })))
    }
}

/// `(owner, key) → components` of one image's scripted uniforms.
fn scripted_uniforms(
    image: &crate::SceneImage,
    asset: &str,
) -> Result<std::collections::BTreeMap<(crate::ScriptOwner, String), u8>, ContentError> {
    let base = match &image.source {
        ImageSource::AuthoredBase(pass) => Some(pass.as_ref()),
        _ => None,
    };
    let effects = image.effects.iter().filter_map(|effect| match effect {
        crate::ImageEffect::AuthoredPass(pass) => Some(pass.as_ref()),
        _ => None,
    });
    let mut out = std::collections::BTreeMap::new();
    for uniform in base
        .into_iter()
        .chain(effects)
        .flat_map(|pass| &pass.uniforms)
    {
        for scripted in &uniform.scripted {
            let previous = out.insert((scripted.owner, scripted.key.clone()), scripted.components);
            if previous.is_some_and(|components| components != scripted.components) {
                return Err(crate::unsupported(
                    asset,
                    format!(
                        "constant_script {}: stages declare different uniform types",
                        scripted.key
                    ),
                ));
            }
        }
    }
    Ok(out)
}

fn value_components(value: &ScriptValue) -> Option<u8> {
    match value {
        ScriptValue::Number(_) => Some(1),
        ScriptValue::Vec2(_) => Some(2),
        ScriptValue::Vec3(_) => Some(3),
        ScriptValue::Vec4(_) => Some(4),
        ScriptValue::Bool(_) | ScriptValue::Text(_) => None,
    }
}

impl SceneScriptPlan {
    /// Binds every scripted uniform of the loaded scene to the program that
    /// drives it. A uniform without a program refuses the scene (it would stay
    /// frozen silently); a value kind that differs from the uniform's type, or
    /// a layer sharing a material program that reads `thisLayer`, refuses only
    /// that layer's binding: its uniform keeps the authored value.
    fn constant_bindings<'scene>(
        &self,
        assets: &Assets,
        images: impl IntoIterator<Item = (usize, &'scene SceneImage, Option<(usize, &'scene Value)>)>,
    ) -> Result<Vec<ConstantBinding>, ContentError> {
        use super::ConstantTarget;
        let name = self.project.file();
        let mut instance = std::collections::BTreeMap::new();
        let mut base_instance = std::collections::BTreeMap::new();
        let mut material = std::collections::BTreeMap::new();
        for program in 0..self.program_count() {
            match self.constant_target(program) {
                Some(ConstantTarget::Instance {
                    object,
                    effect,
                    pass,
                    key,
                }) => {
                    instance.insert((object, effect, pass, key), program);
                }
                Some(ConstantTarget::BaseInstance { object, key }) => {
                    base_instance.insert((object, key), program);
                }
                Some(ConstantTarget::Material {
                    material: path,
                    key,
                }) => {
                    material.insert((path, key), program);
                }
                None => {}
            }
        }
        let mut bindings = Vec::new();
        for (image_index, image, target) in images {
            let uniforms = scripted_uniforms(image, name)?;
            if uniforms.is_empty() {
                continue;
            }
            let (layer, object) = target.ok_or_else(|| {
                crate::unsupported(name, "constant_script on an image without a script layer")
            })?;
            let object_material = super::object_material(assets, object);
            let instance_constants = object
                .get("instance")
                .and_then(|instance| instance.get("constantshadervalues"));
            for ((owner, key), components) in uniforms {
                let program = match owner {
                    crate::ScriptOwner::Effect { effect, pass } => {
                        instance.get(&(layer, effect, pass, key.as_str())).copied()
                    }
                    crate::ScriptOwner::Base
                        if instance_constants
                            .is_some_and(|constants| constants.get(&key).is_some()) =>
                    {
                        base_instance.get(&(layer, key.as_str())).copied()
                    }
                    crate::ScriptOwner::Base => object_material
                        .as_deref()
                        .and_then(|path| material.get(&(path, key.as_str())).copied()),
                };
                let Some(program) = program else {
                    return Err(crate::unsupported(
                        name,
                        format!(
                            "constant_script {key}: no SceneScript program drives this uniform"
                        ),
                    ));
                };
                let script = self.program(program).expect("program index from the plan");
                let layer_name = object.get("name").and_then(Value::as_str).unwrap_or("?");
                if value_components(&script.value) != Some(components) {
                    crate::warning::warn(
                        name,
                        format!(
                            "layer {layer_name:?}: constant_script {key}: script value kind does \
                             not match the uniform's {components} components; the authored value stays"
                        ),
                    );
                    continue;
                }
                if owner == crate::ScriptOwner::Base
                    && script.layer as usize != layer
                    && script.source.contains("thisLayer")
                {
                    crate::warning::warn(
                        name,
                        format!(
                            "layer {layer_name:?}: constant_script {key} reads thisLayer and its \
                             material program belongs to another layer; the authored value stays"
                        ),
                    );
                    continue;
                }
                bindings.push(ConstantBinding {
                    program,
                    image: image_index,
                    owner,
                    key,
                    components,
                });
            }
        }
        Ok(bindings)
    }
}

impl LiveLayers {
    /// Number of script layers known at load (authored plus init-created).
    #[must_use]
    pub fn len(&self) -> usize {
        self.targets.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.targets.is_empty()
    }

    /// Current light state of the scene, when it has light objects.
    #[must_use]
    pub fn lighting(&self) -> Option<&crate::SceneLighting> {
        self.lights.as_ref().map(|lights| &lights.current)
    }

    /// Feeds a detached numeric program value. `None`: the program does not
    /// drive a light; `Some(changed)` otherwise.
    pub fn light_program(&mut self, program: usize, value: f64) -> Option<bool> {
        let lights = self.lights.as_mut()?;
        let &(light, property) = lights.programs.get(&program)?;
        Some(lights.program(light, property, value))
    }

    /// Image drawn for a script layer, if any.
    #[must_use]
    pub fn image(&self, layer: usize) -> Option<usize> {
        self.targets.get(layer)?.as_ref().map(|t| t.image)
    }

    /// Unscaled size of the last applied image state for a script layer.
    #[must_use]
    pub fn image_size(&self, layer: usize) -> Option<[f32; 2]> {
        self.targets.get(layer)?.as_ref().map(|t| t.applied.size)
    }

    /// Last applied layer states for a renderer built after `prepare_scene`.
    pub fn states(&self) -> impl Iterator<Item = (usize, &ImageLayerState)> {
        self.targets
            .iter()
            .flatten()
            .map(|target| (target.image, &target.applied))
    }

    /// Rebuilds acknowledged text in the scene before renderer preparation.
    /// Each replacement takes the place of the previously loaded CPU canvas.
    /// Returns the errors of individual layers whose previous image was kept.
    #[must_use]
    pub fn prepare_scene(&self, scene: &mut Scene) -> BTreeMap<usize, ContentError> {
        let mut errors = BTreeMap::new();
        for target in self.targets.iter().flatten() {
            let Some(text) = &target.text else {
                continue;
            };
            let Some(replay) = &text.applied else {
                continue;
            };
            let result = scene
                .images
                .get_mut(target.image)
                .ok_or_else(|| {
                    invalid(
                        &self.scene_asset,
                        "missing live text image during preparation",
                    )
                })
                .and_then(|destination| {
                    self.restore_text(destination, text, replay, &target.applied)
                });
            if let Err(error) = result {
                errors.insert(target.image, error);
            }
        }
        errors
    }

    fn restore_text(
        &self,
        destination: &mut SceneImage,
        text: &TextTarget,
        replay: &TextReplay,
        state: &ImageLayerState,
    ) -> Result<(), ContentError> {
        let mut object = text.object.clone();
        object["pointsize"] = Value::from(replay.pointsize);
        let (image, _) = crate::scene::rebuild_text(
            &self.assets,
            &self.system_fonts,
            &object,
            &self.props,
            &self.scene_asset,
            self.scene_size,
            &replay.string,
        )?;
        let ImageSource::Texture(raster) = image.source else {
            return Err(invalid(&self.scene_asset, "text raster source"));
        };
        if let (Some(placement), Some(canvas)) = (replay.placement, &text.canvas) {
            let pixels = placement.pixels(&raster, &self.scene_asset)?;
            *destination = canvas.image(pixels, state)?;
        } else {
            destination.source = ImageSource::Texture(raster);
            destination.size = state.size;
        }
        Ok(())
    }

    /// Remembers a successful render commit. Pixels are transient upload data.
    pub fn acknowledge(&mut self, update: LiveLayerUpdate) {
        if let Some(target) = self
            .targets
            .iter_mut()
            .flatten()
            .find(|t| t.image == update.image)
        {
            target.applied = update.state;
            if let Some(replay) = update.replay
                && let Some(text) = &mut target.text
            {
                text.applied = Some(replay);
            }
        }
    }

    /// Releases a refused layer's speculative growth charge.
    pub fn reject(&mut self, image: usize) {
        let Some(target) = self.targets.iter_mut().flatten().find(|t| t.image == image) else {
            return;
        };
        target.refused = true;
        if let Some(canvas) = target.text.as_mut().and_then(|text| text.canvas.as_mut()) {
            let applied = target.applied.size.map(|side| side as u32);
            self.decoded_bytes -= canvas_bytes(canvas.extent) - canvas_bytes(applied);
            canvas.extent = applied;
        }
    }

    /// Removes the live target of a layer omitted during GPU admission.
    /// Its script layer and any descendants retain their original indices.
    pub fn discard_image(&mut self, image: usize) {
        self.reject(image);
        if let Some(target) = self
            .targets
            .iter_mut()
            .find(|target| target.as_ref().is_some_and(|target| target.image == image))
        {
            *target = None;
        }
    }

    /// Ports an effect chain to the extent of the supplied text upload.
    ///
    /// # Errors
    /// Refuses an unknown canvas or a new extent outside authored pass limits.
    pub fn canvas_image(
        &self,
        image: usize,
        state: &ImageLayerState,
        pixels: DecodedImage,
    ) -> Result<SceneImage, ContentError> {
        let canvas = self
            .targets
            .iter()
            .flatten()
            .find(|t| t.image == image)
            .and_then(|t| t.text.as_ref())
            .and_then(|t| t.canvas.as_ref())
            .ok_or_else(|| invalid(&self.scene_asset, "unknown live text canvas"))?;
        canvas.image(pixels, state)
    }

    /// Feeds a layer's cumulative script changes. Text is rasterized only when
    /// its string or point size differs from the current raster. A failed text
    /// rebuild retains the raster and skips that string and point size on later
    /// refreshes (decision `scenescript/live-text-new-string-retries`).
    ///
    /// When the layer's placement or visibility changed and it has
    /// descendants, their new states are appended to `cascade` (decision `scene/script-values-local-cascade`).
    ///
    /// # Errors
    /// Returns an error if the text loader supplies an unexpected image source.
    pub fn update(
        &mut self,
        layer: usize,
        changes: &LayerChanges,
        cascade: &mut Vec<LiveLayerUpdate>,
    ) -> Result<LayerChange, ContentError> {
        let moved = self
            .tree
            .as_mut()
            .is_some_and(|tree| tree.set(layer, changes));
        let own = if let Some(lights) = self.lights.as_mut()
            && let Some(&light) = lights.layers.get(&layer)
        {
            if lights.layer(light, changes) {
                LayerChange::Lights
            } else {
                LayerChange::Unchanged
            }
        } else {
            self.refresh(layer, Some(changes))?
        };
        if moved {
            let descendants = self
                .tree
                .as_ref()
                .map(|tree| tree.descendants(layer))
                .unwrap_or_default();
            for descendant in descendants {
                if let LayerChange::Render(update) = self.refresh(descendant, None)? {
                    cascade.push(update);
                }
            }
        }
        Ok(own)
    }

    /// New state of one layer from its own changes (`None`: the last ones fed)
    /// and its ancestors' current placement.
    fn refresh(
        &mut self,
        layer: usize,
        changes: Option<&LayerChanges>,
    ) -> Result<LayerChange, ContentError> {
        let world = self.tree.as_ref().and_then(|tree| tree.world(layer));
        let Some(Some(target)) = self.targets.get_mut(layer) else {
            return Ok(LayerChange::NotDrawn);
        };
        if target.refused {
            return Ok(LayerChange::Unchanged);
        }
        // Descendant refreshes only replay placement and visibility.
        let try_raster = changes.is_some();
        let stored;
        let changes = match changes {
            Some(changes) => {
                if world.is_some() {
                    target.changes.clone_from(changes);
                }
                changes
            }
            None => {
                stored = target.changes.clone();
                &stored
            }
        };
        let effective = target.base.with(changes).placed(world);
        let mut replacement = None;
        let state = if let Some(text) = &target.text {
            let string = changes.text.as_deref().unwrap_or(&text.base);
            let pointsize = changes.pointsize.unwrap_or(text.base_pointsize);
            if string.is_empty() {
                // Scripts hide text with an empty (originally NUL) string.
                let mut state = target.text_state(&effective, text.local);
                state.visible = false;
                state
            } else if !try_raster
                || text
                    .failed
                    .as_ref()
                    .is_some_and(|(failed, size)| failed.as_str() == string && *size == pointsize)
                || (string == text.current && pointsize == text.current_pointsize)
            {
                target.text_state(&effective, text.local)
            } else {
                let mut object = text.object.clone();
                object["origin"] = format_vec(&effective.origin);
                object["scale"] = format_vec(&effective.scale);
                object["angles"] = format_vec(&effective.angles);
                object["color"] = format_vec(&effective.color);
                object["alpha"] = Value::from(f64::from(effective.alpha));
                object["pointsize"] = Value::from(pointsize);
                let (image, local) = match crate::scene::rebuild_text(
                    &self.assets,
                    &self.system_fonts,
                    &object,
                    &self.props,
                    &self.scene_asset,
                    self.scene_size,
                    string,
                ) {
                    Ok(rebuilt) => rebuilt,
                    Err(error) => {
                        return Ok(target.text_failed(
                            string.to_owned(),
                            pointsize,
                            &effective,
                            error,
                        ));
                    }
                };
                let ImageSource::Texture(raster) = image.source else {
                    return Err(invalid(&self.scene_asset, "text raster source"));
                };
                let (pixels, placement) = if let Some(canvas) = &text.canvas {
                    let other_images = self.decoded_bytes - canvas_bytes(canvas.extent);
                    let prepared = canvas_placement(
                        canvas.extent,
                        canvas.local,
                        local,
                        [raster.width, raster.height],
                        canvas.margin,
                        self.decoded_limit - other_images,
                    )
                    .ok_or_else(|| {
                        invalid(
                            &self.scene_asset,
                            "live text canvas exceeds 4096 pixels or scene decoded image budget",
                        )
                    })
                    .and_then(|placement| {
                        placement
                            .pixels(&raster, &self.scene_asset)
                            .map(|pixels| (pixels, Some(placement)))
                    });
                    match prepared {
                        Ok(prepared) => prepared,
                        Err(error) => {
                            return Ok(target.text_failed(
                                string.to_owned(),
                                pointsize,
                                &effective,
                                error,
                            ));
                        }
                    }
                } else {
                    (raster, None)
                };
                // Publish raster state only after the replacement pixels are ready.
                let string = string.to_owned();
                let text = target.text.as_mut().expect("matched text target");
                let replay = TextReplay {
                    string: string.clone(),
                    pointsize,
                    placement,
                };
                text.current = string;
                text.current_pointsize = pointsize;
                text.failed = None;
                replacement = Some((pixels, replay));
                if let Some(placement) = placement {
                    let canvas = text
                        .canvas
                        .as_mut()
                        .expect("placement was computed for a canvas");
                    self.decoded_bytes = self.decoded_bytes - canvas_bytes(canvas.extent)
                        + canvas_bytes(placement.extent);
                    canvas.extent = placement.extent;
                    target.size = placement.extent.map(|side| side as f32);
                    let centre = canvas.local;
                    target.text_state(&effective, centre)
                } else {
                    text.local = local;
                    target.size = image.size;
                    ImageLayerState {
                        origin: image.origin,
                        pivot: effective.pivot,
                        size: image.size,
                        scale: image.scale,
                        angles: image.angles,
                        color: image.color,
                        visible: effective.visible,
                    }
                }
            }
        } else {
            target.image_state(&effective)
        };
        Ok(target
            .update_state(state, replacement)
            .map_or(LayerChange::Unchanged, LayerChange::Render))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefetch_runs_while_init_is_still_waiting() {
        use crate::shader::{
            model::{CompileRequest, CompileResponse},
            with_scene_shader_prefetch_threads,
            worker::{ShaderCompileHost, ShaderHostError, serve},
        };
        use std::sync::{Condvar, Mutex};
        use std::time::{Duration, Instant};
        use std::{fs, path::PathBuf};

        struct Fixture(PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        /// Answers in process and tells whoever waits that a request ran.
        #[derive(Default)]
        struct FirstRequest {
            ran: Mutex<bool>,
            signal: Condvar,
        }
        impl ShaderCompileHost for FirstRequest {
            fn transact(
                &self,
                request: &CompileRequest,
                _: Instant,
                _: &dyn Fn() -> bool,
            ) -> Result<CompileResponse, ShaderHostError> {
                *self.ran.lock().unwrap() = true;
                self.signal.notify_all();
                let bytes = serde_json::to_vec(request).unwrap();
                Ok(serve(serde_json::from_slice(&bytes).unwrap()))
            }
        }

        fn authored(outcome: &SceneOutcome) -> &SceneOutcome {
            outcome
        }

        let fixture = Fixture(
            std::env::temp_dir().join(format!("wlr-live-prefetch-init-{}", std::process::id())),
        );
        for dir in ["models", "materials", "shaders"] {
            fs::create_dir_all(fixture.0.join(dir)).unwrap();
        }
        let write = |name: &str, bytes: &[u8]| fs::write(fixture.0.join(name), bytes).unwrap();
        write(
            "project.json",
            br#"{"type":"scene","title":"prefetch before init","file":"scene.json"}"#,
        );
        write(
            "scene.json",
            br#"{"general":{"orthogonalprojection":{"width":64,"height":32}},"objects":[
                {"image":"models/sq.json","size":"8 8",
                 "origin":{"value":"8 16 0","script":"export function update(v){return v}"}}
            ]}"#,
        );
        write("models/sq.json", br#"{"material":"materials/sq.json"}"#);
        // An authored (not native) base: its Prepare is the planned request.
        write(
            "materials/sq.json",
            br#"{"passes":[{"shader":"plain","blending":"translucent","textures":["white"]}]}"#,
        );
        write(
            "shaders/plain.vert",
            include_bytes!("shader/reference/genericimage2.vert"),
        );
        write(
            "shaders/plain.frag",
            include_bytes!("shader/reference/genericimage2.frag"),
        );
        let mut tex = b"TEXV0005\0TEXI0001\0".to_vec();
        for word in [0u32, 2, 2, 2, 2, 2, 0] {
            tex.extend_from_slice(&word.to_le_bytes());
        }
        tex.extend_from_slice(b"TEXB0001\0");
        for word in [1u32, 1, 2, 2, 16] {
            tex.extend_from_slice(&word.to_le_bytes());
        }
        tex.extend_from_slice(&[255; 16]);
        write("materials/white.tex", &tex);

        let resolved = crate::resolve_project(&fixture.0, &BTreeMap::new()).unwrap();
        let plan = SceneScriptPlan::read(&resolved, None).unwrap().unwrap();
        let host = FirstRequest::default();
        let options = crate::SceneLoadOptions {
            shader_host: &host,
            deadline: Instant::now() + Duration::from_secs(30),
            cancel: &|| false,
        };
        let loaded = with_scene_shader_prefetch_threads(2, || {
            plan.load_live_speculative(
                &resolved,
                None,
                SceneCpuBudget::default(),
                Some(&options),
                || {
                    // `init` answers only once the pool has run a request.
                    let ran = host.ran.lock().unwrap();
                    let (ran, _) = host
                        .signal
                        .wait_timeout_while(ran, Duration::from_secs(30), |ran| !*ran)
                        .unwrap();
                    ran.then(|| plan.authored_outcome())
                },
                authored,
            )
        })
        .unwrap();
        let (live, _) = loaded.expect("the pool ran a request before init answered");
        assert_eq!(live.scene.images.len(), 1);
    }

    #[test]
    fn cancellation_observed_while_planning_ends_the_load_before_init_and_the_pool() {
        use crate::shader::{
            model::{CompileRequest, CompileResponse},
            with_scene_shader_prefetch_threads,
            worker::{ShaderCompileHost, ShaderHostError},
        };
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
        use std::time::{Duration, Instant};
        use std::{fs, path::PathBuf};

        struct Fixture(PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        #[derive(Default)]
        struct Requests(AtomicUsize);
        impl ShaderCompileHost for Requests {
            fn transact(
                &self,
                _: &CompileRequest,
                _: Instant,
                _: &dyn Fn() -> bool,
            ) -> Result<CompileResponse, ShaderHostError> {
                self.0.fetch_add(1, Relaxed);
                Err(ShaderHostError::Failed("no requests expected".into()))
            }
        }

        let fixture = Fixture(
            std::env::temp_dir().join(format!("wlr-live-plan-cancel-{}", std::process::id())),
        );
        for dir in ["models", "materials", "shaders"] {
            fs::create_dir_all(fixture.0.join(dir)).unwrap();
        }
        let write = |name: &str, bytes: &[u8]| fs::write(fixture.0.join(name), bytes).unwrap();
        write(
            "project.json",
            br#"{"type":"scene","title":"cancel while planning","file":"scene.json"}"#,
        );
        write(
            "scene.json",
            br#"{"general":{"orthogonalprojection":{"width":64,"height":32}},"objects":[
                {"image":"models/sq.json","size":"8 8",
                 "origin":{"value":"8 16 0","script":"export function update(v){return v}"}}
            ]}"#,
        );
        write("models/sq.json", br#"{"material":"materials/sq.json"}"#);
        write(
            "materials/sq.json",
            br#"{"passes":[{"shader":"plain","blending":"translucent","textures":["white"]}]}"#,
        );
        write(
            "shaders/plain.vert",
            include_bytes!("shader/reference/genericimage2.vert"),
        );
        write(
            "shaders/plain.frag",
            include_bytes!("shader/reference/genericimage2.frag"),
        );

        let resolved = crate::resolve_project(&fixture.0, &BTreeMap::new()).unwrap();
        let plan = SceneScriptPlan::read(&resolved, None).unwrap().unwrap();
        let host = Requests::default();
        let polls = AtomicUsize::new(0);
        let cancel = || {
            polls.fetch_add(1, Relaxed);
            true
        };
        let options = crate::SceneLoadOptions {
            shader_host: &host,
            deadline: Instant::now() + Duration::from_secs(30),
            cancel: &cancel,
        };
        fn authored(outcome: &SceneOutcome) -> &SceneOutcome {
            outcome
        }
        let init_called = AtomicBool::new(false);
        let result = with_scene_shader_prefetch_threads(2, || {
            plan.load_live_speculative(
                &resolved,
                None,
                SceneCpuBudget::default(),
                Some(&options),
                || {
                    init_called.store(true, Relaxed);
                    Some(plan.authored_outcome())
                },
                authored,
            )
        });
        assert!(
            matches!(&result, Err(ContentError::Invalid { reason, .. }) if reason == "scene preparation cancelled"),
            "planning must end the load with the cancellation, got {result:?}"
        );
        assert!(
            !init_called.load(Relaxed),
            "init must not run after cancellation"
        );
        // An opened pool would poll cancellation from its helpers and the loader.
        assert_eq!(
            polls.load(Relaxed),
            1,
            "only the planner's first poll is observed"
        );
        assert_eq!(host.0.load(Relaxed), 0, "no shader request may run");
    }

    #[test]
    fn live_text_keeps_its_raster_and_placement_updates_until_a_new_string_succeeds() {
        use std::{fs, path::PathBuf};

        struct Fixture(PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        let fixture = Fixture(
            std::env::temp_dir().join(format!("wlr-live-text-retry-{}", std::process::id())),
        );
        fs::create_dir_all(&fixture.0).unwrap();
        fs::write(
            fixture.0.join("project.json"),
            br#"{"type":"scene","title":"live text retry","file":"scene.json"}"#,
        )
        .unwrap();
        fs::write(
            fixture.0.join("scene.json"),
            br#"{"general":{"orthogonalprojection":{"width":800,"height":400}},"objects":[
                {"id":1,"text":"Parent","font":"font.ttf","pointsize":3,"origin":"0 0 0"},
                {"id":2,"parent":1,"text":{"value":"Song Title","script":"export function update(v){return v}"},
                 "font":"font.ttf","pointsize":15,"origin":"32 16 0",
                 "limitwidth":true,"maxwidth":651.9,"limitrows":true,"maxrows":2,
                 "horizontalalign":"left","verticalalign":"top",
                 "effects":[{"file":"unused.json","visible":false}]}
            ]}"#,
        )
        .unwrap();
        fs::write(
            fixture.0.join("font.ttf"),
            include_bytes!("../../../fixtures/fonts/dejavu-sans/DejaVuSans.ttf"),
        )
        .unwrap();
        let resolved = crate::resolve_project(&fixture.0, &BTreeMap::new()).unwrap();
        let plan = SceneScriptPlan::read(&resolved, None).unwrap().unwrap();
        let LiveScene {
            mut layers, scene, ..
        } = plan
            .load_live(
                &resolved,
                None,
                &plan.authored_outcome(),
                SceneCpuBudget::default(),
                None,
            )
            .unwrap();
        let raster_geometry = |layers: &LiveLayers| {
            let target = layers.targets[1].as_ref().unwrap();
            let text = target.text.as_ref().unwrap();
            assert_eq!(text.current, "Song Title");
            assert_eq!(text.current_pointsize, 15.0);
            (
                target.size,
                text.local,
                text.canvas.as_ref().unwrap().extent,
                layers.decoded_bytes,
            )
        };
        let before = raster_geometry(&layers);
        let image = layers.image(1).unwrap();
        let origin = scene.images[image].origin;
        let mut cascade = Vec::new();
        let mut changes = LayerChanges {
            text: Some("🎵 Song".into()),
            ..LayerChanges::default()
        };
        assert!(matches!(
            layers.update(1, &changes, &mut cascade).unwrap(),
            LayerChange::TextFailed {
                error: ContentError::Unsupported { .. },
                update: None
            }
        ));
        assert!(matches!(
            layers.update(1, &changes, &mut cascade).unwrap(),
            LayerChange::Unchanged
        ));

        changes.text = Some("Another 🎵 Song".into());
        changes.pointsize = Some(16.0);
        changes.visible = Some(false);
        changes.origin = Some([40.0, 12.0, 0.0]);
        let LayerChange::TextFailed {
            update: Some(update),
            ..
        } = layers.update(1, &changes, &mut cascade).unwrap()
        else {
            panic!("expected a placement-only update with a text failure");
        };
        assert!(update.texture.is_none());
        assert!(update.canvas.is_none());
        assert!(!update.state.visible);
        assert_eq!(
            update.state.origin,
            [origin[0] + 8.0, origin[1] - 4.0, origin[2]]
        );
        assert_eq!(update.state.size, before.0);
        assert_eq!(raster_geometry(&layers), before);
        assert!(cascade.is_empty());

        let parent = LayerChanges {
            origin: Some([0.0, 0.0, 3.0]),
            ..LayerChanges::default()
        };
        layers.update(0, &parent, &mut cascade).unwrap();
        let [child] = cascade.as_slice() else {
            panic!("expected the parent move to update the text layer");
        };
        assert_eq!(child.image, image);
        assert_eq!(child.state.origin[2], 3.0);
        assert!(!child.state.visible);
        assert!(child.texture.is_none());

        let title = "Maphupho (Dreams Come True)";
        let changes = LayerChanges {
            text: Some(title.into()),
            ..LayerChanges::default()
        };
        let LayerChange::Render(update) = layers.update(1, &changes, &mut cascade).unwrap() else {
            panic!("expected a new raster for the next title");
        };
        assert!(update.state.visible);
        assert_ne!(
            update.texture.as_ref().unwrap(),
            scene.images[image].source.as_texture().unwrap()
        );
        let text = layers.targets[1].as_ref().unwrap().text.as_ref().unwrap();
        assert_eq!(text.current, title);
        assert!(text.failed.is_none());
    }

    #[test]
    fn tint_tex_pixels_are_shared_by_the_scene_recipe_and_grown_canvas() {
        use crate::{ImageEffect, Tint, TintMask, TintMaskAmount, TintMaskSource};
        use std::{fs, path::PathBuf, sync::Arc};

        struct Fixture(PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        let fixture =
            Fixture(std::env::temp_dir().join(format!("wlr-live-tint-{}", std::process::id())));
        fs::create_dir_all(&fixture.0).unwrap();
        fs::write(
            fixture.0.join("project.json"),
            br#"{"type":"scene","title":"live Tint","file":"scene.json"}"#,
        )
        .unwrap();
        fs::write(
            fixture.0.join("scene.json"),
            br#"{"general":{"orthogonalprojection":{"width":100,"height":50}},"objects":[
                {"text":{"value":"I","script":"export function update(v){return v}"},
                 "font":"font.ttf","pointsize":2.5,"effects":[{"file":"unused.json","visible":false}]}
            ]}"#,
        ).unwrap();
        fs::write(
            fixture.0.join("font.ttf"),
            include_bytes!("../../../fixtures/fonts/dejavu-sans/DejaVuSans.ttf"),
        )
        .unwrap();
        let resolved = crate::resolve_project(&fixture.0, &BTreeMap::new()).unwrap();
        let plan = SceneScriptPlan::read(&resolved, None).unwrap().unwrap();
        let mut live = plan
            .load_live(
                &resolved,
                None,
                &plan.authored_outcome(),
                SceneCpuBudget::default(),
                None,
            )
            .unwrap();

        let mut tex = b"TEXV0005\0TEXI0001\0".to_vec();
        for word in [0u32, 2, 2, 2, 2, 2, 0] {
            tex.extend_from_slice(&word.to_le_bytes());
        }
        tex.extend_from_slice(b"TEXB0001\0");
        for word in [1u32, 1, 2, 2, 16] {
            tex.extend_from_slice(&word.to_le_bytes());
        }
        tex.extend_from_slice(&[192, 0, 0, 255].repeat(4));
        let mask_texture =
            crate::texture::decode_material_texture(&tex, "mask.tex", Limits::default()).unwrap();
        // Insert an admitted native Tint at the binding boundary. Its closed
        // shader files are external assets; the mask is decoded from TEX here.
        let loaded = &mut live.scene.images[0];
        loaded.effects.push(ImageEffect::Tint(Tint {
            mask: Some(TintMask {
                source: TintMaskSource::Asset(mask_texture.into()),
                amount: TintMaskAmount::MultiplyAlpha,
            }),
            alpha: 1.,
            color: [1.; 3],
            slot: None,
            enabled: true,
            blend_mode: 0,
        }));
        let text = live.layers.targets[0]
            .as_mut()
            .unwrap()
            .text
            .as_mut()
            .unwrap();
        let margin = text.canvas.as_ref().unwrap().margin;
        let recipe = Box::new(TextCanvas::new(loaded, text.local, margin));
        let original = mask(&loaded.effects);
        assert!(Arc::ptr_eq(original, mask(&recipe.effects)));
        text.canvas = Some(recipe);

        let changes = LayerChanges {
            text: Some("WWWW".into()),
            ..LayerChanges::default()
        };
        let LayerChange::Render(update) = live.layers.update(0, &changes, &mut Vec::new()).unwrap()
        else {
            panic!("expected a live raster update");
        };
        let extent = update.canvas.unwrap();
        assert!(extent[0] > loaded.source.extent()[0]);
        let grown = live
            .layers
            .canvas_image(0, &update.state, update.texture.unwrap())
            .unwrap();
        assert_eq!(grown.source.extent(), extent);
        assert!(Arc::ptr_eq(original, mask(&grown.effects)));
        assert_eq!(Arc::strong_count(original), 3);

        fn mask(effects: &[ImageEffect]) -> &Arc<crate::MaterialTexture> {
            let [
                ImageEffect::Tint(Tint {
                    mask:
                        Some(TintMask {
                            source: TintMaskSource::Asset(mask),
                            ..
                        }),
                    ..
                }),
            ] = effects
            else {
                panic!("expected one TEX-backed Tint");
            };
            mask
        }
    }

    #[test]
    fn growth_preserves_half_pixel_ties_and_fits_the_smallest_canvas_within_budget() {
        let before = [3, 4];
        let extent = [4, 1];
        let centre = [0.0; 2];
        let grow = |bytes| canvas_placement(before, centre, centre, extent, [0; 2], bytes);
        let preferred = grow(usize::MAX).unwrap();
        assert_eq!(preferred.extent, [5, 6]);
        assert_eq!(preferred.offset, [1, 3]);

        let minimal = grow(canvas_bytes([5, 4])).unwrap();
        assert_eq!(minimal.extent, [5, 4]);
        assert_eq!(minimal.offset, [1, 2]);
        assert!(grow(canvas_bytes([5, 4]) - 1).is_none());

        let capped =
            canvas_placement([4093, 4], centre, centre, [4094, 1], [0; 2], usize::MAX).unwrap();
        assert_eq!(capped.extent, [4095, 6]);
        assert!(
            canvas_placement([4095, 4], centre, centre, [4096, 1], [0; 2], usize::MAX).is_none()
        );
    }
}
