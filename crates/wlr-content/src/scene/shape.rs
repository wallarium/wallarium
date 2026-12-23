//! DIRECTDRAW scene shapes with a static mesh for final compositing.

use std::borrow::Cow;

use serde_json::Value;

use super::{array, boolean, number, text, vector, winning_instance_combo};
use crate::assets::Assets;
use crate::{
    BlendMode, ContentError, DecodedImage, ImageMesh, ImageSource, RawImage, RawImageSource,
    SceneImage, TextureAddress, TextureFilter, TextureSampling, invalid, unsupported,
};

const POINT_KEYS: [&str; 4] = ["point0", "point1", "point2", "point3"];
const NO_DIRECT_DRAW: &str = "shape quad without a direct-draw first effect";

pub(super) const SOURCE_SAMPLING: TextureSampling = TextureSampling {
    address: TextureAddress::ClampToEdge,
    mag: TextureFilter::Linear,
    min: TextureFilter::Linear,
    mip: TextureFilter::Linear,
};
/// The existing NoFlags local target policy for a raw ingress.
pub(super) const TARGET_SAMPLING: TextureSampling = TextureSampling {
    address: TextureAddress::Repeat,
    ..SOURCE_SAMPLING
};

pub(super) fn is_object(object: &Value) -> bool {
    object.get("shape").is_some()
        && ["image", "particle", "text", "light", "sound"]
            .iter()
            .all(|&key| object.get(key).is_none())
}

/// The layer graph uses the image key to recognize producers. Give shapes
/// the same category when planning the graph.
/// Dispatch uses the authored category, so this marker never names an asset.
pub(super) fn planning_objects(objects: &[Value]) -> Cow<'_, [Value]> {
    if !objects.iter().any(is_object) {
        return Cow::Borrowed(objects);
    }
    let mut planned = objects.to_vec();
    for object in planned.iter_mut().filter(|object| is_object(object)) {
        object["image"] = Value::String(String::new());
    }
    Cow::Owned(planned)
}

pub(super) struct DirectDraw {
    pub extent: [u32; 2],
    pub first_effect: Value,
    /// Whether the first effect would be local with an ordinary layer source.
    pub has_local_graph: bool,
}

pub(super) fn load(
    assets: &Assets,
    object: &Value,
    props: &Value,
    name: &str,
    scene_size: [u32; 2],
    budget: &mut usize,
) -> Result<(SceneImage, DirectDraw), ContentError> {
    let shape = &object["shape"];
    if shape.as_str() != Some("quad") {
        let shape = shape
            .as_str()
            .map_or_else(|| shape.to_string(), str::to_owned);
        return Err(unsupported(name, format!("shape '{shape}'")));
    }
    if boolean(object.get("perspective"), false, props, name)? {
        return Err(unsupported(name, "perspective image"));
    }
    let angles = vector(object.get("angles"), [0.0; 3], props, name)?;
    if angles[0] != 0.0 || angles[1] != 0.0 {
        return Err(unsupported(name, "3D image rotation"));
    }
    let effects = match object.get("effects") {
        Some(_) => array(object, "effects", name)?,
        None => return Err(unsupported(name, NO_DIRECT_DRAW)),
    };
    if effects.len() > 32 {
        return Err(invalid(name, "more than 32 effects"));
    }
    let first = effects
        .first()
        .ok_or_else(|| unsupported(name, NO_DIRECT_DRAW))?;
    if !boolean(first.get("visible"), true, props, name)? {
        return Err(unsupported(name, NO_DIRECT_DRAW));
    }
    let instance = first_pass(first).ok_or_else(|| unsupported(name, NO_DIRECT_DRAW))?;
    if !instance.is_object() && !instance.is_null() {
        return Err(invalid(
            name,
            "shape quad first pass must be an object or null",
        ));
    }
    let file = text(first, "file", name)?;
    let definition = assets.json(file)?;
    let definition_pass =
        first_pass(&definition).ok_or_else(|| unsupported(name, NO_DIRECT_DRAW))?;
    let has_local_graph = definition["passes"]
        .as_array()
        .is_some_and(|passes| passes.len() > 1)
        || definition["fbos"]
            .as_array()
            .is_some_and(|fbos| !fbos.is_empty())
        || definition_pass.get("target").is_some()
        || definition_pass.get("bind").is_some();
    let material =
        assets.json_deferring_pass_constants(text(definition_pass, "material", file)?)?;
    let material_pass = first_pass(&material).ok_or_else(|| unsupported(name, NO_DIRECT_DRAW))?;
    let direct_draw = winning_instance_combo(instance, "DIRECTDRAW")
        .or_else(|| winning_instance_combo(material_pass, "DIRECTDRAW"));
    if direct_draw.is_none_or(|combo| combo == 0) {
        return Err(unsupported(name, NO_DIRECT_DRAW));
    }

    let points = read_points(material_pass, instance, name)?;
    let quad = direct_draw_quad(points, scene_size[1]).map_err(|reason| invalid(name, reason))?;
    // Pixel allocation rounds up while placement keeps the authored fractional
    // size. Both use the same normalized UV space.
    let extent = quad.size.map(|size| size.ceil() as u32);
    let first_effect = remap_effect(first, &quad.mesh.uv, name)?;
    let origin = vector(
        object.get("origin"),
        [scene_size[0] as f32 * 0.5, scene_size[1] as f32 * 0.5, 0.0],
        props,
        name,
    )?;
    let scale = vector(object.get("scale"), [1.0; 3], props, name)?;
    let color = vector(object.get("color"), [1.0; 3], props, name)?;
    let alpha = number(object.get("alpha"), 1.0, props, name)?;
    *budget = budget
        .checked_add(4)
        .filter(|total| *total <= assets.limits.scene_decoded_bytes)
        .ok_or_else(|| invalid(name, "scene image budget exceeded"))?;
    // Raw ingress has no normalization copy. The first draw clears its own
    // full logical target and DIRECTDRAW does not sample the transparent texel.
    let source = ImageSource::Raw(RawImageSource::new(
        RawImage::Static(DecodedImage {
            width: 1,
            height: 1,
            rgba: vec![0; 4],
        }),
        SOURCE_SAMPLING,
    ));
    Ok((
        SceneImage {
            initially_visible: true,
            source,
            origin,
            // The loader sets what the camera reads.
            pivot: [0.; 2],
            parallax_depth: [0.0; 2],
            perspective: false,
            size: quad.size,
            scale,
            angles,
            color: [color[0], color[1], color[2], alpha],
            blend_mode: BlendMode::Additive,
            color_blend_mode: super::color_blend_mode(object, props, name)?,
            effects: Vec::new(),
            puppet: None,
            mesh: Some(quad.mesh),
        },
        DirectDraw {
            extent,
            first_effect,
            has_local_graph,
        },
    ))
}

fn first_pass(value: &Value) -> Option<&Value> {
    value.get("passes")?.as_array()?.first()
}

fn read_points(
    material: &Value,
    instance: &Value,
    name: &str,
) -> Result<[[f32; 2]; 4], ContentError> {
    let material = &material["constantshadervalues"];
    let instance = &instance["constantshadervalues"];
    let mut points = [[0.0; 2]; 4];
    for (key, point) in POINT_KEYS.into_iter().zip(&mut points) {
        let instance_point = instance.get(key);
        let value = instance_point
            .or_else(|| material.get(key))
            .ok_or_else(|| invalid(name, format!("missing shape quad {key}")))?;
        let value = if value.get("animation").is_some()
            && value.get("user").is_none_or(Value::is_null)
            && value
                .get("script")
                .is_none_or(|script| script.is_null() || script.as_str() == Some(""))
            && let Some(base) = value.get("value")
        {
            // Only the instance wrapper is lost during remapping. Authored pass
            // preparation sees the material wrapper and diagnoses its override.
            if instance_point.is_some() {
                crate::property_animation::warn_unsupported_path(
                    name,
                    &format!("shape quad {key}"),
                );
            }
            base
        } else {
            value
        };
        if value.is_object() {
            return Err(unsupported(
                name,
                format!("bound or animated shape quad {key}"),
            ));
        }
        if !value.is_string() {
            return Err(invalid(
                name,
                format!("shape quad {key} must be a vec2 string"),
            ));
        }
        *point = vector(Some(value), [0.0; 2], &Value::Null, name).map_err(|_| {
            invalid(
                name,
                format!("shape quad {key} requires two finite numbers"),
            )
        })?;
    }
    Ok(points)
}

fn remap_effect(first: &Value, uv: &[[f32; 2]], name: &str) -> Result<Value, ContentError> {
    let mut effect = first.clone();
    let pass = &mut effect["passes"][0];
    if pass.is_null() {
        *pass = Value::Object(Default::default());
    }
    let constants = pass
        .as_object_mut()
        .ok_or_else(|| invalid(name, "shape quad first pass must be an object"))?
        .entry("constantshadervalues")
        .or_insert_with(|| Value::Object(Default::default()))
        .as_object_mut()
        .ok_or_else(|| invalid(name, "shape quad constantshadervalues must be an object"))?;
    for (key, [x, y]) in POINT_KEYS.into_iter().zip(uv) {
        constants.insert(key.to_owned(), Value::String(format!("{x} {y}")));
    }
    Ok(effect)
}

#[derive(Debug)]
struct ShapeQuad {
    size: [f32; 2],
    mesh: ImageMesh,
}

fn direct_draw_quad(points: [[f32; 2]; 4], edge: u32) -> Result<ShapeQuad, &'static str> {
    if points
        .iter()
        .flatten()
        .any(|component| !component.is_finite())
    {
        return Err("shape quad requires finite points");
    }
    let points = points.map(|point| point.map(f64::from));
    let [_, a, b, c] = points.map(|[x, y]| [x - points[0][0], y - points[0][1]]);
    let cross = |[ax, ay]: [f64; 2], [bx, by]: [f64; 2]| ax * by - ay * bx;
    if cross(a, b) + cross(b, c) == 0.0 {
        return Err("shape quad has zero area");
    }
    // decision `scene/shape-quad-directdraw`: expand symmetrically around
    // (0.5, 0.5) so the inverse homography sees the same projective coordinates.
    let mut half_span = [0.5_f64; 2];
    for point in points {
        for (half, coord) in half_span.iter_mut().zip(point) {
            *half = half.max((coord - 0.5).abs());
        }
    }
    let span = half_span.map(|half| 2.0 * half);
    let size = span.map(|span| span * f64::from(edge));
    if size.iter().any(|&side| side <= 0.0 || side > 32_768.0) {
        return Err("image size outside limits");
    }
    let uv = points.map(|[x, y]| {
        [
            (0.5 + (x - 0.5) / span[0]) as f32,
            (0.5 + (y - 0.5) / span[1]) as f32,
        ]
    });
    Ok(ShapeQuad {
        size: size.map(|side| side as f32),
        mesh: ImageMesh {
            local: uv.map(|[x, y]| [x - 0.5, 0.5 - y]).to_vec(),
            uv: uv.to_vec(),
            indices: vec![0, 2, 1, 0, 3, 2],
        },
    })
}

#[cfg(test)]
#[path = "shape_tests.rs"]
mod tests;
