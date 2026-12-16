//! Visible-region crop of native layer effect chains (decision `render/visible-crop-native-chains`).
//!
//! A layer's effect chain runs at the layer's own size, but the outputs only
//! show the part of the scene their placement keeps. Each production
//! derives, per eligible layer, the layer-UV rectangle its composite samples for
//! the union of visible output rectangles, and propagates it backwards through
//! the chain by each native pass's read footprint (`scene.wgsl`). Every pass
//! then draws only its rectangle through a scissor on the same, unchanged target:
//! UV, samplers, `clamp-to-edge` and texture sizes stay as they were, so the
//! visible output is bit-identical. Texels outside the scissor are cleared and
//! never read by a visible fragment.
//!
//! A layer is cropped only when every pass is native with a known footprint and
//! nothing else reads its output: authored GLSL, frame history, indexed meshes, layers
//! read by other layers, scene-prefix (snapshot) scenes, bloom and parallax
//! layers stay whole.
use crate::{ImageTarget, Params, PreparedPass};

/// Variable selecting the mode at renderer creation: `off`, `on` (default) or `poison`.
pub const ENV: &str = "WLR_RENDER_VISIBLE_CROP";

/// Whether layer effect chains are cropped to the visible outputs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum VisibleCrop {
    /// Every pass covers its whole target (the behaviour before decision `render/visible-crop-native-chains`).
    Off,
    /// Native chains draw only what the visible outputs need.
    #[default]
    On,
    /// As `On`, but cropped targets are cleared to opaque magenta instead of
    /// transparency: any read outside the computed footprint shows up in the
    /// output. Test mode only.
    Poison,
}

impl VisibleCrop {
    /// Reads [`ENV`]; anything but `off`/`0`/`poison` is `On`.
    pub(crate) fn from_env() -> Self {
        match std::env::var(ENV).as_deref() {
            Ok("off" | "0") => Self::Off,
            Ok("poison") => Self::Poison,
            _ => Self::On,
        }
    }
}

pub(crate) const POISON: wgpu::Color = wgpu::Color {
    r: 1.0,
    g: 0.0,
    b: 1.0,
    a: 1.0,
};

/// Axis-aligned rectangle `[x0, x1] × [y0, y1]`: scene units with Y up for
/// visible regions, layer UV with Y down for pass needs.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Rect {
    pub x0: f64,
    pub y0: f64,
    pub x1: f64,
    pub y1: f64,
}

impl Rect {
    pub(crate) const UNIT: Self = Self {
        x0: 0.,
        y0: 0.,
        x1: 1.,
        y1: 1.,
    };

    pub(crate) fn union(self, other: Self) -> Self {
        Self {
            x0: self.x0.min(other.x0),
            y0: self.y0.min(other.y0),
            x1: self.x1.max(other.x1),
            y1: self.y1.max(other.y1),
        }
    }

    pub(crate) fn contains(self, other: Self) -> bool {
        self.x0 <= other.x0 && self.y0 <= other.y0 && self.x1 >= other.x1 && self.y1 >= other.y1
    }

    fn grow(self, dx: f64, dy: f64) -> Self {
        Self {
            x0: self.x0 - dx,
            y0: self.y0 - dy,
            x1: self.x1 + dx,
            y1: self.y1 + dy,
        }
    }

    fn scaled_toward(self, length: f64, center: [f64; 2]) -> Self {
        // Image of the box under uv ↦ (1 − L)·uv + L·C (affine, so a box).
        let map = |value: f64, axis: usize| (1. - length) * value + length * center[axis];
        let (a, b) = (map(self.x0, 0), map(self.x1, 0));
        let (c, d) = (map(self.y0, 1), map(self.y1, 1));
        Self {
            x0: a.min(b),
            y0: c.min(d),
            x1: a.max(b),
            y1: c.max(d),
        }
    }

    fn translated(self, d: [f64; 2]) -> Self {
        Self {
            x0: self.x0 + d[0],
            y0: self.y0 + d[1],
            x1: self.x1 + d[0],
            y1: self.y1 + d[1],
        }
    }

    /// Inside the unit square on an axis that clamps; the whole axis where a
    /// wrapping sampler would read past an edge.
    fn sampled(self, wraps: bool) -> Self {
        let mut rect = self;
        if wraps && (rect.x0 < 0. || rect.x1 > 1.) {
            (rect.x0, rect.x1) = (0., 1.);
        }
        if wraps && (rect.y0 < 0. || rect.y1 > 1.) {
            (rect.y0, rect.y1) = (0., 1.);
        }
        Self {
            x0: rect.x0.clamp(0., 1.),
            y0: rect.y0.clamp(0., 1.),
            x1: rect.x1.clamp(0., 1.),
            y1: rect.y1.clamp(0., 1.),
        }
    }
}

/// Scene rectangle (scene units, Y up) an output of `output` physical pixels
/// shows under `placement` and camera `zoom`. The placement picks its window
/// from the camera's view: the cover crop window at its position (centered by
/// default, as [`crate::cover_scale`]), the whole view and its margins under
/// contain, the whole view under stretch. The camera's view is the scene
/// contracted toward its centre by `1 / zoom` (`Transform::zoomed` in scene
/// units); what lies on the scene is visible.
pub(crate) fn output_region(
    scene: [u32; 2],
    output: [u32; 2],
    placement: crate::Placement,
    zoom: wlr_content::CameraZoom,
) -> Rect {
    let [sw, sh] = scene.map(f64::from);
    let [ow, oh] = output.map(f64::from);
    let (w, h) = match placement.fit() {
        crate::Fit::Cover => {
            let scale = (ow / sw).max(oh / sh);
            (ow / scale, oh / scale)
        }
        crate::Fit::Contain => {
            let scale = (ow / sw).min(oh / sh);
            (ow / scale, oh / scale)
        }
        crate::Fit::Stretch => (sw, sh),
    };
    // Position Y is top-down, the scene Y up: 0 shows the scene's top.
    let [px, py] = placement.position();
    let (x0, x1) = window(sw, w, px);
    let (y0, y1) = window(sh, h, 1. - py);
    // Zoom one contracts by zero and keeps every bit.
    let shown = Rect { x0, y0, x1, y1 }
        .scaled_toward(1. - 1. / f64::from(zoom.get()), [sw * 0.5, sh * 0.5]);
    Rect {
        x0: shown.x0.max(0.),
        y0: shown.y0.max(0.),
        x1: shown.x1.min(sw),
        y1: shown.y1.min(sh),
    }
}

/// `[start, end)` of a window of `shown` units at `position` along `whole`;
/// the centered window keeps its original (bit-exact) form.
fn window(whole: f64, shown: f64, position: f64) -> (f64, f64) {
    if position == 0.5 {
        ((whole - shown) * 0.5, (whole + shown) * 0.5)
    } else {
        let start = (whole - shown) * position;
        (start, start + shown)
    }
}

/// Output sizes recently composed or announced; their union is the visible region.
#[derive(Clone, Debug, Default)]
pub(crate) struct Outputs {
    /// Physical size and the production revision it was last used at.
    entries: Vec<([u32; 2], u64)>,
}

/// Distinct output sizes remembered; the least recently used one is dropped past it.
const MAX_OUTPUTS: usize = 8;
/// Productions after which an output size nobody composed stops widening the region.
const RETAIN: u64 = 240;

impl Outputs {
    pub(crate) fn replace(&mut self, sizes: &[[u32; 2]], revision: u64) -> Self {
        let previous = std::mem::take(self);
        for &size in sizes {
            self.touch(size, revision);
        }
        previous
    }

    pub(crate) fn touch(&mut self, size: [u32; 2], revision: u64) {
        if let Some(entry) = self.entries.iter_mut().find(|entry| entry.0 == size) {
            entry.1 = entry.1.max(revision);
            return;
        }
        if self.entries.len() == MAX_OUTPUTS
            && let Some(oldest) = self
                .entries
                .iter()
                .enumerate()
                .min_by_key(|(_, entry)| entry.1)
                .map(|(index, _)| index)
        {
            self.entries.swap_remove(oldest);
        }
        self.entries.push((size, revision));
    }

    /// Union of the visible rectangles of the retained sizes; `None` (no crop)
    /// before any output is known.
    pub(crate) fn region(
        &mut self,
        scene: [u32; 2],
        placement: crate::Placement,
        zoom: wlr_content::CameraZoom,
        revision: u64,
    ) -> Option<Rect> {
        self.entries
            .retain(|entry| revision.saturating_sub(entry.1) <= RETAIN);
        self.entries
            .iter()
            .map(|entry| output_region(scene, entry.0, placement, zoom))
            .reduce(Rect::union)
    }
}

/// Static crop plan of one eligible layer chain.
#[derive(Debug)]
pub(crate) struct ImagePlan {
    /// The pass that produced each bound input of each pass; `None` for
    /// uploads and masks nothing in the chain writes.
    inputs: Vec<[Option<usize>; 3]>,
    /// The chain's source sampler repeats: a read past an edge wraps around.
    wraps: bool,
    /// Leading passes the effect cache may reuse across productions: always whole.
    cached: usize,
}

impl ImagePlan {
    /// Plans a quad layer's all-native chain when it writes `last` and its
    /// targets form a simple chain.
    pub(crate) fn new(
        image: &wlr_content::SceneImage,
        passes: &[PreparedPass],
        last: usize,
        wraps: bool,
        cached: usize,
    ) -> Option<Self> {
        if image.puppet.is_some() || image.mesh.is_some() {
            return None;
        }
        let mut outputs = Vec::with_capacity(passes.len());
        let mut inputs = Vec::with_capacity(passes.len());
        for pass in passes {
            let PreparedPass::Native(pass) = pass else {
                return None;
            };
            if outputs.contains(&pass.output) || pass.inputs.contains(&pass.output) {
                return None;
            }
            inputs.push(
                pass.inputs
                    .map(|input| outputs.iter().position(|&output| output == input)),
            );
            outputs.push(pass.output);
        }
        (outputs.last() == Some(&last)).then_some(Self {
            inputs,
            wraps,
            cached,
        })
    }

    /// Sets the scissor of every pass for `region` (scene units) seen through
    /// the composite `params` at `origin`. Returns whether any pass is cropped.
    pub(crate) fn apply(
        &self,
        passes: &mut [PreparedPass],
        targets: &(impl std::ops::Index<usize, Output = ImageTarget> + ?Sized),
        params: &Params,
        origin: [f32; 2],
        region: Rect,
        need: &mut Vec<Option<Rect>>,
    ) -> bool {
        // Two scene units of slack keep a quad edge on the output edge planned.
        let Some(visible) = layer_uv(params, origin, region.grow(2., 2.)) else {
            // The quad covers no visible pixel and nothing else reads the chain
            // (planned layers only): skip every pass the effect cache does not
            // reuse (decision `render/visible-crop-skips-hidden-layers`).
            for (index, pass) in passes.iter_mut().enumerate() {
                if let PreparedPass::Native(pass) = pass {
                    pass.scissor = (index >= self.cached).then_some(SKIP);
                }
            }
            return passes.len() > self.cached;
        };
        need.clear();
        need.resize(passes.len(), None);
        let size = |target: usize| {
            let texture = &targets[target].texture;
            [texture.width(), texture.height()]
        };
        let native = |pass: &PreparedPass| match pass {
            PreparedPass::Native(pass) => pass.output,
            _ => unreachable!("planned chains are all native"),
        };
        let last = passes.len() - 1;
        // The composite samples bilinearly with the chain's source sampler.
        need[last] = Some(margin(visible, size(native(&passes[last]))).sampled(self.wraps));
        let mut cropped = false;
        for index in (0..passes.len()).rev() {
            let PreparedPass::Native(pass) = &mut passes[index] else {
                unreachable!("planned chains are all native");
            };
            let output = if index < self.cached {
                Rect::UNIT
            } else {
                need[index].unwrap_or(Rect::UNIT)
            };
            pass.scissor = scissor(output, size(pass.output));
            cropped |= pass.scissor.is_some();
            for (slot, producer) in self.inputs[index].iter().enumerate() {
                let Some(producer) = *producer else { continue };
                let Some(read) = footprint(&pass.params, slot, output) else {
                    continue;
                };
                let read = margin(read, size(pass.inputs[slot])).sampled(slot == 0 && self.wraps);
                need[producer] = Some(need[producer].map_or(read, |rect| rect.union(read)));
            }
        }
        cropped
    }
}

/// Scissor of a pass that is not drawn at all (an empty rectangle).
pub(crate) const SKIP: [u32; 4] = [0, 0, 0, 0];

/// Removes every scissor: the chain covers its whole targets.
pub(crate) fn clear(passes: &mut [PreparedPass]) {
    for pass in passes {
        if let PreparedPass::Native(pass) = pass {
            pass.scissor = None;
        }
    }
}

/// Two texels of a `size` target on every side: one for the bilinear
/// neighbour, one for interpolation and rounding error.
fn margin(rect: Rect, size: [u32; 2]) -> Rect {
    rect.grow(2. / f64::from(size[0]), 2. / f64::from(size[1]))
}

/// Layer-UV rectangle (Y down) of the layer quad under the scene `region`,
/// with the composite placement of `scene.wgsl`'s vertex shader (mode 0).
/// `None` when the quad is degenerate or entirely outside the region.
fn layer_uv(params: &Params, origin: [f32; 2], region: Rect) -> Option<Rect> {
    let [w, h] = [f64::from(params.v[7][2]), f64::from(params.v[7][3])];
    if w.abs() < 1e-6 || h.abs() < 1e-6 {
        return None;
    }
    let (sin, cos) = f64::from(params.v[8][0]).sin_cos();
    let [ox, oy] = origin.map(f64::from);
    let corner = |x: f64, y: f64| {
        let (dx, dy) = (x - ox, y - oy);
        let local = [cos * dx + sin * dy, -sin * dx + cos * dy];
        [local[0] / w + 0.5, 0.5 - local[1] / h]
    };
    let corners = [
        corner(region.x0, region.y0),
        corner(region.x1, region.y0),
        corner(region.x0, region.y1),
        corner(region.x1, region.y1),
    ];
    let mut rect = Rect {
        x0: f64::INFINITY,
        y0: f64::INFINITY,
        x1: f64::NEG_INFINITY,
        y1: f64::NEG_INFINITY,
    };
    for [u, v] in corners {
        rect = rect.union(Rect {
            x0: u,
            y0: v,
            x1: u,
            y1: v,
        });
    }
    let rect = Rect {
        x0: rect.x0.max(0.),
        y0: rect.y0.max(0.),
        x1: rect.x1.min(1.),
        y1: rect.y1.min(1.),
    };
    (rect.x0.is_finite() && rect.x0 < rect.x1 && rect.y0 < rect.y1).then_some(rect)
}

/// UV rectangle of input `slot` (0 image, 1 base, 2 noise) that a native pass
/// reads to write `output`; `None` when the mode does not read that slot.
/// Unknown reads are the whole input. Mirrors `scene.wgsl` `fragment`.
fn footprint(params: &Params, slot: usize, output: Rect) -> Option<Rect> {
    let v = &params.v;
    let mode = v[0][0] as u32;
    let f = |value: f32| f64::from(value);
    #[cfg(test)]
    if tests::NARROW_BLUR.get() && matches!((mode, slot), (3 | 4, 0)) {
        // Deliberately wrong footprint for the negative control test.
        return Some(output);
    }
    match (mode, slot) {
        // copy-like reads at the fragment's own UV
        (1 | 5 | 6 | 7, 0) | (5 | 8, 1) => Some(output),
        // godrays downsample: the optional mask at UV
        (1, 1) => (v[11][0] > 0.).then_some(output),
        (2, 0) => {
            let length = f(v[2][3]);
            Some(if v[11][1] > 0. {
                // directional: uv + d·L·(1 − f), f ∈ [0, 1]
                output.union(output.translated([f(v[11][2]) * length, f(v[11][3]) * length]))
            } else {
                // radial: uv + (C − uv)·L·(1 − f)
                output.union(output.scaled_toward(length, [f(v[2][1]), f(v[2][2])]))
            })
        }
        (3 | 4, 0) => {
            let taps = match v[4][1] as u32 {
                0 => 6.,
                1 => 3.,
                _ => 1.,
            };
            Some(if mode == 3 {
                output.grow(taps * f(v[4][2]).abs(), 0.)
            } else {
                output.grow(0., taps * f(v[4][3]).abs())
            })
        }
        // water ripple: |n.xy| ≤ 1 per axis, scaled by strength²
        (8, 0) => {
            let shift = f(v[2][1]) * f(v[2][1]);
            Some(output.grow(shift, shift))
        }
        (2..=5, 1 | 2) | (6 | 7, 2) => None,
        (6, 1) => (v[6][2] > 0.).then_some(Rect::UNIT),
        (7, 1) => (v[5][0] > 0.).then_some(Rect::UNIT),
        _ => Some(Rect::UNIT),
    }
}

/// Texel scissor `[x, y, width, height]` covering every texel centre in
/// `rect` plus one texel; `None` when that is the whole target.
fn scissor(rect: Rect, size: [u32; 2]) -> Option<[u32; 4]> {
    let axis = |low: f64, high: f64, side: u32| {
        let side_f = f64::from(side);
        let start = ((low * side_f).floor() - 1.).clamp(0., side_f - 1.) as u32;
        let end = ((high * side_f).ceil() + 1.).clamp(f64::from(start) + 1., side_f) as u32;
        (start, end)
    };
    let (x0, x1) = axis(rect.x0, rect.x1, size[0]);
    let (y0, y1) = axis(rect.y0, rect.y1, size[1]);
    if x0 == 0 && y0 == 0 && x1 == size[0] && y1 == size[1] {
        return None;
    }
    Some([x0, y0, x1 - x0, y1 - y0])
}

#[cfg(test)]
#[path = "visible_crop_tests.rs"]
pub(crate) mod tests;
