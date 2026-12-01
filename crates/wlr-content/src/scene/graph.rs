//! Scene-level resource graph planning: which layers read the scene prefix or
//! another layer's completed output, and the load order that keeps every
//! producer ahead of its consumers. Planning is CPU-only and bounded.
use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use super::{ContentError, boolean, invalid, unsupported};
use crate::shader::pass::layer_composite_id;
use crate::{ImageEffect, ImageSource, LayerOutputRead, PassTexture, SceneImage, TextureSampling};

/// Load sequence and cross-layer producer set derived from scene.json alone.
pub(super) struct LayerGraph {
    sequence: Vec<usize>,
    /// Object indices that must be loaded although not visible (pure producers).
    offscreen: BTreeSet<usize>,
    /// Object id → index for every object id that some consumer names.
    producers: BTreeMap<u64, usize>,
    /// Dependencies of all objects, including consumers skipped by the first pass.
    reads: Vec<Vec<usize>>,
    referenced: BTreeSet<usize>,
    deferred_errors: BTreeMap<usize, ContentError>,
}

impl LayerGraph {
    /// Source order, except that a referenced producer is hoisted directly
    /// before its first consumer. Scenes without cross-layer reads keep the
    /// exact source sequence and plan nothing else.
    pub(super) fn plan(
        objects: &[Value],
        props: &Value,
        asset: &str,
    ) -> Result<Self, ContentError> {
        Self::plan_with_visibility(objects, props, asset, None)
    }

    pub(super) fn plan_with_visibility(
        objects: &[Value],
        props: &Value,
        asset: &str,
        initial_visibility: Option<&[bool]>,
    ) -> Result<Self, ContentError> {
        // Duplicate ids make a composite name ambiguous only when it is used.
        let mut ids: BTreeMap<u64, Option<usize>> = BTreeMap::new();
        for (index, object) in objects.iter().enumerate() {
            if let Some(id) = object.get("id").and_then(Value::as_u64) {
                ids.entry(id)
                    .and_modify(|slot| *slot = None)
                    .or_insert(Some(index));
            }
        }
        let mut reads: Vec<Vec<usize>> = vec![Vec::new(); objects.len()];
        let mut deferred_errors = BTreeMap::new();
        let mut any = false;
        for (index, object) in objects.iter().enumerate() {
            let own = object.get("id").and_then(Value::as_u64);
            let hidden = initial_visibility.is_some_and(|visible| !visible[index]);
            let read = || referenced_layers(object, props, asset);
            let references = match if hidden {
                crate::warning::with_speculative(read)
            } else {
                read()
            } {
                Ok(references) => references,
                Err(error) if hidden => {
                    deferred_errors.insert(index, error);
                    continue;
                }
                Err(error) => return Err(error),
            };
            for producer in references {
                if Some(producer) == own {
                    continue;
                }
                // A name in a pass-bound slot is never sampled, so an unknown,
                // duplicate or non-image id plans nothing here; a slot that really
                // samples it fails at resolution ("was not produced").
                let Some(target) = ids
                    .get(&producer)
                    .copied()
                    .flatten()
                    .filter(|&t| objects[t].get("image").and_then(Value::as_str).is_some())
                else {
                    continue;
                };
                reads[index].push(target);
                any = true;
            }
        }
        if !any {
            return Ok(Self {
                sequence: (0..objects.len()).collect(),
                offscreen: BTreeSet::new(),
                producers: BTreeMap::new(),
                reads,
                referenced: BTreeSet::new(),
                deferred_errors,
            });
        }
        // Only reads from objects that will actually be loaded create producers.
        let mut needed = vec![false; objects.len()];
        let mut stack = Vec::new();
        for (index, object) in objects.iter().enumerate() {
            let visible = match initial_visibility {
                Some(visible) => visible[index],
                None => boolean(object.get("visible"), true, props, asset)?,
            };
            if visible {
                needed[index] = true;
                stack.push(index);
            }
        }
        let mut offscreen = BTreeSet::new();
        while let Some(index) = stack.pop() {
            if let Some(error) = deferred_errors.remove(&index) {
                return Err(error);
            }
            for &producer in &reads[index] {
                if !needed[producer] {
                    needed[producer] = true;
                    offscreen.insert(producer);
                    stack.push(producer);
                }
            }
        }
        let mut producers = BTreeMap::new();
        let mut sequence = Vec::with_capacity(objects.len());
        // 0 = unvisited, 1 = on the current path, 2 = placed.
        let mut state = vec![0u8; objects.len()];
        for root in 0..objects.len() {
            place(root, 0, &reads, &needed, &mut state, &mut sequence, asset)?;
        }
        for (index, list) in reads.iter().enumerate() {
            if !needed[index] {
                continue;
            }
            for &producer in list {
                let id = objects[producer]["id"]
                    .as_u64()
                    .expect("producer resolved through its numeric id");
                producers.insert(id, producer);
            }
        }
        Ok(Self {
            sequence,
            offscreen,
            producers,
            referenced: reads.iter().flatten().copied().collect(),
            reads,
            deferred_errors,
        })
    }

    pub(super) fn sequence(&self) -> &[usize] {
        &self.sequence
    }

    /// Invisible object loaded only because another layer reads its output.
    pub(super) fn offscreen(&self, object_index: usize) -> bool {
        self.offscreen.contains(&object_index)
    }

    /// Whether another layer reads this object's completed output.
    pub(super) fn is_producer(&self, object_index: usize) -> bool {
        self.producers.values().any(|&index| index == object_index)
    }

    pub(super) fn is_referenced(&self, object_index: usize) -> bool {
        self.referenced.contains(&object_index)
    }

    /// Unprepared producers followed by their deferred consumer. A cycle in
    /// this part of the graph fails the consumer's own preparation.
    pub(super) fn deferred_sequence(
        &self,
        root: usize,
        prepared: impl Fn(usize) -> bool,
        asset: &str,
    ) -> Result<Vec<usize>, ContentError> {
        self.check_deferred(root)?;
        if self.reads[root].is_empty() {
            return Ok(vec![root]);
        }
        let mut needed = vec![false; self.reads.len()];
        let mut state = vec![0; self.reads.len()];
        let mut stack = vec![root];
        needed[root] = true;
        while let Some(index) = stack.pop() {
            self.check_deferred(index)?;
            for &producer in &self.reads[index] {
                if prepared(producer) {
                    state[producer] = 2;
                } else if !std::mem::replace(&mut needed[producer], true) {
                    stack.push(producer);
                }
            }
        }
        let mut sequence = Vec::new();
        place(
            root,
            0,
            &self.reads,
            &needed,
            &mut state,
            &mut sequence,
            asset,
        )?;
        Ok(sequence)
    }

    fn check_deferred(&self, index: usize) -> Result<(), ContentError> {
        if let Some(error) = self.deferred_errors.get(&index) {
            let reason = match error {
                ContentError::Invalid { reason, .. } => reason.clone(),
                _ => error.to_string(),
            };
            return Err(invalid(error.asset(), reason));
        }
        Ok(())
    }
}

/// Depth-first placement: producers first, cycles are invalid content.
fn place(
    index: usize,
    depth: usize,
    reads: &[Vec<usize>],
    needed: &[bool],
    state: &mut [u8],
    sequence: &mut Vec<usize>,
    asset: &str,
) -> Result<(), ContentError> {
    match state[index] {
        2 => return Ok(()),
        1 => return Err(invalid(asset, "layer composite reads form a cycle")),
        _ if depth > 16 => return Err(unsupported(asset, "layer composite chain deeper than 16")),
        _ => {}
    }
    state[index] = 1;
    if needed[index] {
        for &producer in &reads[index] {
            place(producer, depth + 1, reads, needed, state, sequence, asset)?;
        }
    }
    state[index] = 2;
    sequence.push(index);
    Ok(())
}

/// Ids named by visible effect pass textures of one object (bounded by the
/// scene's 32-effect limit, checked again during loading).
fn referenced_layers(object: &Value, props: &Value, asset: &str) -> Result<Vec<u64>, ContentError> {
    let own = object.get("id").and_then(Value::as_u64);
    let mut ids = Vec::new();
    let Some(effects) = object.get("effects").and_then(Value::as_array) else {
        return Ok(ids);
    };
    for effect in effects.iter().take(32) {
        let Some(passes) = effect.get("passes").and_then(Value::as_array) else {
            continue;
        };
        let start = ids.len();
        for pass in passes.iter().take(64) {
            let Some(textures) = pass.get("textures").and_then(Value::as_array) else {
                continue;
            };
            for name in textures.iter().take(16).filter_map(Value::as_str) {
                if let Some(id) = layer_composite_id(name).filter(|id| Some(*id) != own) {
                    ids.push(id);
                }
            }
        }
        // Visibility is resolved only for effects that actually name another layer,
        // so scenes without cross-layer reads evaluate nothing new.
        if ids.len() > start && !boolean(effect.get("visible"), true, props, asset)? {
            ids.truncate(start);
        }
    }
    Ok(ids)
}

/// A layer naming its own composite at slot zero names the preceding target,
/// which is what slot zero of an effect already reads; the name is dropped so
/// the ordinary current-target rule applies. Returns None when unchanged.
pub(super) fn without_own_slot_zero(effect: &Value, own: Option<u64>) -> Option<Value> {
    let own = own?;
    let passes = effect.get("passes")?.as_array()?;
    let hit = |pass: &Value| {
        pass.get("textures")
            .and_then(Value::as_array)
            .and_then(|t| t.first())
            .and_then(Value::as_str)
            .and_then(layer_composite_id)
            == Some(own)
    };
    if !passes.iter().any(hit) {
        return None;
    }
    let mut effect = effect.clone();
    for pass in effect["passes"].as_array_mut()? {
        if hit(pass) {
            pass["textures"][0] = Value::Null;
        }
    }
    Some(effect)
}

/// Local-pixel → scene clip transform of a composition layer quad, in the
/// Direct3D orientation Wallpaper Engine runs these shaders with (screen Y
/// grows downward). Column-major; matches the final composite equation.
pub(super) fn composition_screen_mvp(
    scene: [u32; 2],
    origin: [f32; 3],
    size: [f32; 2],
    scale: [f32; 3],
    angle: f32,
) -> [f32; 16] {
    let (sin, cos) = angle.sin_cos();
    let a00 = cos * scale[0];
    let a01 = -sin * scale[1];
    let a10 = sin * scale[0];
    let a11 = cos * scale[1];
    let tx = origin[0] - a00 * size[0] * 0.5 - a01 * size[1] * 0.5;
    let ty = origin[1] - a10 * size[0] * 0.5 - a11 * size[1] * 0.5;
    let (w, h) = (scene[0] as f32, scene[1] as f32);
    [
        2. * a00 / w,
        -2. * a10 / h,
        0.,
        0.,
        2. * a01 / w,
        -2. * a11 / h,
        0.,
        0.,
        0.,
        0.,
        -1.,
        0.,
        2. * tx / w - 1.,
        -(2. * ty / h - 1.),
        0.,
        1.,
    ]
}

/// Final chain extent as the renderer allocates it: the last authored output,
/// else the normalized source copy, else the source itself.
pub(super) fn output_read(
    image: &SceneImage,
    index: usize,
    sampling: TextureSampling,
) -> LayerOutputRead {
    let authored = image.effects.iter().rev().find_map(|effect| match effect {
        ImageEffect::AuthoredPass(pass) => Some(pass.output_extent),
        _ => None,
    });
    let extent = authored.unwrap_or_else(|| match &image.source {
        ImageSource::TextureWithInfo { copy, .. } => copy.info.logical,
        source => source.extent(),
    });
    LayerOutputRead {
        image: index,
        extent,
        sampling,
    }
}

/// Resolves a pass texture naming another layer's composite.
pub(super) fn resolve_output(
    name: &str,
    own: Option<u64>,
    outputs: &BTreeMap<u64, LayerOutputRead>,
    asset: &str,
) -> Option<Result<PassTexture, ContentError>> {
    let id = layer_composite_id(name)?;
    if Some(id) == own {
        return Some(Err(unsupported(
            asset,
            "own layer composite outside slot zero or a previous binding",
        )));
    }
    Some(
        outputs
            .get(&id)
            .copied()
            .map(PassTexture::LayerOutput)
            .ok_or_else(|| invalid(asset, format!("layer composite {id} was not produced"))),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn blend(id: u64, reads: u64, visible: bool) -> Value {
        json!({"id": id, "image": "models/a.json", "visible": visible, "effects": [
            {"file": "effects/blend/effect.json", "passes": [
                {"textures": [null, format!("_rt_imageLayerComposite_{reads}_a")]}]}]})
    }

    #[test]
    fn plain_scenes_keep_source_order_and_plan_nothing() {
        let objects = vec![
            json!({"id": 1, "image": "a"}),
            json!({"id": 2, "image": "b"}),
        ];
        let graph = LayerGraph::plan(&objects, &Value::Null, "scene").unwrap();
        assert_eq!(graph.sequence(), &[0, 1]);
        assert!(!graph.is_producer(0) && !graph.is_producer(1));
    }

    #[test]
    fn hidden_producer_is_hoisted_before_its_consumer_and_cycles_fail() {
        let objects = vec![
            json!({"id": 5, "image": "bg"}),
            blend(13, 18, true),
            json!({"id": 18, "image": "rainbow", "visible": false}),
        ];
        let graph = LayerGraph::plan(&objects, &Value::Null, "scene").unwrap();
        assert_eq!(graph.sequence(), &[0, 2, 1]);
        assert!(graph.offscreen(2) && graph.is_producer(2) && !graph.is_producer(1));
        // An invisible consumer does not keep its producer alive.
        let objects = vec![
            blend(13, 18, false),
            json!({"id": 18, "image": "x", "visible": false}),
        ];
        let graph = LayerGraph::plan(&objects, &Value::Null, "scene").unwrap();
        assert!(!graph.is_producer(1) && !graph.offscreen(1));
        let objects = vec![blend(1, 2, true), blend(2, 1, true)];
        assert!(LayerGraph::plan(&objects, &Value::Null, "scene").is_err());
        // Unknown ids plan nothing; resolution reports them if really sampled.
        let objects = vec![blend(1, 9, true)];
        let graph = LayerGraph::plan(&objects, &Value::Null, "scene").unwrap();
        assert_eq!(graph.sequence(), &[0]);
    }

    #[test]
    fn own_slot_zero_name_becomes_the_preceding_target_only() {
        let effect = json!({"passes": [{"textures": ["_rt_imageLayerComposite_7_a", "x"]}]});
        let normalized = without_own_slot_zero(&effect, Some(7)).unwrap();
        assert_eq!(normalized["passes"][0]["textures"], json!([null, "x"]));
        assert!(without_own_slot_zero(&effect, Some(8)).is_none());
        assert!(layer_composite_id("_rt_imageLayerComposite_12_c").is_none());
        assert_eq!(layer_composite_id("_rt_imageLayerComposite_12_b"), Some(12));
    }

    #[test]
    fn screen_mvp_maps_quad_corners_to_d3d_clip() {
        let mvp = composition_screen_mvp([200, 100], [50., 25., 0.], [40., 10.], [1.; 3], 0.);
        let apply = |x: f32, y: f32| {
            [
                mvp[0] * x + mvp[4] * y + mvp[12],
                mvp[1] * x + mvp[5] * y + mvp[13],
            ]
        };
        // Local bottom-left (0,0) is scene (30,20): clip x=-0.7, D3D y=+0.6.
        let [x, y] = apply(0., 0.);
        assert!((x + 0.7).abs() < 1e-6 && (y - 0.6).abs() < 1e-6);
        // Local top-right (40,10) is scene (70,30): clip x=-0.3, D3D y=+0.4.
        let [x, y] = apply(40., 10.);
        assert!((x + 0.3).abs() < 1e-6 && (y - 0.4).abs() < 1e-6);
    }
}
