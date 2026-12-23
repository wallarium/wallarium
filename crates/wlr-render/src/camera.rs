//! Owned CPU state for sampled orthographic image/text parallax.
//!
//! Positive authored delay is a rate `k`. The analytic one-pole weight is
//! `-expm1(-k * active_dt)`, intentionally replacing the finite-step Euler mix in
//! Almamu a0ddce586e9ff12e9d31ca6b103f6036cc1b68fe, CScene.cpp:309–320.
//! Delay zero reaches the target on a positive interval; a zero interval never
//! advances. This is an explicit compatibility policy, not a claim about the
//! undocumented original Wallpaper Engine smoothing formula. No shake is modeled.
//!
//! The caller owns input identity/admission, the active clock, layer base origins
//! and the final transaction: propose a state with [`CameraState::advanced`],
//! validate every layer offset/base-origin addition, then install the proposed
//! state and CPU render parameters together. Rendering never advances this state.

use std::{fmt, time::Duration};

const MAX_PARAMETER: f64 = 64.0;
const MAX_DEPTH: f64 = 64.0;
const MAX_SCENE_WIDTH: u32 = 16_384;

/// An invalid camera value. Failure never commits a proposed camera state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CameraError {
    /// Amount must be finite and in 0..=64.
    Amount,
    /// Authored delay/rate must be finite and in 0..=64.
    Delay,
    /// Mouse influence must be finite and in -64..=64.
    Influence,
    /// A normalized point must have two finite components in 0..=1.
    Point,
    /// The actual fill transform must be finite and at least one, except for
    /// the immediate f32 predecessor of one allowed by the fill-rounding policy.
    Cover,
    /// Each layer depth must be finite and in -64..=64.
    Depth,
    /// Orthographic scene width must be in 1..=16384.
    SceneWidth,
    /// A calculated displacement or checked f32 upload is not finite.
    Offset,
}

impl fmt::Display for CameraError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Amount => "camera amount outside finite 0..=64",
            Self::Delay => "camera delay/rate outside finite 0..=64",
            Self::Influence => "camera mouse influence outside finite -64..=64",
            Self::Point => "camera point outside finite normalized 0..=1",
            Self::Cover => "camera fill cover outside finite fill-rounding policy",
            Self::Depth => "camera layer depth outside finite -64..=64",
            Self::SceneWidth => "camera scene width outside 1..=16384",
            Self::Offset => "camera offset is not a finite upload value",
        })
    }
}

impl std::error::Error for CameraError {}

/// Immutable, validated scalar policy; copies contain only three numbers.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CameraConfig {
    amount: f64,
    delay: f64,
    influence: f64,
}

impl CameraConfig {
    /// Validates finite amount/rate in 0..=64 and signed influence in -64..=64.
    ///
    /// # Errors
    /// Returns the invalid field without altering any existing camera state.
    pub fn new(amount: f64, delay: f64, influence: f64) -> Result<Self, CameraError> {
        for (value, error) in [(amount, CameraError::Amount), (delay, CameraError::Delay)] {
            if !value.is_finite() || !(0.0..=MAX_PARAMETER).contains(&value) {
                return Err(error);
            }
        }
        if !influence.is_finite() || influence.abs() > MAX_PARAMETER {
            return Err(CameraError::Influence);
        }
        Ok(Self {
            amount,
            delay,
            influence,
        })
    }
}

/// Validated scene UV, top-left/Y-down. Its value is independent of DPR.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SceneUv([f64; 2]);

impl SceneUv {
    /// Accepts an explicit normalized scene-space point without clamping it.
    ///
    /// # Errors
    /// Rejects nonfinite or out-of-bounds components.
    pub fn new(value: [f64; 2]) -> Result<Self, CameraError> {
        if value
            .iter()
            .any(|component| !component.is_finite() || !(0.0..=1.0).contains(component))
        {
            return Err(CameraError::Point);
        }
        Ok(Self(value))
    }

    /// Maps a normalized logical surface point through the renderer's actual fill.
    ///
    /// Supply the existing cover transform, not a recomputed/rounded aspect ratio.
    /// This does not scale by DPR, rotate output axes or perform the Y-up conversion.
    /// Only the immediate f32 predecessor of one normalizes to one. Values at or
    /// above one stay unchanged; smaller values reject without broad clamping.
    ///
    /// # Errors
    /// Rejects invalid surface coordinates, nonfinite/non-fill cover and invalid
    /// resulting scene coordinates. Outside input is never clamped into a hover.
    fn from_surface_uv(value: [f64; 2], cover: [f32; 2]) -> Result<Self, CameraError> {
        let surface = Self::new(value)?;
        let cover = cover.map(|component| {
            if component.to_bits() == 0x3f7f_ffff {
                1.0
            } else {
                component
            }
        });
        if cover
            .iter()
            .any(|component| !component.is_finite() || *component < 1.0)
        {
            return Err(CameraError::Cover);
        }
        Self::new(std::array::from_fn(|axis| {
            0.5 + (surface.0[axis] - 0.5) / f64::from(cover[axis])
        }))
    }

    /// Returns the normalized top-left/Y-down point for numeric evidence.
    pub fn components(self) -> [f64; 2] {
        self.0
    }
}

/// Maps logical normalized surface UV through the renderer's actual fill cover.
///
/// Coordinates remain top-left/Y-down without DPR or output rotation. Cover at
/// or above one stays exact; only f32 bits0x3f7fffff normalize to one. Input
/// outside the surface or smaller cover never broadly clamps into a valid sample.
///
/// # Errors
/// Rejects invalid coordinates, nonfinite/non-fill cover and invalid mapped UV.
pub fn map_surface_uv(value: [f64; 2], cover: [f32; 2]) -> Result<SceneUv, CameraError> {
    SceneUv::from_surface_uv(value, cover)
}

/// Committed or proposed camera parallax, in scene X-right/Y-up axes.
///
/// A layer moves by `depth * (amount * (pivot - scene centre) + pointer part)`:
/// the camera looks at the scene centre, so an off-centre layer is displaced
/// even while the pointer rests (decision `scene/parallax-layer-position`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CameraOffset {
    /// Pointer part, normalized to the scene width.
    pointer: [f64; 2],
    amount: f64,
}

impl CameraOffset {
    /// Returns the unscaled normalized pointer displacement, retaining f64 precision.
    pub fn components(self) -> [f64; 2] {
        self.pointer
    }

    /// Produces the checked f32 translation to add to a layer's base origin.
    ///
    /// `from_centre` is the layer's pivot relative to the scene centre, Y up.
    /// Scene width scales both pointer axes. Zero depth disables that axis; amount is
    /// never added to depth. The translation stays in scene axes even when the
    /// layer is rotated. The caller must also check addition to its base origin
    /// and all other layers before committing the proposed state/parameters.
    /// A finite upload can exceed the renderer's 1e8 coordinate budget; that
    /// integration budget is not imposed by this independent CPU filter.
    ///
    /// # Errors
    /// Rejects invalid width/depth or nonfinite calculated/upload values.
    pub fn origin_delta(
        self,
        scene_width: u32,
        from_centre: [f32; 2],
        depth: [f32; 2],
    ) -> Result<[f32; 2], CameraError> {
        if !(1..=MAX_SCENE_WIDTH).contains(&scene_width) {
            return Err(CameraError::SceneWidth);
        }
        if depth
            .iter()
            .any(|component| !component.is_finite() || f64::from(*component).abs() > MAX_DEPTH)
        {
            return Err(CameraError::Depth);
        }
        let calculated: [f64; 2] = std::array::from_fn(|axis| {
            f64::from(depth[axis])
                * (f64::from(scene_width) * self.pointer[axis]
                    + self.amount * f64::from(from_centre[axis]))
        });
        if calculated.iter().any(|component| !component.is_finite()) {
            return Err(CameraError::Offset);
        }
        let upload = calculated.map(|component| component as f32);
        if upload.iter().any(|component| !component.is_finite()) {
            return Err(CameraError::Offset);
        }
        Ok(upload)
    }
}

/// One owned filter per scene instance, independent of GPU and OS input handles.
///
/// It is deliberately not Clone/Copy. A proposed advance constructs a small owned
/// replacement so the consumer can validate all per-layer changes atomically.
#[derive(Debug, PartialEq)]
pub struct CameraState {
    config: CameraConfig,
    displacement: [f64; 2],
    /// The same filter over the unscaled pointer (`uv − ½`, X right, Y up):
    /// the source of `g_ParallaxPosition`, independent of amount/influence.
    pointer: [f64; 2],
    previous: Option<Duration>,
}

impl CameraState {
    /// Starts neutral and unanchored; the first advance only anchors active time.
    pub fn new(config: CameraConfig) -> Self {
        Self {
            config,
            displacement: [0.0; 2],
            pointer: [0.0; 2],
            previous: None,
        }
    }

    pub(crate) fn config(&self) -> CameraConfig {
        self.config
    }

    /// Smoothed pointer for `g_ParallaxPosition`: scene UV with X right and
    /// Y up, `(0.5, 0.5)` when neutral. Follows the camera's delay law.
    pub fn parallax_position(&self) -> [f32; 2] {
        self.pointer.map(|component| (0.5 + component) as f32)
    }

    /// Returns the displacement without advancing time or modifying state.
    pub fn offset(&self) -> CameraOffset {
        CameraOffset {
            pointer: self.displacement,
            amount: self.config.amount,
        }
    }

    /// Proposes a sampled-input advance without changing this committed state.
    ///
    /// The current held sample applies over the explicit active-time interval.
    /// None means a neutral target, not a global cursor observation. Positive
    /// delay uses the analytic rate law; delay zero is immediate only for a
    /// positive interval. Same timestamps are idempotent. A backwards timestamp
    /// starts a neutral epoch anchored at that timestamp, without catch-up.
    ///
    /// Validate every layer's `candidate.offset().origin_delta(...)` and base
    /// origin sum before replacing this state with the returned candidate.
    ///
    /// # Errors
    /// Returns Offset if calculated state is nonfinite. This state stays intact
    /// on every success or failure until its owner explicitly installs a candidate.
    pub fn advanced(
        &self,
        active_time: Duration,
        sample: Option<SceneUv>,
    ) -> Result<Self, CameraError> {
        let mut displacement = self.displacement;
        let mut pointer = self.pointer;
        match self.previous {
            Some(previous) if active_time > previous => {
                let elapsed = (active_time - previous).as_secs_f64();
                let point = sample.map_or([0.5; 2], SceneUv::components);
                let centred = [point[0] - 0.5, 0.5 - point[1]];
                let target =
                    centred.map(|component| component * self.config.amount * self.config.influence);
                let weight = if self.config.delay == 0.0 {
                    1.0
                } else {
                    -(-self.config.delay * elapsed).exp_m1()
                };
                displacement = std::array::from_fn(|axis| {
                    displacement[axis] + (target[axis] - displacement[axis]) * weight
                });
                pointer = std::array::from_fn(|axis| {
                    pointer[axis] + (centred[axis] - pointer[axis]) * weight
                });
            }
            Some(previous) if active_time < previous => {
                displacement = [0.0; 2];
                pointer = [0.0; 2];
            }
            None | Some(_) => (),
        }
        if displacement
            .iter()
            .chain(&pointer)
            .any(|component| !component.is_finite())
        {
            return Err(CameraError::Offset);
        }
        Ok(Self {
            config: self.config,
            displacement,
            pointer,
            previous: Some(active_time),
        })
    }

    /// Reanchors after pause/known long-gap discontinuity, retaining displacement.
    ///
    /// The caller supplies active time, never a wall-clock catch-up interval.
    /// Resize need not call this: simply retain this instance and invalidate its
    /// input sample in the host. Use reset, not reanchor, for an intentional seek.
    pub fn reanchor(&mut self, active_time: Duration) {
        self.previous = Some(active_time);
    }

    /// Resets a seek/new epoch to neutral and anchors its active time.
    pub fn reset(&mut self, active_time: Duration) {
        self.displacement = [0.0; 2];
        self.pointer = [0.0; 2];
        self.previous = Some(active_time);
    }
}

#[cfg(test)]
#[path = "camera_tests.rs"]
mod tests;
