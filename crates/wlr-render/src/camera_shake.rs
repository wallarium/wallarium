//! Explicit bounded port approximation, not an original Wallpaper Engine noise law.
//! Orthographic images can receive a scene-space shift after parallax, before cover and Bloom.
//! Local image effects/aux textures remain attached to their layer. No state, RNG,
//! integration step, output dimensions or layer depth participates in this function.
use std::{f64::consts::TAU, time::Duration};

use crate::RenderError;

#[derive(Debug, Clone, Copy)]
pub(crate) struct Shake {
    amplitude: f64,
    roughness: f64,
    speed: f64,
}

impl Shake {
    pub(crate) fn new(value: wlr_content::CameraShake) -> Result<Self, RenderError> {
        if !value.amplitude.is_finite()
            || !(0.0..=64.0).contains(&value.amplitude)
            || !value.roughness.is_finite()
            || !(0.0..=1.0).contains(&value.roughness)
            || !value.speed.is_finite()
            || !(0.0..=64.0).contains(&value.speed)
        {
            return Err(RenderError::Input(
                "camera shake outside amplitude/speed 0..64 or roughness 0..1".into(),
            ));
        }
        Ok(Self {
            amplitude: f64::from(value.amplitude),
            roughness: f64::from(value.roughness),
            speed: f64::from(value.speed),
        })
    }

    pub(crate) fn active(self) -> bool {
        self.amplitude != 0.0 && self.speed != 0.0
    }

    /// A continuous harmonic blend. Each axis is bounded by amplitude pixels.
    /// X fundamental is speed Hz; Y is 3/4 speed Hz. Roughness r mixes the
    /// fundamental with its third harmonic: (1-r)sin(p)+r sin(3p).
    /// Integer-second phase is evaluated by modular binary multiplication, so
    /// even the full Duration range retains its subsecond phase precision.
    pub(crate) fn delta(self, time: Duration) -> [f64; 2] {
        if !self.active() {
            return [0.0; 2];
        }
        [1.0, 0.75].map(|axis_rate| {
            let rate = self.speed * axis_rate;
            let mut whole = time.as_secs();
            let mut step = rate.rem_euclid(1.0);
            let mut cycles = 0.0;
            while whole != 0 {
                if whole & 1 != 0 {
                    cycles = (cycles + step).rem_euclid(1.0);
                }
                whole >>= 1;
                step = (step * 2.0).rem_euclid(1.0);
            }
            cycles = (cycles + f64::from(time.subsec_nanos()) * 1e-9 * rate).rem_euclid(1.0);
            let phase = TAU * cycles;
            self.amplitude
                * ((1.0 - self.roughness) * phase.sin() + self.roughness * (3.0 * phase).sin())
        })
    }
}

pub(super) fn translated(
    origin: [f32; 2],
    delta: [f64; 2],
    shake_fixed: bool,
) -> Result<[f32; 2], RenderError> {
    if shake_fixed || delta == [0.0; 2] {
        return Ok(origin);
    }
    let result = std::array::from_fn::<_, 2, _>(|axis| f64::from(origin[axis]) + delta[axis]);
    if result.iter().any(|v| !v.is_finite() || v.abs() > 1e8) {
        return Err(RenderError::Input(
            "camera shake translated origin outside finite scene range".into(),
        ));
    }
    Ok(result.map(|v| v as f32))
}
