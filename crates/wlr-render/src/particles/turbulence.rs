//! `turbulentvelocityrandom` and the time of the noise fields: an approximation
//! by the noise of `noise`, not Wallpaper Engine's own.
use super::noise::Noise;
use std::time::Duration;
use wlr_content::ParticleTurbulentVelocity;

/// Reduces a coordinate with the same rounding and signed zero as `rem_euclid(256.)`.
///
/// For magnitudes below 256 the absolute remainder is the magnitude itself,
/// including subnormals. Below 512 at most one period needs subtracting. For
/// larger finite magnitudes, scaling by 1/256 is exact and rescaling the
/// floored quotient by 256 is exact and cannot overflow. In both subtraction
/// cases, the magnitude and the multiple differ by less than a factor of two,
/// so their difference is exact by Sterbenz's lemma.
///
/// Restoring the input sign preserves negative zero. Adding 256 to a strictly
/// negative remainder rounds the same way as `rem_euclid`, including rounding
/// up to 256 for tiny negative inputs. NaNs propagate and infinities yield NaN
/// when the multiple is subtracted.
#[inline]
pub(super) fn wrap256(x: f64) -> f64 {
    const PERIOD: f64 = 256.;

    let magnitude = x.abs();
    let remainder = if magnitude < PERIOD {
        magnitude
    } else if magnitude < 2. * PERIOD {
        magnitude - PERIOD
    } else {
        let quotient = (magnitude * (1. / PERIOD)).floor();
        magnitude - quotient * PERIOD
    };
    let remainder = remainder.copysign(x);
    if remainder < 0. {
        remainder + PERIOD
    } else {
        remainder
    }
}

#[derive(Debug)]
pub(super) struct Field {
    pub settings: ParticleTurbulentVelocity,
}
impl Field {
    pub fn new(settings: ParticleTurbulentVelocity) -> Self {
        Self { settings }
    }

    fn is_line(&self) -> bool {
        self.settings.scale == 0. || self.settings.phase == [0.; 2]
    }

    pub fn velocity(
        &self,
        noise: &Noise,
        position: [f32; 3],
        born: Duration,
        phase: f32,
        speed: f32,
        perspective: bool,
    ) -> [f32; 3] {
        // Exact Duration seconds/nanoseconds survive late uptime. Each term is
        // reduced independently before adding it; Perlin's hash period is 256.
        let time = periodic_time(born, self.settings.time_scale);
        let p: [f64; 3] = std::array::from_fn(|i| {
            wrap256(
                periodic_product(f64::from(position[i]), 0.1)
                    + time
                    + periodic_product(f64::from(phase), [1., 0.7, 1.3][i]),
            )
        });
        let curl = if self.is_line() {
            [0.; 3]
        } else {
            noise.curl(p.map(|p| p as f32)).map(f64::from)
        };
        self.direction(curl, perspective)
            .map(|v| (v * f64::from(speed)) as f32)
    }

    pub(super) fn direction(&self, curl: [f64; 3], perspective: bool) -> [f64; 3] {
        // Forward/right are flipped into the Y-mirrored simulation space like
        // authored velocities; the vertex stage mirrors it back
        // (decision `particles/center-mirror-both-cameras`), so smoke1 forward +Y rises from the chimney in 2275426628.
        let flip = |v: [f32; 3]| [f64::from(v[0]), -f64::from(v[1]), f64::from(v[2])];
        let forward = normalized(flip(self.settings.forward), [0., -1., 0.]);
        let right = normalized(flip(self.settings.right), [0., 0., 1.]);
        let mut result = if self.is_line() {
            forward
        } else {
            normalized(curl, forward)
        };
        let limit = f64::from(self.settings.scale) * std::f64::consts::FRAC_PI_2;
        let cosine = dot(result, forward).clamp(-1., 1.);
        if !self.is_line() && cosine.acos() > limit {
            // Construct the cone boundary directly. Antiparallel input chooses a
            // deterministic perpendicular, rather than leaking outside the cone.
            let tangent = std::array::from_fn(|i| result[i] - forward[i] * cosine);
            let basis = if forward[0].abs() < 0.9 {
                [1., 0., 0.]
            } else {
                [0., 1., 0.]
            };
            let tangent = normalized(tangent, normalized(cross(forward, basis), right));
            result = std::array::from_fn(|i| forward[i] * limit.cos() + tangent[i] * limit.sin());
        }
        result = rotate(result, right, -f64::from(self.settings.offset));
        if !perspective {
            result[2] = 0.;
            let projected_forward = [forward[0], forward[1], 0.];
            result = normalized(result, normalized(projected_forward, [0., -1., 0.]));
        }
        result
    }
}
fn dot(a: [f64; 3], b: [f64; 3]) -> f64 {
    (0..3).map(|i| a[i] * b[i]).sum()
}
fn cross(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}
fn normalized(v: [f64; 3], fallback: [f64; 3]) -> [f64; 3] {
    let length = dot(v, v).sqrt();
    if length < 0.0001 || !length.is_finite() {
        fallback
    } else {
        v.map(|x| x / length)
    }
}
fn rotate(v: [f64; 3], axis: [f64; 3], angle: f64) -> [f64; 3] {
    let (sin, cos) = angle.sin_cos();
    let perpendicular = cross(axis, v);
    let along = dot(axis, v) * (1. - cos);
    std::array::from_fn(|i| v[i] * cos + perpendicular[i] * sin + axis[i] * along)
}

// Product modulo the 256-cell period, computed before any large float product.
// Two f64 significands occupy at most 106 bits, so their product fits u128.
fn periodic_product(a: f64, b: f64) -> f64 {
    fn parts(v: f64) -> (u128, i32) {
        let bits = v.to_bits();
        let exponent = ((bits >> 52) & 2047) as i32;
        let fraction = bits & ((1u64 << 52) - 1);
        if exponent == 0 {
            (u128::from(fraction), -1074)
        } else {
            (u128::from(fraction | (1u64 << 52)), exponent - 1023 - 52)
        }
    }
    let (a_significand, a_exponent) = parts(a);
    let (b_significand, b_exponent) = parts(b);
    let product = a_significand * b_significand;
    let exponent = a_exponent + b_exponent;
    let residue = if exponent >= 8 {
        0.
    } else if exponent >= 0 {
        ((product << exponent) & 255) as f64
    } else {
        let bits = 8 - exponent;
        let reduced = if bits >= 128 {
            product
        } else {
            product & ((1u128 << bits) - 1)
        };
        let value = reduced as f64;
        if exponent < -1022 {
            (value * 2f64.powi(-1022)) * 2f64.powi(exponent + 1022)
        } else {
            value * 2f64.powi(exponent)
        }
    };
    wrap256(if a.is_sign_negative() != b.is_sign_negative() {
        -residue
    } else {
        residue
    })
}

pub(super) fn periodic_time(time: Duration, scale: f32) -> f64 {
    periodic_scaled_rational(time.as_nanos(), 1_000_000_000, scale)
}

fn periodic_scaled_rational(numerator: u128, denominator: u128, scale: f32) -> f64 {
    let bits = scale.to_bits();
    let biased = ((bits >> 23) & 255) as i32;
    let fraction = bits & ((1u32 << 23) - 1);
    let (significand, exponent) = if biased == 0 {
        (fraction, -149)
    } else {
        (fraction | (1u32 << 23), biased - 127 - 23)
    };
    let product = numerator * u128::from(significand);
    let residue = if exponent >= 0 {
        let modulus = 256 * denominator;
        let mut reduced = product % modulus;
        for _ in 0..exponent {
            reduced = (reduced * 2) % modulus;
        }
        reduced as f64 / denominator as f64
    } else {
        let whole = product / denominator;
        let fraction = product % denominator;
        let bits = 8 - exponent;
        let reduced = if bits >= 128 {
            whole
        } else {
            whole & ((1u128 << bits) - 1)
        };
        (reduced as f64 + fraction as f64 / denominator as f64) * 2f64.powi(exponent)
    };
    wrap256(if scale.is_sign_negative() {
        -residue
    } else {
        residue
    })
}
