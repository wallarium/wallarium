//! Puppet (skeletal) models of image layers: MDL parsing, pose evaluation and
//! CPU skinning.
//!
//! An MDL puppet is a 2D mesh in image-local pixels (centered, Y up) with up to
//! four bone weights per vertex, a bone hierarchy with bind (rest) transforms
//! and keyframed bone animations. The object's `animationlayers` select clips
//! and their rate and blend (decision `scene/puppet-layer-weights-normalized`).
//! Every count and offset is untrusted:
//! allocation follows bytes that are actually present, and failures are explicit
//! [`ContentError`]s.

use std::sync::Arc;

use serde::Deserialize;
use serde::de::IgnoredAny;

use crate::{ContentError, SkippedFeature, invalid};

/// Vertex indices are 16-bit in the file.
const MAX_VERTICES: usize = 1 << 16;
const MAX_TRIANGLES: usize = 1 << 20;
const MAX_BONES: usize = 1024;
const MAX_ANIMATIONS: usize = 1024;
const MAX_ATTACHMENTS: usize = 4096;
const MAX_EXTRA_EVENTS: usize = 1 << 16;
/// Longest NUL-terminated string (bone simulation JSON, names, tags).
const MAX_STRING: usize = 1 << 20;
/// Position (3 f32), blend indices (4 u32), weights (4 f32), UV (2 f32).
const STD_VERTEX_BYTES: usize = 52;
/// The alternative layout carries seven more 32-bit values after the position.
const ALT_VERTEX_BYTES: usize = 80;
const STD_VERTEX_HERALD: u32 = 0x0180_0009;
const ALT_VERTEX_HERALD: u32 = 0x0180_000F;
/// MDLV versions with second positions and index ranges between indices and
/// MDLS (decision `scene/mdl-v23-mesh-trailer`).
const MESH_TRAILER_VERSION: u32 = 23;
const POSITION_BYTES: usize = 12;
const RANGE_RECORD_BYTES: usize = 16;
/// Header flag of a puppet saved before skinning data exists.
const INCOMPLETE_FLAG: i32 = 9;
const NO_PARENT: u32 = u32::MAX;
const BONE_MATRIX_BYTES: u32 = 64;
/// Position, Euler angles (radians) and scale, nine f32.
const KEY_BYTES: usize = 36;
const MDAT_ATTACHMENT_BYTES: usize = 64;

/// Result of reading an MDL puppet file.
#[derive(Debug)]
pub enum PuppetParse {
    /// A skinned mesh with at least one bone.
    Model(PuppetModel),
    /// The file has no usable skeleton (incomplete flag or zero bones); the
    /// layer is drawn as its plain quad.
    NoSkeleton,
}

/// One skinned vertex in image-local pixels (centered, Y up) and top-left UV.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PuppetVertex {
    pub position: [f32; 3],
    /// Bone indices, validated against the bone count.
    pub bones: [u16; 4],
    pub weights: [f32; 4],
    pub uv: [f32; 2],
}

/// PuppetAnimation time mapping of one clip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlayMode {
    /// Repeats from the first key after the last.
    Loop,
    /// Plays forward, then backward, repeatedly.
    Mirror,
    /// Plays once and holds the final key.
    Single,
}

/// Immutable parsed puppet; shared by every object that uses the same file.
#[derive(Debug)]
pub struct PuppetModel {
    vertices: Vec<PuppetVertex>,
    triangles: Vec<[u16; 3]>,
    bones: Vec<Bone>,
    animations: Vec<PuppetAnimation>,
    /// Authored features the engine does not play (decision `scene/puppet-simulation-partial`).
    skipped: Vec<SkippedFeature>,
    /// Retained bytes charged to the scene budget, excluding allocator overhead.
    retained_bytes: usize,
}

#[derive(Debug, Clone, Copy)]
struct Bone {
    parent: Option<usize>,
    rest: Affine,
    rest_pose: Trs,
    inverse_bind: Affine,
}

/// A keyframed clip; `tracks[b]` animates bone `b` (missing tracks keep the rest
/// pose; tracks past the last bone are dropped at parse time).
#[derive(Debug)]
pub struct PuppetAnimation {
    id: i32,
    name: String,
    mode: PlayMode,
    fps: f32,
    length: u32,
    tracks: Vec<Vec<Trs>>,
}

impl PuppetAnimation {
    pub fn id(&self) -> i32 {
        self.id
    }
    pub fn name(&self) -> &str {
        &self.name
    }
    pub fn mode(&self) -> PlayMode {
        self.mode
    }
    /// Clip duration in seconds; zero for a static clip.
    pub fn duration(&self) -> f64 {
        if self.is_static() {
            0.0
        } else {
            f64::from(self.length) / f64::from(self.fps)
        }
    }
    fn is_static(&self) -> bool {
        self.length == 0 || self.fps.is_nan() || self.fps <= 0.0
    }

    /// Maps clip-local seconds (rate already applied) to a key position in frames.
    fn frame_at(&self, seconds: f64) -> f64 {
        let duration = self.duration();
        if duration <= 0.0 || !seconds.is_finite() {
            return 0.0;
        }
        let local = match self.mode {
            PlayMode::Loop => seconds.rem_euclid(duration),
            PlayMode::Mirror => {
                let phase = seconds.rem_euclid(2.0 * duration);
                if phase > duration {
                    2.0 * duration - phase
                } else {
                    phase
                }
            }
            PlayMode::Single => seconds.clamp(0.0, duration),
        };
        (local * f64::from(self.fps)).min(f64::from(self.length))
    }

    /// Interpolated key of one bone track at a key position.
    fn sample(&self, track: &[Trs], frame: f64) -> Option<Trs> {
        let last = track.len().checked_sub(1)?;
        // `frame` is finite and non-negative; truncation is the key index.
        let index = (frame.floor() as usize).min(last);
        let t = (frame - index as f64).clamp(0.0, 1.0) as f32;
        let next = if index < last {
            index + 1
        } else if self.mode == PlayMode::Loop && track.len() == self.length as usize {
            // No closing key: the segment after the last key returns to the first.
            0
        } else {
            last
        };
        Some(Trs::lerp(&track[index], &track[next], t))
    }
}

impl PuppetModel {
    pub fn vertices(&self) -> &[PuppetVertex] {
        &self.vertices
    }
    pub fn triangles(&self) -> &[[u16; 3]] {
        &self.triangles
    }
    pub fn bone_count(&self) -> usize {
        self.bones.len()
    }
    pub fn animations(&self) -> &[PuppetAnimation] {
        &self.animations
    }
    /// Index of the clip with an authored id.
    pub fn animation_index(&self, id: i32) -> Option<usize> {
        self.animations.iter().position(|clip| clip.id == id)
    }
    /// Bone simulation, inverse kinematics and attachments the file authors but
    /// the engine does not play, in that order.
    pub fn skipped(&self) -> &[SkippedFeature] {
        &self.skipped
    }
    /// Retained vertex, index, bone, clip and skipped-feature bytes (struct
    /// sizes, no allocator overhead); what a scene charges to its decoded-bytes
    /// budget.
    pub fn retained_bytes(&self) -> usize {
        self.retained_bytes
    }
}

/// One authored animation layer resolved against its model.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PuppetLayer {
    /// Index into [`PuppetModel::animations`].
    pub animation: usize,
    /// Playback speed multiplier; negative plays backward.
    pub rate: f32,
    /// Authored influence in `[0, 1]`.
    pub blend: f32,
    /// Adds the clip's change from its first key instead of replacing the pose.
    pub additive: bool,
}

/// A model plus the object's visible animation layers and their resolved weights.
#[derive(Debug, Clone)]
pub struct ImagePuppet {
    model: Arc<PuppetModel>,
    layers: Vec<PuppetLayer>,
    /// Effective weight of each layer (additive layers: their blend).
    weights: Vec<f32>,
    /// The base rest pose has weight 1 without a positive replacing blend and 0 otherwise.
    rest_weight: f32,
}

/// Per-frame working memory, reused across frames.
#[derive(Debug, Default)]
pub struct PoseScratch {
    frames: Vec<f64>,
    world: Vec<Affine>,
    skin: Vec<Affine>,
    /// One bone's additive samples: (key, first key, weight).
    additive: Vec<(Trs, Trs, f32)>,
}

impl ImagePuppet {
    /// Resolves weights once, clamping finite `blend` values to `[0, 1]`.
    /// Non-finite blends count as zero. When the replacing blends sum to a
    /// positive value, each replacing layer gets its clamped blend divided by
    /// that sum and the rest pose gets zero weight. When the sum is zero, the
    /// replacing weights are zero and the rest pose supplies the base pose.
    /// Additive layers apply their clamped blends on top of the base pose.
    ///
    /// # Panics
    /// Never for layers produced by the loader; a layer naming an animation
    /// outside the model is a programming error.
    pub fn new(model: Arc<PuppetModel>, layers: Vec<PuppetLayer>) -> Self {
        assert!(
            layers
                .iter()
                .all(|layer| layer.animation < model.animations.len()),
            "puppet layers are resolved against their model"
        );
        let blend = |layer: &PuppetLayer| {
            if layer.blend.is_finite() {
                layer.blend.clamp(0.0, 1.0)
            } else {
                0.0
            }
        };
        let replacing_total: f32 = layers
            .iter()
            .filter(|layer| !layer.additive)
            .map(blend)
            .sum();
        let weights = layers
            .iter()
            .map(|layer| {
                let weight = blend(layer);
                if !layer.additive && replacing_total > 0.0 {
                    weight / replacing_total
                } else {
                    weight
                }
            })
            .collect();
        let rest_weight = if replacing_total > 0.0 { 0.0 } else { 1.0 };
        Self {
            model,
            layers,
            weights,
            rest_weight,
        }
    }

    pub fn model(&self) -> &Arc<PuppetModel> {
        &self.model
    }
    pub fn layers(&self) -> &[PuppetLayer] {
        &self.layers
    }

    /// Whether the pose changes with time.
    pub fn is_animated(&self) -> bool {
        self.layers
            .iter()
            .zip(&self.weights)
            .any(|(layer, weight)| {
                *weight > 0.0
                    && layer.rate != 0.0
                    && !self.model.animations[layer.animation].is_static()
            })
    }

    /// Skins every vertex at `seconds` of active scene time and writes its
    /// image-local XY (pixels, centered, Y up) into `out`.
    pub fn skin(&self, seconds: f64, scratch: &mut PoseScratch, out: &mut Vec<[f32; 2]>) {
        self.pose(seconds, scratch);
        out.clear();
        out.extend(self.model.vertices.iter().map(|vertex| {
            let [x, y, z] = vertex.position;
            let mut result = [0.0f32; 2];
            for (&bone, &weight) in vertex.bones.iter().zip(&vertex.weights) {
                if weight == 0.0 {
                    continue;
                }
                let m = &scratch.skin[usize::from(bone)];
                for (axis, value) in result.iter_mut().enumerate() {
                    *value += weight
                        * (m.c[0][axis] * x + m.c[1][axis] * y + m.c[2][axis] * z + m.c[3][axis]);
                }
            }
            result
        }));
    }

    /// Fills `scratch.skin` with bone matrices mapping bind pose to the pose at `seconds`.
    fn pose(&self, seconds: f64, scratch: &mut PoseScratch) {
        let model = &*self.model;
        scratch.frames.clear();
        scratch.frames.extend(self.layers.iter().map(|layer| {
            model.animations[layer.animation].frame_at(seconds * f64::from(layer.rate))
        }));
        scratch.world.clear();
        scratch.skin.clear();
        for (index, bone) in model.bones.iter().enumerate() {
            let local = if self.layers.is_empty() {
                bone.rest
            } else {
                self.local_pose(index, bone, &scratch.frames, &mut scratch.additive)
                    .to_affine()
            };
            let world = match bone.parent {
                Some(parent) => scratch.world[parent].mul(&local),
                None => local,
            };
            scratch.world.push(world);
            scratch.skin.push(world.mul(&bone.inverse_bind));
        }
    }

    /// `additive` is reused scratch; its contents on entry are ignored.
    fn local_pose(
        &self,
        index: usize,
        bone: &Bone,
        frames: &[f64],
        additive: &mut Vec<(Trs, Trs, f32)>,
    ) -> Trs {
        let mut blended = Blend::new(&bone.rest_pose, self.rest_weight);
        additive.clear();
        for ((layer, &weight), &frame) in self.layers.iter().zip(&self.weights).zip(frames) {
            if weight <= 0.0 {
                continue;
            }
            let clip = &self.model.animations[layer.animation];
            let Some(track) = clip.tracks.get(index) else {
                // A clip without this bone's track holds its rest pose.
                if !layer.additive {
                    blended.add(&bone.rest_pose, weight);
                }
                continue;
            };
            let Some(key) = clip.sample(track, frame) else {
                if !layer.additive {
                    blended.add(&bone.rest_pose, weight);
                }
                continue;
            };
            if layer.additive {
                additive.push((key, track[0], weight));
            } else {
                blended.add(&key, weight);
            }
        }
        let mut pose = blended.finish(&bone.rest_pose);
        for &(key, first, weight) in additive.iter() {
            for axis in 0..3 {
                pose.translation[axis] +=
                    weight * (key.translation[axis] - first.translation[axis]);
                pose.scale[axis] += weight * (key.scale[axis] - first.scale[axis]);
            }
            let delta = first.rotation.conjugate().mul(&key.rotation);
            pose.rotation = pose
                .rotation
                .mul(&Quat::IDENTITY.slerp(&delta, weight))
                .normalized();
        }
        pose
    }
}

/// Weighted average of translation, scale and rotation (hemisphere-aligned nlerp).
struct Blend {
    translation: [f32; 3],
    scale: [f32; 3],
    rotation: [f32; 4],
    reference: Quat,
    weight: f32,
}

impl Blend {
    fn new(rest: &Trs, weight: f32) -> Self {
        let mut blend = Self {
            translation: [0.0; 3],
            scale: [0.0; 3],
            rotation: [0.0; 4],
            reference: rest.rotation,
            weight: 0.0,
        };
        blend.add(rest, weight);
        blend
    }
    fn add(&mut self, pose: &Trs, weight: f32) {
        if weight <= 0.0 {
            return;
        }
        for axis in 0..3 {
            self.translation[axis] += weight * pose.translation[axis];
            self.scale[axis] += weight * pose.scale[axis];
        }
        let sign = if self.reference.dot(&pose.rotation) < 0.0 {
            -1.0
        } else {
            1.0
        };
        for (sum, value) in self.rotation.iter_mut().zip(pose.rotation.0) {
            *sum += sign * weight * value;
        }
        self.weight += weight;
    }
    fn finish(self, rest: &Trs) -> Trs {
        if self.weight <= 0.0 {
            return *rest;
        }
        let inverse = 1.0 / self.weight;
        let rotation = Quat(self.rotation);
        Trs {
            translation: self.translation.map(|v| v * inverse),
            scale: self.scale.map(|v| v * inverse),
            rotation: if rotation.dot(&rotation) > 1e-12 {
                rotation.normalized()
            } else {
                rest.rotation
            },
        }
    }
}

/// Translation, rotation and scale of one bone relative to its parent.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Trs {
    translation: [f32; 3],
    rotation: Quat,
    scale: [f32; 3],
}

impl Trs {
    fn lerp(a: &Self, b: &Self, t: f32) -> Self {
        let mix = |x: [f32; 3], y: [f32; 3]| std::array::from_fn(|i| x[i] + (y[i] - x[i]) * t);
        Self {
            translation: mix(a.translation, b.translation),
            rotation: a.rotation.slerp(&b.rotation, t),
            scale: mix(a.scale, b.scale),
        }
    }
    fn to_affine(self) -> Affine {
        let r = self.rotation.columns();
        Affine {
            c: [
                r[0].map(|v| v * self.scale[0]),
                r[1].map(|v| v * self.scale[1]),
                r[2].map(|v| v * self.scale[2]),
                self.translation,
            ],
        }
    }
}

/// Unit quaternion `[x, y, z, w]`.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Quat([f32; 4]);

impl Quat {
    const IDENTITY: Self = Self([0.0, 0.0, 0.0, 1.0]);

    /// Euler angles in radians applied X, then Y, then Z (`Rz * Ry * Rx`).
    fn from_euler(angles: [f32; 3]) -> Self {
        let axis = |index: usize, angle: f32| {
            let (s, c) = (angle * 0.5).sin_cos();
            let mut q = [0.0, 0.0, 0.0, c];
            q[index] = s;
            Self(q)
        };
        axis(2, angles[2])
            .mul(&axis(1, angles[1]))
            .mul(&axis(0, angles[0]))
    }
    fn mul(&self, other: &Self) -> Self {
        let [ax, ay, az, aw] = self.0;
        let [bx, by, bz, bw] = other.0;
        Self([
            aw * bx + ax * bw + ay * bz - az * by,
            aw * by - ax * bz + ay * bw + az * bx,
            aw * bz + ax * by - ay * bx + az * bw,
            aw * bw - ax * bx - ay * by - az * bz,
        ])
    }
    fn conjugate(&self) -> Self {
        let [x, y, z, w] = self.0;
        Self([-x, -y, -z, w])
    }
    fn dot(&self, other: &Self) -> f32 {
        self.0.iter().zip(other.0).map(|(a, b)| a * b).sum()
    }
    fn normalized(&self) -> Self {
        let length = self.dot(self).sqrt();
        if length > 0.0 && length.is_finite() {
            Self(self.0.map(|v| v / length))
        } else {
            Self::IDENTITY
        }
    }
    /// Shortest-arc spherical interpolation; nlerp when nearly parallel.
    fn slerp(&self, other: &Self, t: f32) -> Self {
        let mut cos = self.dot(other);
        let mut end = other.0;
        if cos < 0.0 {
            cos = -cos;
            end = end.map(|v| -v);
        }
        let (wa, wb) = if cos > 0.9995 {
            (1.0 - t, t)
        } else {
            let angle = cos.clamp(-1.0, 1.0).acos();
            let sin = angle.sin();
            (((1.0 - t) * angle).sin() / sin, (t * angle).sin() / sin)
        };
        Self(std::array::from_fn(|i| wa * self.0[i] + wb * end[i])).normalized()
    }
    /// Rotation matrix columns.
    fn columns(&self) -> [[f32; 3]; 3] {
        let [x, y, z, w] = self.0;
        [
            [
                1.0 - 2.0 * (y * y + z * z),
                2.0 * (x * y + z * w),
                2.0 * (x * z - y * w),
            ],
            [
                2.0 * (x * y - z * w),
                1.0 - 2.0 * (x * x + z * z),
                2.0 * (y * z + x * w),
            ],
            [
                2.0 * (x * z + y * w),
                2.0 * (y * z - x * w),
                1.0 - 2.0 * (x * x + y * y),
            ],
        ]
    }
    /// Quaternion of an orthonormal rotation matrix given by columns.
    fn from_columns(m: [[f32; 3]; 3]) -> Self {
        let (m00, m11, m22) = (m[0][0], m[1][1], m[2][2]);
        let trace = m00 + m11 + m22;
        let q = if trace > 0.0 {
            let s = (trace + 1.0).sqrt() * 2.0;
            [
                (m[1][2] - m[2][1]) / s,
                (m[2][0] - m[0][2]) / s,
                (m[0][1] - m[1][0]) / s,
                0.25 * s,
            ]
        } else if m00 > m11 && m00 > m22 {
            let s = (1.0 + m00 - m11 - m22).sqrt() * 2.0;
            [
                0.25 * s,
                (m[1][0] + m[0][1]) / s,
                (m[2][0] + m[0][2]) / s,
                (m[1][2] - m[2][1]) / s,
            ]
        } else if m11 > m22 {
            let s = (1.0 + m11 - m00 - m22).sqrt() * 2.0;
            [
                (m[1][0] + m[0][1]) / s,
                0.25 * s,
                (m[2][1] + m[1][2]) / s,
                (m[2][0] - m[0][2]) / s,
            ]
        } else {
            let s = (1.0 + m22 - m00 - m11).sqrt() * 2.0;
            [
                (m[2][0] + m[0][2]) / s,
                (m[2][1] + m[1][2]) / s,
                0.25 * s,
                (m[0][1] - m[1][0]) / s,
            ]
        };
        Self(q).normalized()
    }
}

/// Affine 3D transform as four columns: linear part and translation.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Affine {
    c: [[f32; 3]; 4],
}

impl Affine {
    fn mul(&self, other: &Self) -> Self {
        let apply = |v: [f32; 3]| -> [f32; 3] {
            std::array::from_fn(|row| {
                self.c[0][row] * v[0] + self.c[1][row] * v[1] + self.c[2][row] * v[2]
            })
        };
        let t = apply(other.c[3]);
        Self {
            c: [
                apply(other.c[0]),
                apply(other.c[1]),
                apply(other.c[2]),
                std::array::from_fn(|row| t[row] + self.c[3][row]),
            ],
        }
    }
    fn determinant(&self) -> f32 {
        let [a, b, c] = [self.c[0], self.c[1], self.c[2]];
        a[0] * (b[1] * c[2] - c[1] * b[2]) - b[0] * (a[1] * c[2] - c[1] * a[2])
            + c[0] * (a[1] * b[2] - b[1] * a[2])
    }
    fn inverse(&self) -> Option<Self> {
        let det = self.determinant();
        if !det.is_finite() || det.abs() < 1e-12 {
            return None;
        }
        let [a, b, c] = [self.c[0], self.c[1], self.c[2]];
        let inv = 1.0 / det;
        // Rows of the inverse are the cross products of column pairs.
        let cross = |u: [f32; 3], v: [f32; 3]| {
            [
                u[1] * v[2] - u[2] * v[1],
                u[2] * v[0] - u[0] * v[2],
                u[0] * v[1] - u[1] * v[0],
            ]
        };
        let rows = [cross(b, c), cross(c, a), cross(a, b)].map(|r| r.map(|v| v * inv));
        let linear = Self {
            c: [
                [rows[0][0], rows[1][0], rows[2][0]],
                [rows[0][1], rows[1][1], rows[2][1]],
                [rows[0][2], rows[1][2], rows[2][2]],
                [0.0; 3],
            ],
        };
        let t = self.c[3];
        let moved: [f32; 3] = std::array::from_fn(|row| {
            -(rows[row][0] * t[0] + rows[row][1] * t[1] + rows[row][2] * t[2])
        });
        let result = Self {
            c: [linear.c[0], linear.c[1], linear.c[2], moved],
        };
        result
            .c
            .iter()
            .flatten()
            .all(|v| v.is_finite())
            .then_some(result)
    }
    /// Translation, rotation and (signed) scale; shear is dropped.
    fn decompose(&self) -> Option<Trs> {
        let length = |v: [f32; 3]| (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
        let mut scale = [length(self.c[0]), length(self.c[1]), length(self.c[2])];
        if scale.iter().any(|s| !s.is_finite() || *s <= 1e-12) {
            return None;
        }
        if self.determinant() < 0.0 {
            scale[0] = -scale[0];
        }
        let columns = [0, 1, 2].map(|i| self.c[i].map(|v| v / scale[i]));
        Some(Trs {
            translation: self.c[3],
            rotation: Quat::from_columns(columns),
            scale,
        })
    }
}

/// Parses an MDL puppet. `asset` names the file in errors.
///
/// # Errors
/// Truncated data, inconsistent sizes, out-of-range indices, a parent after its
/// child, non-finite numbers, a singular bind pose or limits exceeded.
/// MDLV0023 and later also reject inconsistent mesh trailers.
pub fn parse_puppet(asset: &str, bytes: &[u8]) -> Result<PuppetParse, ContentError> {
    parse_puppet_within(asset, bytes, usize::MAX)
}

/// [`parse_puppet`] that refuses, before allocating, a model whose retained
/// bytes ([`PuppetModel::retained_bytes`]) would exceed `budget`.
///
/// # Errors
/// As [`parse_puppet`], and `Invalid` with "scene puppet budget exceeded".
pub(crate) fn parse_puppet_within(
    asset: &str,
    bytes: &[u8],
    budget: usize,
) -> Result<PuppetParse, ContentError> {
    let mut r = Reader {
        bytes,
        at: 0,
        asset,
    };
    let mut charge = Charge {
        used: 0,
        budget,
        asset,
    };
    charge.add(1, size_of::<PuppetModel>())?;
    let (kind, mdl_version) = r.tag()?;
    if kind != *b"MDLV" {
        return Err(r.invalid("expected MDLV header"));
    }
    if r.i32()? == INCOMPLETE_FLAG {
        return Ok(PuppetParse::NoSkeleton);
    }
    r.i32()?;
    r.i32()?;
    r.string()?; // material, already named by the model JSON
    r.u32()?;
    let mut size = r.u32()?;
    let alternative = size == 0;
    if alternative {
        while size != ALT_VERTEX_HERALD {
            size = r.u32()?;
        }
        size = r.u32()?;
    } else if size == STD_VERTEX_HERALD {
        size = r.u32()?;
    }
    let stride = if alternative {
        ALT_VERTEX_BYTES
    } else {
        STD_VERTEX_BYTES
    };
    let size = size as usize;
    if !size.is_multiple_of(stride) || size / stride > MAX_VERTICES {
        return Err(r.invalid(format!("vertex block of {size} bytes")));
    }
    let raw_vertices = r.take(size)?;
    charge.add(size / stride, size_of::<PuppetVertex>())?;
    let mut vertices = Vec::with_capacity(size / stride);
    let mut indices = Vec::with_capacity(size / stride);
    for chunk in raw_vertices.chunks_exact(stride) {
        let mut v = Reader {
            bytes: chunk,
            at: 0,
            asset,
        };
        let position = [v.f32()?, v.f32()?, v.f32()?];
        if alternative {
            v.take(7 * 4)?;
        }
        indices.push([v.u32()?, v.u32()?, v.u32()?, v.u32()?]);
        let weights = [v.f32()?, v.f32()?, v.f32()?, v.f32()?];
        let uv = [v.f32()?, v.f32()?];
        vertices.push(PuppetVertex {
            position,
            bones: [0; 4],
            weights,
            uv,
        });
    }
    let index_bytes = r.u32()? as usize;
    if !index_bytes.is_multiple_of(6) || index_bytes / 6 > MAX_TRIANGLES {
        return Err(r.invalid(format!("index block of {index_bytes} bytes")));
    }
    let raw_triangles = r.take(index_bytes)?;
    charge.add(index_bytes / 6, size_of::<[u16; 3]>())?;
    let triangles: Vec<[u16; 3]> = raw_triangles
        .as_chunks::<6>()
        .0
        .iter()
        .map(|c| {
            [
                u16::from_le_bytes([c[0], c[1]]),
                u16::from_le_bytes([c[2], c[3]]),
                u16::from_le_bytes([c[4], c[5]]),
            ]
        })
        .collect();
    if triangles
        .iter()
        .flatten()
        .any(|&index| usize::from(index) >= vertices.len())
    {
        return Err(r.invalid("triangle index outside the vertex block"));
    }
    if mdl_version >= MESH_TRAILER_VERSION {
        skip_mesh_trailer(&mut r, mdl_version, vertices.len(), index_bytes / 2)?;
    }
    if r.remaining() == 0 {
        return Ok(PuppetParse::NoSkeleton);
    }
    let (kind, skeleton_version) = r.tag()?;
    if kind != *b"MDLS" {
        return Err(r.invalid("expected MDLS skeleton"));
    }
    let skeleton_end = r.u32()? as usize;
    let bone_count = usize::from(r.u16()?);
    r.u16()?;
    if bone_count > MAX_BONES {
        return Err(r.invalid(format!("{bone_count} bones")));
    }
    charge.add(bone_count, size_of::<Bone>())?;
    let mut bones = Vec::with_capacity(bone_count);
    let mut rest_world: Vec<Affine> = Vec::with_capacity(bone_count);
    let mut simulated = Vec::new();
    let mut kinematic = Vec::new();
    for index in 0..bone_count {
        r.string()?; // name
        r.i32()?;
        let parent = match r.u32()? {
            NO_PARENT => None,
            parent if (parent as usize) < index => Some(parent as usize),
            parent => return Err(r.invalid(format!("bone {index} parent {parent}"))),
        };
        if r.u32()? != BONE_MATRIX_BYTES {
            return Err(r.invalid(format!("bone {index} matrix size")));
        }
        let mut m = [0.0f32; 16];
        for value in &mut m {
            *value = r.f32()?;
        }
        let settings = BoneSimulation::parse(r.string()?)
            .map_err(|error| r.invalid(format!("bone {index} simulation settings: {error}")))?;
        // `bone_count` is at most `MAX_BONES`, so every index fits.
        let bone = u16::try_from(index).expect("bone indices are below MAX_BONES");
        if settings.simulates() {
            charge.add(1, size_of::<u16>())?;
            simulated.push(bone);
        }
        if settings.ik == Some(true) {
            charge.add(1, size_of::<u16>())?;
            kinematic.push(bone);
        }
        let rest = Affine {
            c: [
                [m[0], m[1], m[2]],
                [m[4], m[5], m[6]],
                [m[8], m[9], m[10]],
                [m[12], m[13], m[14]],
            ],
        };
        let world = match parent {
            Some(parent) => rest_world[parent].mul(&rest),
            None => rest,
        };
        let inverse_bind = world
            .inverse()
            .ok_or_else(|| r.invalid(format!("bone {index} bind pose is singular")))?;
        let rest_pose = rest
            .decompose()
            .ok_or_else(|| r.invalid(format!("bone {index} rest transform is singular")))?;
        rest_world.push(world);
        bones.push(Bone {
            parent,
            rest,
            rest_pose,
            inverse_bind,
        });
    }
    if bones.is_empty() {
        return Ok(PuppetParse::NoSkeleton);
    }
    for (vertex, raw) in vertices.iter_mut().zip(&indices) {
        for (slot, &bone) in vertex.bones.iter_mut().zip(raw) {
            if bone as usize >= bones.len() {
                return Err(r.invalid(format!("vertex bone index {bone}")));
            }
            *slot = bone as u16;
        }
    }
    // Version 2+ skeletons carry further per-bone blocks; the header's end
    // offset (absolute, verified on versions 1 and 2) skips them as a whole.
    if skeleton_version > 1 {
        if skeleton_end < r.at || skeleton_end > bytes.len() {
            return Err(r.invalid(format!("skeleton end offset {skeleton_end}")));
        }
        r.at = skeleton_end;
    }
    let (animations, attachments) =
        parse_animations(&mut r, alternative, bones.len(), &mut charge)?;
    let skipped = skipped_features(simulated, kinematic, attachments, &mut charge)?;
    Ok(PuppetParse::Model(PuppetModel {
        vertices,
        triangles,
        bones,
        animations,
        skipped,
        retained_bytes: charge.used,
    }))
}

/// Skipped-feature records of one model, each charged with its puppet name
/// (decision `scene/puppet-simulation-partial`).
fn skipped_features(
    simulated: Vec<u16>,
    kinematic: Vec<u16>,
    attachments: usize,
    charge: &mut Charge<'_>,
) -> Result<Vec<SkippedFeature>, ContentError> {
    let asset = charge.asset;
    let mut features = Vec::new();
    if !simulated.is_empty() {
        features.push(SkippedFeature::PuppetBoneSimulation {
            puppet: asset.to_owned(),
            bones: simulated,
        });
    }
    if !kinematic.is_empty() {
        features.push(SkippedFeature::PuppetInverseKinematics {
            puppet: asset.to_owned(),
            bones: kinematic,
        });
    }
    if attachments > 0 {
        features.push(SkippedFeature::PuppetAttachments {
            puppet: asset.to_owned(),
            count: attachments,
        });
    }
    charge.add(features.len(), size_of::<SkippedFeature>() + asset.len())?;
    Ok(features)
}

fn skip_mesh_trailer(
    r: &mut Reader<'_>,
    mdl_version: u32,
    vertex_count: usize,
    index_count: usize,
) -> Result<(), ContentError> {
    match r.u8()? {
        0 => {}
        1 => {
            let marker = r.u32()?;
            if marker != 1 {
                return Err(r.invalid(format!("MDLV{mdl_version:04} position marker: {marker}")));
            }
            let len = r.u32()? as usize;
            let expected = vertex_count * POSITION_BYTES;
            if len != expected {
                return Err(r.invalid(format!(
                    "MDLV{mdl_version:04} position block: {len} bytes, expected {expected}"
                )));
            }
            r.take(len).map_err(|_| {
                r.invalid(format!(
                    "MDLV{mdl_version:04} position block: truncated, {len} bytes needed"
                ))
            })?;
        }
        flag => return Err(r.invalid(format!("MDLV{mdl_version:04} position flag: {flag}"))),
    }

    let flag = r.u8()?;
    if flag != 1 {
        return Err(r.invalid(format!("MDLV{mdl_version:04} range flag: {flag}")));
    }
    let len = r.u32()? as usize;
    if !len.is_multiple_of(RANGE_RECORD_BYTES) {
        return Err(r.invalid(format!(
            "MDLV{mdl_version:04} range table: {len} bytes is not a multiple of {RANGE_RECORD_BYTES}"
        )));
    }
    if len > r.remaining() {
        return Err(r.invalid(format!(
            "MDLV{mdl_version:04} range table: truncated, {len} bytes needed"
        )));
    }
    let mut end = 0;
    for range in 0..len / RANGE_RECORD_BYTES {
        r.u32()?; // id
        let reserved = r.u32()?;
        if reserved != 0 {
            return Err(r.invalid(format!(
                "MDLV{mdl_version:04} range {range} reserved: {reserved}"
            )));
        }
        let start = r.u32()?;
        let count = r.u32()?;
        if start != end {
            return Err(r.invalid(format!(
                "MDLV{mdl_version:04} range {range} start: {start}, expected {end}"
            )));
        }
        end = start.checked_add(count).ok_or_else(|| {
            r.invalid(format!(
                "MDLV{mdl_version:04} range {range} count: index end overflow"
            ))
        })?;
    }
    if end as usize != index_count {
        return Err(r.invalid(format!(
            "MDLV{mdl_version:04} range coverage: {end} indices, expected {index_count}"
        )));
    }
    // The final reserved word is outside the declared range table length.
    let trailer = r.u32()?;
    if trailer != 0 {
        return Err(r.invalid(format!("MDLV{mdl_version:04} range trailer: {trailer}")));
    }
    Ok(())
}

/// Clips and the number of `MDAT` attachments before them.
fn parse_animations(
    r: &mut Reader<'_>,
    alternative: bool,
    bone_count: usize,
    charge: &mut Charge<'_>,
) -> Result<(Vec<PuppetAnimation>, usize), ContentError> {
    // Optional MDAT attachment sections and padding precede MDLA.
    let mut attachments = 0usize;
    let version = loop {
        if r.remaining() == 0 {
            return Ok((Vec::new(), attachments));
        }
        let text = r.string()?;
        let Some((kind, version)) = split_tag(text) else {
            continue;
        };
        match &kind {
            b"MDAT" => {
                r.u32()?;
                let count = usize::from(r.u16()?);
                if count > MAX_ATTACHMENTS {
                    return Err(r.invalid(format!("{count} attachments")));
                }
                for _ in 0..count {
                    r.u16()?;
                    r.string()?;
                    r.take(MDAT_ATTACHMENT_BYTES)?;
                }
                // Each attachment takes at least 67 bytes of the file, so the sum cannot overflow.
                attachments += count;
            }
            b"MDLA" => break version,
            _ => {}
        }
    };
    if version == 0 {
        return Ok((Vec::new(), attachments));
    }
    r.u32()?; // end offset
    let count = r.u32()? as usize;
    if count > MAX_ANIMATIONS {
        return Err(r.invalid(format!("{count} animations")));
    }
    let mut animations = Vec::with_capacity(count.min(r.remaining() / 16));
    for _ in 0..count {
        let mut id = 0;
        while id == 0 {
            id = r.i32()?;
        }
        if id < 0 {
            return Err(r.invalid(format!("animation id {id}")));
        }
        r.i32()?;
        let mut name = r.string()?;
        if name.is_empty() {
            name = r.string()?;
        }
        charge.add(1, size_of::<PuppetAnimation>())?;
        charge.add(name.len(), 1)?;
        let name = String::from_utf8_lossy(name).into_owned();
        let mode = match r.string()? {
            b"" | b"loop" => PlayMode::Loop,
            b"mirror" => PlayMode::Mirror,
            b"single" => PlayMode::Single,
            other => {
                crate::warning::warn(
                    r.asset,
                    format!(
                        "animation {id}: unknown play mode {:?}; it loops",
                        String::from_utf8_lossy(other)
                    ),
                );
                PlayMode::Loop
            }
        };
        let fps = r.f32()?;
        let length = u32::try_from(r.i32()?)
            .map_err(|_| r.invalid(format!("animation {id} negative length")))?;
        r.i32()?;
        // Track `b` animates bone `b`. Like catsout's `WPPuppet::genFrame`, which
        // reads tracks only by bone index, tracks past the last bone are never
        // used: they are skipped, not retained (decision `scene/puppet-extra-tracks-dropped`).
        // Each track is at least 8 bytes, so the loop is bounded by the file.
        let track_count = r.u32()? as usize;
        let kept = track_count.min(bone_count);
        charge.add(kept, size_of::<Vec<Trs>>())?;
        let mut tracks = Vec::with_capacity(kept);
        for index in 0..track_count {
            r.i32()?;
            let size = r.u32()? as usize;
            if !size.is_multiple_of(KEY_BYTES) {
                return Err(r.invalid(format!("animation {id}: key block of {size} bytes")));
            }
            let raw = r.take(size)?;
            if index >= kept {
                continue;
            }
            charge.add(size / KEY_BYTES, size_of::<Trs>())?;
            let mut keys = Vec::with_capacity(size / KEY_BYTES);
            for chunk in raw.as_chunks::<KEY_BYTES>().0 {
                let mut k = Reader {
                    bytes: chunk,
                    at: 0,
                    asset: r.asset,
                };
                let translation = [k.f32()?, k.f32()?, k.f32()?];
                let angles = [k.f32()?, k.f32()?, k.f32()?];
                let scale = [k.f32()?, k.f32()?, k.f32()?];
                keys.push(Trs {
                    translation,
                    rotation: Quat::from_euler(angles),
                    scale,
                });
            }
            tracks.push(keys);
        }
        if alternative {
            r.take(2)?;
        } else if version == 3 {
            r.take(1)?;
        } else {
            let events = r.u32()? as usize;
            if events > MAX_EXTRA_EVENTS {
                return Err(r.invalid(format!("animation {id}: {events} events")));
            }
            for _ in 0..events {
                r.f32()?;
                r.string()?;
            }
        }
        animations.push(PuppetAnimation {
            id,
            name,
            mode,
            fps,
            length,
            tracks,
        });
    }
    Ok((animations, attachments))
}

/// The keys of a bone's simulation settings that decide whether the bone is
/// simulated (decision `scene/puppet-simulation-partial`); other keys are ignored.
#[derive(Deserialize)]
struct BoneSimulation {
    /// Simulation strength; `null` or absent disables the simulation.
    s: Option<IgnoredAny>,
    /// Rotation is simulated.
    r: Option<bool>,
    /// Translation is simulated.
    t: Option<bool>,
    /// The bone is solved by inverse kinematics.
    ik: Option<bool>,
}

impl BoneSimulation {
    /// An empty string carries no settings.
    fn parse(text: &[u8]) -> Result<Self, serde_json::Error> {
        if text.is_empty() {
            return Ok(Self {
                s: None,
                r: None,
                t: None,
                ik: None,
            });
        }
        serde_json::from_slice(text)
    }

    fn simulates(&self) -> bool {
        self.s.is_some() && (self.r == Some(true) || self.t == Some(true))
    }
}

/// `XXXX0000` section tag: four ASCII letters and a decimal version.
fn split_tag(text: &[u8]) -> Option<([u8; 4], u32)> {
    if text.len() != 8 || !text[4..].iter().all(u8::is_ascii_digit) {
        return None;
    }
    let version = std::str::from_utf8(&text[4..]).ok()?.parse().ok()?;
    Some(([text[0], text[1], text[2], text[3]], version))
}

/// Running retained-bytes charge of one parse against the caller's budget.
struct Charge<'a> {
    used: usize,
    budget: usize,
    asset: &'a str,
}

impl Charge<'_> {
    /// Charges `count` items of `size` bytes before they are allocated.
    fn add(&mut self, count: usize, size: usize) -> Result<(), ContentError> {
        self.used = count
            .checked_mul(size)
            .and_then(|bytes| self.used.checked_add(bytes))
            .filter(|used| *used <= self.budget)
            .ok_or_else(|| invalid(self.asset, "scene puppet budget exceeded"))?;
        Ok(())
    }
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
    asset: &'a str,
}

impl<'a> Reader<'a> {
    fn invalid(&self, reason: impl Into<String>) -> ContentError {
        invalid(
            self.asset,
            format!("puppet at byte {}: {}", self.at, reason.into()),
        )
    }
    fn remaining(&self) -> usize {
        self.bytes.len() - self.at
    }
    fn take(&mut self, count: usize) -> Result<&'a [u8], ContentError> {
        if count > self.remaining() {
            return Err(self.invalid(format!("truncated, {count} bytes needed")));
        }
        let slice = &self.bytes[self.at..self.at + count];
        self.at += count;
        Ok(slice)
    }
    fn array<const N: usize>(&mut self) -> Result<[u8; N], ContentError> {
        let slice = self.take(N)?;
        Ok(std::array::from_fn(|i| slice[i]))
    }
    fn u8(&mut self) -> Result<u8, ContentError> {
        self.array().map(u8::from_le_bytes)
    }
    fn u16(&mut self) -> Result<u16, ContentError> {
        self.array().map(u16::from_le_bytes)
    }
    fn u32(&mut self) -> Result<u32, ContentError> {
        self.array().map(u32::from_le_bytes)
    }
    fn i32(&mut self) -> Result<i32, ContentError> {
        self.array().map(i32::from_le_bytes)
    }
    fn f32(&mut self) -> Result<f32, ContentError> {
        let value = f32::from_le_bytes(self.array()?);
        if value.is_finite() {
            Ok(value)
        } else {
            Err(self.invalid("non-finite number"))
        }
    }
    /// NUL-terminated bytes, without the terminator.
    fn string(&mut self) -> Result<&'a [u8], ContentError> {
        let rest = &self.bytes[self.at..];
        let end = rest
            .iter()
            .take(MAX_STRING + 1)
            .position(|&b| b == 0)
            .ok_or_else(|| self.invalid("unterminated or oversized string"))?;
        let text = &rest[..end];
        self.at += end + 1;
        Ok(text)
    }
    fn tag(&mut self) -> Result<([u8; 4], u32), ContentError> {
        let text = self.string()?;
        split_tag(text).ok_or_else(|| self.invalid("malformed section tag"))
    }
}

#[cfg(any(test, feature = "test-support"))]
#[path = "puppet_writer.rs"]
pub mod writer;

#[cfg(test)]
#[path = "puppet_tests.rs"]
mod tests;
