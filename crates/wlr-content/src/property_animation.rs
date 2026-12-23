//! Wallpaper Engine timeline curves for scene object properties.

use serde_json::{Map, Value};

use crate::{ImageLayerState, warning::warn};

const MAX_KEYS: usize = 4096;
// Beyond this time f64 cannot even distinguish adjacent whole seconds.
const MAX_SECONDS: f64 = (1_u64 << 53) as f64;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Mode {
    Loop { wrap: bool },
    Mirror,
    Single,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Handle {
    x: f64,
    y: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Key {
    frame: f64,
    value: f64,
    back: Handle,
    front: Handle,
}

/// A validated curve with up to four independently keyed components.
#[derive(Debug, Clone, PartialEq)]
pub struct PropertyAnimation {
    base: [f32; 4],
    channels: Vec<(usize, Vec<Key>)>,
    fps: f64,
    length: f64,
    mode: Mode,
    relative: bool,
}

impl PropertyAnimation {
    /// Parses the animation payload for a property with one to four components.
    /// An invalid or initially paused animation reports one warning and returns `None`.
    pub fn from_json(animation: &Value, base: &[f32], asset: &str, property: &str) -> Option<Self> {
        match Self::parse(animation, base) {
            Ok(animation) => Some(animation),
            Err(reason) => {
                warn(asset, format!("{property}: {reason}; using value"));
                None
            }
        }
    }

    fn parse(animation: &Value, base: &[f32]) -> Result<Self, String> {
        let animation = fields(
            animation,
            "animation",
            &["c0", "c1", "c2", "c3", "options", "relative"],
        )?;
        let options = fields(
            animation.get("options").ok_or("animation needs options")?,
            "options",
            &["fps", "length", "mode", "wraploop", "name", "startpaused"],
        )?;
        let fps = positive(options.get("fps"), "options.fps")?;
        let length = positive(options.get("length"), "options.length")?;
        let wrap = optional_bool(
            options.get("wraploop").filter(|value| !value.is_null()),
            "options.wraploop",
        )?;
        let mode = match options.get("mode").and_then(Value::as_str) {
            Some("loop") => Mode::Loop { wrap },
            Some("mirror") => Mode::Mirror,
            Some("single") => Mode::Single,
            _ => return Err("options.mode must be loop, mirror or single".into()),
        };
        if options.get("name").is_some_and(|name| !name.is_string()) {
            return Err("options.name must be a string".into());
        }
        let paused = optional_bool(options.get("startpaused"), "options.startpaused")?;
        let relative = optional_bool(animation.get("relative"), "relative")?;

        if !(1..=4).contains(&base.len()) || base.iter().any(|value| !value.is_finite()) {
            return Err("expected one to four finite base components".into());
        }
        let mut channels = Vec::new();
        for (index, name) in ["c0", "c1", "c2", "c3"].into_iter().enumerate() {
            let Some(channel) = animation.get(name) else {
                continue;
            };
            if index >= base.len() {
                return Err(format!("{name} exceeds the property component count"));
            }
            let keys = parse_channel(channel).map_err(|reason| format!("{name}: {reason}"))?;
            channels.push((index, keys));
        }
        if channels.is_empty() {
            return Err("animation has no channels".into());
        }
        if paused {
            return Err("options.startpaused needs SceneScript getAnimation().play()".into());
        }

        let mut static_value = [0.0; 4];
        static_value[..base.len()].copy_from_slice(base);
        Ok(Self {
            base: static_value,
            channels,
            fps,
            length,
            mode,
            relative,
        })
    }

    /// Samples the property in authored units, with unused components set to zero.
    #[must_use]
    pub fn sample(&self, seconds: f64) -> [f32; 4] {
        let mut value = self.base;
        self.overlay(seconds, &mut value);
        value
    }

    fn overlay(&self, seconds: f64, value: &mut [f32]) {
        let seconds = if seconds.is_nan() {
            0.0
        } else {
            seconds.clamp(0.0, MAX_SECONDS)
        };
        let frame = (seconds * self.fps).min(f64::MAX);
        let frame = match self.mode {
            Mode::Loop { .. } => frame % self.length,
            Mode::Mirror => {
                let phase = frame % (2.0 * self.length);
                if phase > self.length {
                    self.length - (phase - self.length)
                } else {
                    phase
                }
            }
            Mode::Single => frame.min(self.length),
        };
        let wrap = matches!(self.mode, Mode::Loop { wrap: true });
        for (index, keys) in &self.channels {
            let component = &mut value[*index];
            let base = if self.relative {
                f64::from(*component)
            } else {
                0.0
            };
            let curve = sample_channel(keys, frame, self.length, wrap);
            *component = (base + curve).clamp(-f64::from(f32::MAX), f64::from(f32::MAX)) as f32;
        }
    }
}

fn fields<'a>(
    value: &'a Value,
    context: &str,
    known: &[&str],
) -> Result<&'a Map<String, Value>, String> {
    let field_map = value
        .as_object()
        .ok_or_else(|| format!("{context} must be an object"))?;
    if let Some(key) = field_map.keys().find(|key| !known.contains(&key.as_str())) {
        return Err(format!("unknown {context} field {key:?}"));
    }
    Ok(field_map)
}

fn optional_bool(value: Option<&Value>, name: &str) -> Result<bool, String> {
    value.map_or(Ok(false), |value| {
        value
            .as_bool()
            .ok_or_else(|| format!("{name} must be boolean"))
    })
}

fn finite(value: Option<&Value>, name: &str) -> Result<f64, String> {
    value
        .and_then(Value::as_f64)
        .filter(|number| number.is_finite())
        .ok_or_else(|| format!("{name} must be a finite number"))
}

fn positive(value: Option<&Value>, name: &str) -> Result<f64, String> {
    let number = finite(value, name)?;
    if number <= 0.0 {
        return Err(format!("{name} must be positive"));
    }
    Ok(number)
}

fn component(value: Option<&Value>, name: &str) -> Result<f64, String> {
    let number = finite(value, name)?;
    if number.abs() > f64::from(f32::MAX) {
        return Err(format!("{name} is outside the finite f32 range"));
    }
    Ok(number)
}

fn parse_channel(channel: &Value) -> Result<Vec<Key>, String> {
    let keys = channel
        .as_array()
        .ok_or("channel must be an array of keys")?;
    if !(1..=MAX_KEYS).contains(&keys.len()) {
        return Err(format!("expected 1..={MAX_KEYS} keys"));
    }
    let mut keys: Vec<_> = keys.iter().map(parse_key).collect::<Result<_, _>>()?;
    keys.sort_by(|a, b| a.frame.total_cmp(&b.frame));
    // Stable sort followed by keeping the last authored key at each frame.
    keys.dedup_by(|later, earlier| {
        if later.frame == earlier.frame {
            *earlier = *later;
            true
        } else {
            false
        }
    });
    Ok(keys)
}

fn parse_key(key: &Value) -> Result<Key, String> {
    let key = fields(
        key,
        "key",
        &[
            "frame",
            "value",
            "front",
            "back",
            "lockangle",
            "locklength",
            "magic",
        ],
    )?;
    for field in ["lockangle", "locklength", "magic"] {
        optional_bool(key.get(field), field)?;
    }
    let frame = finite(key.get("frame"), "frame")?;
    Ok(Key {
        frame: if frame == 0.0 { 0.0 } else { frame },
        value: component(key.get("value"), "key value")?,
        front: parse_handle(key.get("front"), "front", 1.0)?,
        back: parse_handle(key.get("back"), "back", -1.0)?,
    })
}

fn parse_handle(value: Option<&Value>, name: &str, default_x: f64) -> Result<Handle, String> {
    let Some(value) = value else {
        return Ok(Handle {
            x: default_x,
            y: 0.0,
        });
    };
    // `magic` (auto-smoothed handle) is an editor flag; the stored x/y are used as is.
    let fields = fields(value, name, &["enabled", "magic", "x", "y"])?;
    optional_bool(fields.get("magic"), "handle magic")?;
    let enabled = fields
        .get("enabled")
        .and_then(Value::as_bool)
        .ok_or_else(|| format!("{name}.enabled must be boolean"))?;
    let x = if enabled || fields.contains_key("x") {
        finite(fields.get("x"), "handle x")?
    } else {
        0.0
    };
    let y = if enabled || fields.contains_key("y") {
        component(fields.get("y"), "handle y")?
    } else {
        0.0
    };
    Ok(if enabled {
        Handle { x, y }
    } else {
        Handle { x: 0.0, y: 0.0 }
    })
}

fn sample_channel(keys: &[Key], frame: f64, length: f64, wrap: bool) -> f64 {
    let first = keys[0];
    let last = keys[keys.len() - 1];
    if keys.len() == 1 {
        return first.value;
    }
    if frame < first.frame || frame > last.frame {
        if wrap {
            let start = last;
            let end = Key {
                frame: first.frame + length,
                ..first
            };
            let at = if frame < first.frame {
                frame + length
            } else {
                frame
            };
            if end.frame.is_finite() {
                if (start.frame..=end.frame).contains(&at) {
                    return sample_segment(start, end, at);
                }
            } else {
                // Translate the seam back one period if its far endpoint overflowed.
                let start = Key {
                    frame: last.frame - length,
                    ..last
                };
                let at = if frame < first.frame {
                    frame
                } else {
                    frame - length
                };
                if start.frame.is_finite() && (start.frame..=first.frame).contains(&at) {
                    return sample_segment(start, first, at);
                }
            }
        }
        return if frame < first.frame {
            first.value
        } else {
            last.value
        };
    }
    let next = keys.partition_point(|key| key.frame <= frame);
    match keys.get(next) {
        Some(&end) => sample_segment(keys[next - 1], end, frame),
        None => last.value,
    }
}

fn sample_segment(start: Key, end: Key, frame: f64) -> f64 {
    // Fractional keys still delimit their own segment. Between integer samples
    // (or either endpoint) the property advances linearly.
    let floor = frame.floor().max(start.frame);
    let ceil = frame.ceil().min(end.frame);
    let a = sample_bezier(start, end, floor);
    if floor == ceil {
        return a;
    }
    let b = sample_bezier(start, end, ceil);
    a + (b - a) * fraction(frame, floor, ceil)
}

fn fraction(at: f64, start: f64, end: f64) -> f64 {
    let span = end - start;
    if span.is_finite() {
        (at - start) / span
    } else {
        (at * 0.5 - start * 0.5) / (end * 0.5 - start * 0.5)
    }
}

fn sample_bezier(start: Key, end: Key, frame: f64) -> f64 {
    if frame <= start.frame {
        return start.value;
    }
    if frame >= end.frame {
        return end.value;
    }
    let x = fraction(frame, start.frame, end.frame);
    // Assumption: authored x handles are offsets in thirds of the segment.
    // Normalize time to [0, 1] and clamp controls there before inverting x(t).
    let x1 = (start.front.x / 3.0).clamp(0.0, 1.0);
    let x2 = (1.0 + end.back.x / 3.0).clamp(0.0, 1.0);
    if x1 == 0.0 && x2 == 1.0 && start.front.y == 0.0 && end.back.y == 0.0 {
        return start.value + (end.value - start.value) * x;
    }
    let (mut lo, mut hi) = (0.0, 1.0);
    for _ in 0..32 {
        let mid = f64::midpoint(lo, hi);
        if bezier(mid, 0.0, x1, x2, 1.0) < x {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    bezier(
        f64::midpoint(lo, hi),
        start.value,
        start.value + start.front.y,
        end.value + end.back.y,
        end.value,
    )
}

fn bezier(t: f64, a: f64, b: f64, c: f64, d: f64) -> f64 {
    let u = 1.0 - t;
    u * u * u * a + 3.0 * u * u * t * b + 3.0 * u * t * t * c + t * t * t * d
}

/// An image-layer property whose numeric components can be keyed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageProperty {
    Alpha,
    Color,
    Origin,
    Scale,
    Angles,
}

impl ImageProperty {
    pub(crate) const ALL: [Self; 5] = [
        Self::Alpha,
        Self::Color,
        Self::Origin,
        Self::Scale,
        Self::Angles,
    ];

    /// The property's authored scene key.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Alpha => "alpha",
            Self::Color => "color",
            Self::Origin => "origin",
            Self::Scale => "scale",
            Self::Angles => "angles",
        }
    }
}

/// One animation and its target on a drawn image.
#[derive(Debug, Clone, PartialEq)]
pub struct ImagePropertyAnimation {
    property: ImageProperty,
    curve: PropertyAnimation,
}

impl ImagePropertyAnimation {
    /// Pairs a curve with a property if every keyed component fits the target.
    pub fn new(property: ImageProperty, curve: PropertyAnimation) -> Option<Self> {
        let components = if property == ImageProperty::Alpha {
            1
        } else {
            3
        };
        if curve.channels.iter().any(|(index, _)| *index >= components) {
            return None;
        }
        Some(Self { property, curve })
    }

    pub(crate) fn from_json(
        property: ImageProperty,
        animation: &Value,
        base: &[f32],
        asset: &str,
    ) -> Option<Self> {
        let curve = PropertyAnimation::from_json(animation, base, asset, property.name())?;
        Some(Self { property, curve })
    }

    /// The property written by this binding.
    pub fn property(&self) -> ImageProperty {
        self.property
    }

    /// Applies keyed components to the current base, keeping unkeyed components.
    /// The origin in the layer state is centred, while its curve is in authored
    /// coordinates. Scale changes re-evaluate the same loader alignment.
    pub fn apply(&self, seconds: f64, anchor: [f32; 2], state: &mut ImageLayerState) {
        match self.property {
            ImageProperty::Alpha => {
                self.curve.overlay(seconds, &mut state.color[3..]);
                // At zero opacity even an opaque material leaves the scene untouched.
                state.visible &= state.color[3] != 0.0;
            }
            ImageProperty::Color => self.curve.overlay(seconds, &mut state.color[..3]),
            ImageProperty::Angles => self.curve.overlay(seconds, &mut state.angles),
            ImageProperty::Scale => {
                let before = state.scale;
                self.curve.overlay(seconds, &mut state.scale);
                for (axis, anchor) in anchor.into_iter().enumerate() {
                    let extent = anchor * state.size[axis];
                    let old_offset = extent * before[axis] * 0.5;
                    let new_offset = extent * state.scale[axis] * 0.5;
                    state.origin[axis] += new_offset - old_offset;
                }
            }
            ImageProperty::Origin => {
                let mut authored = state.origin;
                let mut offset = [0.0; 3];
                for (axis, anchor) in anchor.into_iter().enumerate() {
                    offset[axis] = anchor * state.size[axis] * state.scale[axis] * 0.5;
                    authored[axis] -= offset[axis];
                }
                self.curve.overlay(seconds, &mut authored);
                for (axis, _) in &self.curve.channels {
                    state.origin[*axis] = authored[*axis] + offset[*axis];
                    if let Some(pivot) = state.pivot.get_mut(*axis) {
                        *pivot = authored[*axis];
                    }
                }
            }
        }
    }
}

/// Authored animations and alignment of one image layer.
#[derive(Debug, Clone, PartialEq)]
pub struct ImagePropertyAnimations {
    pub asset: String,
    pub anchor: [f32; 2],
    pub properties: Vec<ImagePropertyAnimation>,
}

/// Timeline bindings for one image in a scene.
#[derive(Debug, Clone, PartialEq)]
pub struct ImageAnimations {
    /// Index into `Scene::images`.
    pub image: usize,
    /// Authored curves and alignment of this image.
    pub animations: ImagePropertyAnimations,
}

pub(crate) fn object_asset(object: &Value, fallback: &str) -> String {
    if let Some(name) = object
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
    {
        name.to_owned()
    } else if let Some(id) = object.get("id").and_then(Value::as_u64) {
        format!("object {id}")
    } else {
        fallback.to_owned()
    }
}

pub(crate) fn discard_script_animation(
    wrapper: &mut Map<String, Value>,
    asset: &str,
    property: &str,
) {
    if wrapper
        .get("script")
        .and_then(Value::as_str)
        .is_some_and(|script| !script.is_empty())
        && wrapper.remove("animation").is_some()
    {
        warn(
            asset,
            format!("{property}: script owns property; keyframe animation ignored"),
        );
    }
}

/// Reports wrappers that have no timeline consumer, independent of how many
/// times a loader resolves a value. A path buffer is shared across the traversal.
pub(crate) fn warn_unsupported(value: &Value, path: &mut String, asset: &str) -> bool {
    warn_unsupported_except(value, path, asset, &|_| false)
}

pub(crate) fn warn_unsupported_except(
    value: &Value,
    path: &mut String,
    asset: &str,
    skip: &impl Fn(&str) -> bool,
) -> bool {
    if skip(path) {
        return false;
    }
    if value.get("animation").is_some() && value.get("value").is_some() {
        warn_unsupported_path(asset, path);
        return true;
    }
    let prefix = path.len();
    let mut found = false;
    match value {
        Value::Object(fields) => {
            for (key, value) in fields {
                if prefix != 0 {
                    path.push('.');
                }
                path.push_str(key);
                found |= warn_unsupported_except(value, path, asset, skip);
                path.truncate(prefix);
            }
        }
        Value::Array(values) => {
            use std::fmt::Write;
            for (index, value) in values.iter().enumerate() {
                let _ = write!(path, "[{index}]");
                found |= warn_unsupported_except(value, path, asset, skip);
                path.truncate(prefix);
            }
        }
        _ => {}
    }
    found
}

pub(crate) fn warn_unsupported_path(asset: &str, path: &str) {
    warn(
        asset,
        format!("keyframe animation not supported for {path}; using value"),
    );
}

#[cfg(test)]
#[path = "property_animation_tests.rs"]
mod tests;
