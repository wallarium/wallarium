//! Placement of a scene or video frame on an output: `fit` and `position`,
//! the analogues of CSS `object-fit` and `object-position`.
//!
//! Every path that puts content on an output derives its transform here:
//! scene composition (`v[10]` of `scene.wgsl`), particles, the bloom present,
//! CPU/video frames, the visible-crop region and the pointer mapping. A
//! transform onto a target of the content's own size is the identity for any
//! placement, so intermediate scene-sized compositions never move.
//!
//! A scene on an output is a [`ScenePlacement`] (decision
//! `scene/camera-zoom-scene-centre`): the placement puts the camera window —
//! the central `1 / zoom` of the scene, stretched to the scene's size — on the
//! output, and the scene is zoomed inside that window. Its transform, margins,
//! pointer mapping and visible region all come from that one type; the
//! scene renderer takes every output path from it. Scene-sized intermediate
//! compositions (bloom, snapshot prefixes) are neither placed nor zoomed; they
//! use [`Transform::IDENTITY`].
use wlr_content::CameraZoom;

use crate::RenderError;

/// How the content is scaled into the output.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Fit {
    /// Uniform scale that fills the output; the excess is cropped.
    #[default]
    Cover,
    /// Uniform scale that shows the whole content; black margins fill the rest.
    Contain,
    /// Each axis scaled to the output; proportions change.
    Stretch,
}

impl Fit {
    /// Parses `cover`, `contain` or `stretch`.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "cover" => Some(Self::Cover),
            "contain" => Some(Self::Contain),
            "stretch" => Some(Self::Stretch),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Cover => "cover",
            Self::Contain => "contain",
            Self::Stretch => "stretch",
        }
    }
}

/// Fit plus the position of the crop window, `[x, y]` in `0..=1`
/// (0 — left/top edge of the content, 1 — right/bottom, 0.5 — center).
///
/// Position moves only the cover crop: contain and stretch leave no room
/// along a cropped axis, so a non-center position there is rejected.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Placement {
    fit: Fit,
    position: [f64; 2],
}

impl Default for Placement {
    fn default() -> Self {
        Self {
            fit: Fit::Cover,
            position: Self::CENTER,
        }
    }
}

impl Placement {
    /// The default position: centered on both axes.
    pub const CENTER: [f64; 2] = [0.5, 0.5];

    /// # Errors
    /// Rejects a position outside `0..=1` or nonfinite, and a non-center
    /// position with a fit other than cover.
    pub fn new(fit: Fit, position: [f64; 2]) -> Result<Self, RenderError> {
        if position
            .iter()
            .any(|axis| !axis.is_finite() || !(0.0..=1.0).contains(axis))
        {
            return Err(RenderError::Input(
                "placement position must be finite in 0..1".into(),
            ));
        }
        if fit != Fit::Cover && position != Self::CENTER {
            return Err(RenderError::Input(format!(
                "placement position applies only to cover, not {}",
                fit.name()
            )));
        }
        Ok(Self { fit, position })
    }

    pub fn fit(self) -> Fit {
        self.fit
    }

    pub fn position(self) -> [f64; 2] {
        self.position
    }

    /// Maps a normalized surface point to normalized content coordinates of a
    /// scene shown with camera `zoom`. Both use a top-left origin with Y down.
    /// Returns `None` in a contain margin or for invalid dimensions or surface
    /// coordinates.
    #[must_use]
    pub fn surface_to_content_uv(
        self,
        surface_uv: [f64; 2],
        content_size: [u32; 2],
        output_size: [u32; 2],
        zoom: CameraZoom,
    ) -> Option<[f64; 2]> {
        if content_size.contains(&0)
            || output_size.contains(&0)
            || !surface_uv.iter().all(|axis| (0.0..=1.0).contains(axis))
        {
            return None;
        }
        self.scene(content_size, output_size, zoom)
            .surface_to_content(surface_uv)
    }

    /// A scene of `content` pixels with camera `zoom` on an output of `output` pixels.
    pub(crate) fn scene(
        self,
        content: [u32; 2],
        output: [u32; 2],
        zoom: CameraZoom,
    ) -> ScenePlacement {
        ScenePlacement {
            placement: self,
            content,
            output,
            zoom,
        }
    }

    /// Content rectangle `[x0, y0, x1, y1]` (content units, Y up) an output
    /// shows: the cover crop window at its position, the whole content under
    /// contain and stretch. The same window as [`Self::transform`], kept in
    /// f64 so the visible crop's rectangles stay exact.
    fn window_region(self, content: [u32; 2], output: [u32; 2]) -> [f64; 4] {
        let [cw, ch] = content.map(f64::from);
        if self.fit != Fit::Cover {
            return [0., 0., cw, ch];
        }
        let [ow, oh] = output.map(f64::from);
        let scale = (ow / cw).max(oh / ch);
        // Position Y is top-down, the content Y up: 0 shows the content's top.
        let (x0, x1) = window(cw, ow / scale, self.position[0]);
        let (y0, y1) = window(ch, oh / scale, 1. - self.position[1]);
        [x0, y0, x1, y1]
    }

    /// Clip-space transform of `content` pixels onto `output` pixels.
    pub(crate) fn transform(self, content: [u32; 2], output: [u32; 2]) -> Transform {
        let scale = match self.fit {
            Fit::Cover => crate::cover_scale(content, output),
            Fit::Contain => contain_scale(content, output),
            Fit::Stretch => [1.0, 1.0],
        };
        // Clip space is Y up, position Y down: 0 puts the content's top edge
        // on the output's top edge. Center keeps an exact zero offset.
        let offset = |scale: f32, position: f64, sign: f64| {
            if position == 0.5 {
                0.0
            } else {
                (sign * (1.0 - f64::from(scale)) * (2.0 * position - 1.0)) as f32
            }
        };
        Transform {
            scale,
            offset: [
                offset(scale[0], self.position[0], 1.0),
                offset(scale[1], self.position[1], -1.0),
            ],
        }
    }

    /// Video frame window: UV extent and UV center shift of the frame shown
    /// on an output (`uv = (output_uv - .5) * extent + .5 + shift`). Cover
    /// keeps the former centered crop bit for bit;
    /// UV outside `0..1` is a contain margin.
    pub(crate) fn frame_window(self, frame: [u32; 2], output: [u32; 2]) -> ([f32; 2], [f32; 2]) {
        let ratio = (output[0] as f32 / output[1] as f32) / (frame[0] as f32 / frame[1] as f32);
        let crop_x = [ratio, 1.];
        let crop_y = [1., 1. / ratio];
        let extent = match self.fit {
            Fit::Cover if ratio < 1. => crop_x,
            Fit::Cover => crop_y,
            Fit::Contain if ratio < 1. => crop_y,
            Fit::Contain => crop_x,
            Fit::Stretch => [1., 1.],
        };
        let shift = std::array::from_fn(|axis| {
            if self.position[axis] == 0.5 {
                0.0
            } else {
                ((1.0 - f64::from(extent[axis])) * (self.position[axis] - 0.5)) as f32
            }
        });
        (extent, shift)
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

/// Uniform fit that shows the whole content (the counterpart of `cover_scale`).
fn contain_scale(content: [u32; 2], output: [u32; 2]) -> [f32; 2] {
    let scale = (output[0] as f32 / content[0] as f32).min(output[1] as f32 / content[1] as f32);
    [
        content[0] as f32 * scale / output[0] as f32,
        content[1] as f32 * scale / output[1] as f32,
    ]
}

/// `clip_out = clip_content * scale + offset`, clip space Y up.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Transform {
    pub(crate) scale: [f32; 2],
    pub(crate) offset: [f32; 2],
}

impl Transform {
    /// Content drawn onto a target of its own size, unplaced and unzoomed.
    pub(crate) const IDENTITY: Self = Self {
        scale: [1.0, 1.0],
        offset: [0.0, 0.0],
    };

    /// `v[10]` of `scene.wgsl`.
    pub(crate) fn uniform(self) -> [f32; 4] {
        [self.scale[0], self.scale[1], self.offset[0], self.offset[1]]
    }

    /// Top-left UV shift of the content center on the output.
    pub(crate) fn uv_shift(self) -> [f32; 2] {
        [self.offset[0] * 0.5, -self.offset[1] * 0.5]
    }

    /// Output pixels `[x0, y0, x1, y1]` whose centers lie on the content.
    pub(crate) fn content_pixels(self, output: [u32; 2]) -> [u32; 4] {
        let edge = |clip: f64, size: u32, down: bool| {
            let unit = if down { 1.0 - clip } else { clip + 1.0 } * 0.5;
            let pixel = (unit * f64::from(size) - 0.5).ceil();
            pixel.clamp(0.0, f64::from(size)) as u32
        };
        let [sx, sy] = self.scale.map(f64::from);
        let [ox, oy] = self.offset.map(f64::from);
        [
            edge(ox - sx, output[0], false),
            edge(oy + sy, output[1], true),
            edge(ox + sx, output[0], false),
            edge(oy - sy, output[1], true),
        ]
    }

    /// Scissor rectangles `[x, y, width, height]` of the output outside the
    /// content (contain margins); empty when the content covers the output.
    pub(crate) fn margins(self, output: [u32; 2]) -> Vec<[u32; 4]> {
        let [x0, y0, x1, y1] = self.content_pixels(output);
        let [w, h] = output;
        [
            [0, 0, x0, h],
            [x1, 0, w - x1, h],
            [0, 0, w, y0],
            [0, y1, w, h - y1],
        ]
        .into_iter()
        .filter(|rect| rect[2] > 0 && rect[3] > 0)
        .collect()
    }

    /// Top-left normalized surface point to top-left normalized content
    /// point; `None` in a margin. Rounding within 1e-9 of an edge clamps.
    pub(crate) fn surface_to_content(self, surface: [f64; 2]) -> Option<[f64; 2]> {
        // Cover's f32 scale may round just below one (see `map_surface_uv`).
        let scale = self.scale.map(|component| {
            if component.to_bits() == 0x3f7f_ffff {
                1.0
            } else {
                f64::from(component)
            }
        });
        let shift = self.uv_shift().map(f64::from);
        let mut content = [0.0; 2];
        for axis in 0..2 {
            let value = 0.5 + ((surface[axis] - 0.5) - shift[axis]) / scale[axis];
            if !(-1e-9..=1.0 + 1e-9).contains(&value) {
                return None;
            }
            content[axis] = value.clamp(0.0, 1.0);
        }
        Some(content)
    }
}

/// A scene on an output: the placement puts the camera window on the output,
/// the scene is zoomed about its centre inside it. Zoom one is the placement
/// alone, bit for bit.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ScenePlacement {
    placement: Placement,
    content: [u32; 2],
    output: [u32; 2],
    zoom: CameraZoom,
}

impl ScenePlacement {
    /// The camera window on the output: the unzoomed placement. Outside it
    /// are the contain margins.
    fn window(self) -> Transform {
        self.placement.transform(self.content, self.output)
    }

    /// The scene drawn on the output: the window's scale grows by the zoom,
    /// its centre stays.
    pub(crate) fn transform(self) -> Transform {
        let window = self.window();
        Transform {
            scale: window.scale.map(|scale| scale * self.zoom.get()),
            offset: window.offset,
        }
    }

    /// Output pixels `[x0, y0, x1, y1]` whose centers lie in the camera window.
    pub(crate) fn content_pixels(self) -> [u32; 4] {
        self.window().content_pixels(self.output)
    }

    /// Scissor rectangles of the contain margins outside the camera window;
    /// whatever the zoomed scene drew there is painted over.
    pub(crate) fn margins(self) -> Vec<[u32; 4]> {
        self.window().margins(self.output)
    }

    /// Top-left normalized surface point to top-left normalized scene point;
    /// `None` in a contain margin.
    pub(crate) fn surface_to_content(self, surface: [f64; 2]) -> Option<[f64; 2]> {
        let window = self.window().surface_to_content(surface)?;
        Some(window.map(|value| self.unzoomed(value, 0.5)))
    }

    /// Scene rectangle `[x0, y0, x1, y1]` (scene units, Y up) the output shows:
    /// the window region of the placement, contracted toward the scene centre.
    pub(crate) fn visible_region(self) -> [f64; 4] {
        let [sw, sh] = self.content.map(f64::from);
        let [x0, y0, x1, y1] = self.placement.window_region(self.content, self.output);
        [
            self.unzoomed(x0, sw * 0.5),
            self.unzoomed(y0, sh * 0.5),
            self.unzoomed(x1, sw * 0.5),
            self.unzoomed(y1, sh * 0.5),
        ]
    }

    /// A camera-window coordinate as a scene coordinate: `centre + (value -
    /// centre) / zoom`, written so that zoom one returns `value` exactly.
    fn unzoomed(self, value: f64, centre: f64) -> f64 {
        let zoom = f64::from(self.zoom.get());
        value / zoom + centre * (1.0 - 1.0 / zoom)
    }
}

#[cfg(test)]
#[path = "placement_tests.rs"]
mod tests;
