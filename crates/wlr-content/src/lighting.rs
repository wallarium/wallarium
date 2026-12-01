//! Scene lighting: authored `light` objects and the engine uniforms that lit
//! base materials (`genericimage2`/`genericimage3` with `LIGHTING` or
//! `REFLECTION`) read.
//!
//! Packing follows the light module Wallpaper Engine generates for its own
//! shaders (`PerformLighting_V1`, embedded in `wallpaper64.exe`): every light
//! colour is `rgb = colour · intensity` with the radius in `w`; point origins
//! carry the falloff exponent in `w`, spot origins the cosine of the inner cone
//! and spot directions the cosine of the outer cone. The legacy four-light
//! arrays of `genericimage2` take the colour premultiplied by `radius²`, so the
//! shader's `colour / distance²` equals `colour · intensity` at the radius —
//! the same product the current `genericimage3` path forms as `rgb · w · w`.
//! Decisions `scene/light-object-types`, `scene/light-packing-like-we`, `scene/lit-material-engine-combos`, `scene/base-layer-matrices`, `scene/mipmapped-framebuffer-prefix`, `scene/live-light-scripts`, `scene/lighting-explicit-refusals`, `scene/lit-shader-translator` record the assumptions.

use crate::shader::model::ValueType;

/// Kind of an authored light object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LightKind {
    /// `"point"`: older scenes; feeds the four-light `g_Lights*` arrays.
    LegacyPoint,
    /// `"lpoint"`: `g_LPoint_*`, counted by `LIGHTS_POINT`.
    Point,
    /// `"lspot"`: `g_LSpot_*`, counted by `LIGHTS_SPOT`.
    Spot,
    /// `"ldirectional"`: `g_LDirectional_*`, counted by `LIGHTS_DIRECTIONAL`.
    Directional,
}

/// One authored light in scene units.
#[derive(Debug, Clone, PartialEq)]
pub struct SceneLight {
    /// Index of the light object in the scene's `objects` array.
    pub object: usize,
    pub kind: LightKind,
    /// Linear multiplier per channel as authored.
    pub color: [f32; 3],
    pub intensity: f32,
    /// Range in scene pixels.
    pub radius: f32,
    /// Falloff exponent of the engine light module.
    pub exponent: f32,
    /// Position in scene coordinates (Y up).
    pub origin: [f32; 3],
    /// Rotation about Z in radians; the light faces +X rotated by it.
    pub angle: f32,
    /// Inner and outer spot cone half-angles in degrees.
    pub inner_cone: f32,
    pub outer_cone: f32,
    pub visible: bool,
}

impl SceneLight {
    /// Packed colour: zero while hidden.
    fn radiance(&self) -> [f32; 3] {
        if self.visible {
            self.color.map(|c| c * self.intensity)
        } else {
            [0.0; 3]
        }
    }

    fn forward(&self) -> [f32; 3] {
        let (sin, cos) = self.angle.sin_cos();
        [cos, sin, 0.0]
    }
}

/// Light slots the engine combos declare (`LIGHTS_POINT` and friends).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LightCounts {
    pub point: u32,
    pub spot: u32,
    pub directional: u32,
}

/// Upper bound of one combo count; more lights of a kind are not packed.
pub const MAX_LIGHTS_PER_KIND: u32 = 8;
/// Slots of the legacy `g_LightsPosition` arrays.
pub const LEGACY_LIGHTS: usize = 4;
/// `SHADERVERSION` of lit materials: the version tag of the engine's shader
/// cache (`SHDV0068` in `wallpaper64.exe`); see decision `scene/lit-material-engine-combos`.
const SHADER_VERSION: i32 = 68;

/// Global light state of a scene.
#[derive(Debug, Clone, PartialEq)]
pub struct SceneLighting {
    /// `general.ambientcolor`.
    pub ambient: [f32; 3],
    /// `general.skylightcolor`.
    pub skylight: [f32; 3],
    pub counts: LightCounts,
    /// Every light object in source order.
    pub lights: Vec<SceneLight>,
}

/// Engine light uniform a lit material may declare.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LightField {
    AmbientColor,
    SkylightColor,
    PointColor,
    PointOrigin,
    SpotColor,
    SpotOrigin,
    SpotDirection,
    SpotExponent,
    DirectionalColor,
    DirectionalDirection,
    LegacyPosition,
    LegacyColorPremultiplied,
    LegacyColorRadius,
}

impl LightField {
    /// Recognizes an engine light uniform by its reserved name. `Some(Err)`
    /// is a reserved name with a type or length other than the engine's.
    #[must_use]
    pub fn from_uniform(
        name: &str,
        ty: ValueType,
        len: u32,
        counts: LightCounts,
    ) -> Option<Result<Self, String>> {
        use LightField as F;
        let (field, want_ty, want_len) = match name {
            "g_LightAmbientColor" => (F::AmbientColor, ValueType::Vec3, 1),
            "g_LightSkylightColor" => (F::SkylightColor, ValueType::Vec3, 1),
            "g_LPoint_Color" => (F::PointColor, ValueType::Vec4, counts.point),
            "g_LPoint_Origin" => (F::PointOrigin, ValueType::Vec4, counts.point),
            "g_LSpot_Color" => (F::SpotColor, ValueType::Vec4, counts.spot),
            "g_LSpot_Origin" => (F::SpotOrigin, ValueType::Vec4, counts.spot),
            "g_LSpot_Direction" => (F::SpotDirection, ValueType::Vec4, counts.spot),
            "g_LSpot_Exponent" => (F::SpotExponent, ValueType::Vec4, counts.spot),
            "g_LDirectional_Color" => (F::DirectionalColor, ValueType::Vec4, counts.directional),
            "g_LDirectional_Direction" => {
                (F::DirectionalDirection, ValueType::Vec4, counts.directional)
            }
            "g_LightsPosition" => (F::LegacyPosition, ValueType::Vec3, LEGACY_LIGHTS as u32),
            "g_LightsColorPremultiplied" => (F::LegacyColorPremultiplied, ValueType::Vec4, 3),
            "g_LightsColorRadius" => (F::LegacyColorRadius, ValueType::Vec4, LEGACY_LIGHTS as u32),
            _ => return None,
        };
        Some(if ty == want_ty && len == want_len && len > 0 {
            Ok(field)
        } else {
            Err(format!(
                "light uniform {name} must be {}[{want_len}]",
                want_ty.glsl()
            ))
        })
    }

    /// Element type of the uniform.
    #[must_use]
    pub const fn value_type(self) -> ValueType {
        match self {
            Self::AmbientColor | Self::SkylightColor | Self::LegacyPosition => ValueType::Vec3,
            _ => ValueType::Vec4,
        }
    }
}

/// Renderer-owned light uniform inside a prepared block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LightUniform {
    pub field: LightField,
    /// Array length (1 for a scalar vector).
    pub len: u8,
}

impl LightUniform {
    /// std140 span: a lone vec3 is 12 bytes, array elements stride 16.
    #[must_use]
    pub const fn bytes(self) -> u32 {
        if self.len == 1 && matches!(self.field.value_type(), ValueType::Vec3) {
            12
        } else {
            16 * self.len as u32
        }
    }
}

impl SceneLighting {
    /// Lights of one kind that occupy combo slots, in source order.
    fn slots(&self, kind: LightKind, count: u32) -> impl Iterator<Item = &SceneLight> {
        self.lights
            .iter()
            .filter(move |light| light.kind == kind)
            .take(count as usize)
    }

    /// Values of one uniform as tightly packed components (`len` elements).
    #[must_use]
    pub fn pack(&self, field: LightField, len: u32) -> Vec<f32> {
        use LightField as F;
        let len = len as usize;
        let per = field.value_type().components();
        let mut out = vec![0.0; per * len];
        let mut put = |index: usize, values: &[f32]| {
            if index < len {
                out[index * per..index * per + values.len()].copy_from_slice(values);
            }
        };
        let counts = self.counts;
        match field {
            F::AmbientColor => put(0, &self.ambient),
            F::SkylightColor => put(0, &self.skylight),
            F::PointColor => {
                for (i, l) in self.slots(LightKind::Point, counts.point).enumerate() {
                    let c = l.radiance();
                    put(i, &[c[0], c[1], c[2], l.radius]);
                }
            }
            F::PointOrigin => {
                for (i, l) in self.slots(LightKind::Point, counts.point).enumerate() {
                    put(i, &[l.origin[0], l.origin[1], l.origin[2], l.exponent]);
                }
            }
            F::SpotColor => {
                for (i, l) in self.slots(LightKind::Spot, counts.spot).enumerate() {
                    let c = l.radiance();
                    put(i, &[c[0], c[1], c[2], l.radius]);
                }
            }
            F::SpotOrigin => {
                for (i, l) in self.slots(LightKind::Spot, counts.spot).enumerate() {
                    let inner = l.inner_cone.to_radians().cos();
                    put(i, &[l.origin[0], l.origin[1], l.origin[2], inner]);
                }
            }
            F::SpotDirection => {
                for (i, l) in self.slots(LightKind::Spot, counts.spot).enumerate() {
                    let d = l.forward();
                    let outer = l.outer_cone.to_radians().cos();
                    put(i, &[d[0], d[1], d[2], outer]);
                }
            }
            F::SpotExponent => {
                for (i, l) in self.slots(LightKind::Spot, counts.spot).enumerate() {
                    put(i, &[l.exponent, 0.0, 0.0, 0.0]);
                }
            }
            F::DirectionalColor => {
                for (i, l) in self
                    .slots(LightKind::Directional, counts.directional)
                    .enumerate()
                {
                    let c = l.radiance();
                    put(i, &[c[0], c[1], c[2], 0.0]);
                }
            }
            F::DirectionalDirection => {
                for (i, l) in self
                    .slots(LightKind::Directional, counts.directional)
                    .enumerate()
                {
                    // World-to-light: the opposite of the way the light faces.
                    let d = l.forward();
                    put(i, &[-d[0], -d[1], -d[2], 0.0]);
                }
            }
            F::LegacyPosition => {
                for (i, l) in self.legacy().enumerate() {
                    put(i, &l.origin);
                }
            }
            F::LegacyColorRadius => {
                for (i, l) in self.legacy().enumerate() {
                    let c = l.radiance();
                    put(i, &[c[0], c[1], c[2], l.radius]);
                }
            }
            F::LegacyColorPremultiplied => {
                // Lights 0..=2 in rgb; light 3's channels spread over the w column.
                let mut w = [0.0f32; 3];
                for (i, l) in self.legacy().enumerate() {
                    let c = l.radiance().map(|c| c * l.radius * l.radius);
                    if i < 3 {
                        put(i, &[c[0], c[1], c[2], 0.0]);
                    } else {
                        w = c;
                    }
                }
                for (i, value) in w.iter().enumerate() {
                    if i < len {
                        out[i * per + 3] = *value;
                    }
                }
            }
        }
        out
    }

    /// [`pack`](Self::pack) expanded to std140 bytes (vec3 array stride 16).
    #[must_use]
    pub fn std140(&self, uniform: LightUniform) -> Vec<u8> {
        let values = self.pack(uniform.field, u32::from(uniform.len));
        let per = uniform.field.value_type().components();
        let mut bytes = vec![0u8; uniform.bytes() as usize];
        for (index, value) in values.iter().enumerate() {
            let offset = index / per * 16 + index % per * 4;
            if let Some(slot) = bytes.get_mut(offset..offset + 4) {
                slot.copy_from_slice(&value.to_le_bytes());
            }
        }
        bytes
    }

    /// Engine combos of a lit material: the shader version (only the
    /// `SHADERVERSION < 62` guard of `genericimage3` reads it), the ortho
    /// camera, and one count per light kind that has slots.
    #[must_use]
    pub fn shader_combos(&self) -> Vec<(String, i32)> {
        let mut combos = vec![
            ("SHADERVERSION".to_owned(), SHADER_VERSION),
            ("SCENE_ORTHO".to_owned(), 1),
        ];
        for (name, count) in [
            ("LIGHTS_POINT", self.counts.point),
            ("LIGHTS_SPOT", self.counts.spot),
            ("LIGHTS_DIRECTIONAL", self.counts.directional),
        ] {
            if count > 0 {
                combos.push((name.to_owned(), count.min(MAX_LIGHTS_PER_KIND) as i32));
            }
        }
        combos
    }

    fn legacy(&self) -> impl Iterator<Item = &SceneLight> {
        self.slots(LightKind::LegacyPoint, LEGACY_LIGHTS as u32)
    }
}

/// Placement of a lit layer: the drawn quad and the base's local pixel grid.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LayerFrame {
    /// Quad centre in scene coordinates (alignment applied).
    pub origin: [f32; 3],
    /// Unscaled quad size.
    pub size: [f32; 2],
    pub scale: [f32; 3],
    /// Rotation about Z in radians.
    pub angle: f32,
    /// Base geometry extent: local positions span `[0, extent]`.
    pub extent: [u32; 2],
}

/// Column-major transforms of a lit base pass.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LayerMatrices {
    /// `g_ModelMatrix`: local pixels → scene (world) coordinates.
    pub model: [f32; 16],
    /// `g_NormalModelMatrix`: inverse transpose of the model's linear part.
    pub normal: [f32; 9],
    /// `g_ViewProjectionMatrix`: scene → the clip space of the layer's own
    /// target, so `model · view_projection` keeps the unlit local projection.
    pub view_projection: [f32; 16],
}

impl LayerFrame {
    /// Model, normal and view-projection matrices of the frame. A degenerate
    /// frame (zero scale or extent) keeps the local projection as its view.
    #[must_use]
    pub fn matrices(&self) -> LayerMatrices {
        let (sin, cos) = self.angle.sin_cos();
        let ex = self.extent[0].max(1) as f32;
        let ey = self.extent[1].max(1) as f32;
        let k = [self.size[0] / ex, self.size[1] / ey];
        let [sx, sy, sz] = self.scale;
        // Linear part A = Rz · S · diag(k, 1).
        let a00 = cos * sx * k[0];
        let a10 = sin * sx * k[0];
        let a01 = -sin * sy * k[1];
        let a11 = cos * sy * k[1];
        let half = [self.size[0] * 0.5, self.size[1] * 0.5];
        // Local origin maps to the quad's corner: origin − Rz·S·half.
        let tx = self.origin[0] - (cos * sx * half[0] - sin * sy * half[1]);
        let ty = self.origin[1] - (sin * sx * half[0] + cos * sy * half[1]);
        let tz = self.origin[2];
        let model = [
            a00, a10, 0.0, 0.0, a01, a11, 0.0, 0.0, 0.0, 0.0, sz, 0.0, tx, ty, tz, 1.0,
        ];
        let local_projection = [
            2.0 / ex,
            0.0,
            0.0,
            0.0,
            0.0,
            2.0 / ey,
            0.0,
            0.0,
            0.0,
            0.0,
            -1.0,
            0.0,
            -1.0,
            -1.0,
            0.0,
            1.0,
        ];
        let inverse_scale = |s: f32| if s == 0.0 { 1.0 } else { 1.0 / s };
        let normal = [
            cos * inverse_scale(sx),
            sin * inverse_scale(sx),
            0.0,
            -sin * inverse_scale(sy),
            cos * inverse_scale(sy),
            0.0,
            0.0,
            0.0,
            inverse_scale(sz),
        ];
        let det = a00 * a11 - a01 * a10;
        let view_projection = if det.is_finite() && det.abs() > f32::EPSILON && sz != 0.0 {
            // M⁻¹: local = A⁻¹ · (world − t); z: (world.z − tz) / sz.
            let i00 = a11 / det;
            let i01 = -a01 / det;
            let i10 = -a10 / det;
            let i11 = a00 / det;
            let itx = -(i00 * tx + i01 * ty);
            let ity = -(i10 * tx + i11 * ty);
            let inverse = [
                i00,
                i10,
                0.0,
                0.0,
                i01,
                i11,
                0.0,
                0.0,
                0.0,
                0.0,
                1.0 / sz,
                0.0,
                itx,
                ity,
                -tz / sz,
                1.0,
            ];
            multiply(&local_projection, &inverse)
        } else {
            local_projection
        };
        LayerMatrices {
            model,
            normal,
            view_projection,
        }
    }
}

/// Column-major `a · b`.
fn multiply(a: &[f32; 16], b: &[f32; 16]) -> [f32; 16] {
    let mut out = [0.0; 16];
    for column in 0..4 {
        for row in 0..4 {
            out[column * 4 + row] = (0..4).map(|k| a[k * 4 + row] * b[column * 4 + k]).sum();
        }
    }
    out
}

#[cfg(test)]
#[path = "lighting_tests.rs"]
mod tests;
