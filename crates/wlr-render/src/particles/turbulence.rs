//! Explicit approximate birth-velocity profile using noise-rs, not WE noise parity.
use noise::{
    Vector3,
    permutationtable::{NoiseHasher, PermutationTable},
};
use std::time::Duration;
use wlr_content::ParticleTurbulentVelocity;

/// Lattice offsets of the three noise fields that make up the curl's vector
/// potential. One Perlin source sampled at three far-apart, mutually
/// incommensurate shifts gives three practically decorrelated scalar fields;
/// the first field is unshifted. Values are arbitrary within the 256 period.
pub(super) const CURL_SAMPLE_OFFSETS: [[f64; 3]; 3] = [
    [0., 0., 0.],
    [47.31, 181.97, 23.53],
    [139.83, 61.29, 211.07],
];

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
    kernel: Kernel,
}
impl Field {
    pub fn new(settings: ParticleTurbulentVelocity) -> Self {
        Self {
            settings,
            kernel: Kernel::new(),
        }
    }

    fn is_line(&self) -> bool {
        self.settings.scale == 0. || self.settings.phase == [0.; 2]
    }

    pub(super) fn curl(&self, p: [f64; 3]) -> [f64; 3] {
        self.kernel.curl(p)
    }

    pub fn velocity(
        &self,
        position: [f32; 3],
        born: Duration,
        phase: f32,
        speed: f32,
        perspective: bool,
    ) -> [f32; 3] {
        // Exact Duration seconds/nanoseconds survive late uptime. Each term is
        // reduced independently before adding it; Perlin's hash period is 256.
        let time = periodic_time(born, self.settings.time_scale);
        let p = std::array::from_fn(|i| {
            wrap256(
                periodic_product(f64::from(position[i]), 0.1)
                    + time
                    + periodic_product(f64::from(phase), [1., 0.7, 1.3][i]),
            )
        });
        let curl = if self.is_line() {
            [0.; 3]
        } else {
            self.curl(p)
        };
        self.direction(curl, perspective)
            .map(|v| (v * f64::from(speed)) as f32)
    }

    pub(super) fn direction(&self, curl: [f64; 3], perspective: bool) -> [f64; 3] {
        // Forward/right are flipped into the Y-mirrored simulation space like
        // authored velocities; the orthographic vertex stage mirrors it back
        // (decision `particles/ortho-center-mirror-once`), so smoke1 forward +Y rises from the chimney in 2275426628.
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
/// Shared prepared approximation; no construction or allocation per sample.
#[derive(Debug)]
pub(super) struct Kernel(PermutationTable);

#[cfg(test)]
thread_local! {
    pub(super) static PERLIN_SAMPLES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[derive(Debug)]
pub(super) struct PerlinSample {
    pub(super) value: f64,
    gradient: [f64; 3],
}

impl PerlinSample {
    #[inline]
    fn interpolate(self, high: Self, axis: usize, weight: f64, slope: f64) -> Self {
        // Match noise-rs's linear interpolation for both the value and the
        // two input gradients. The weight itself varies only on this axis.
        let linear = |low, high| high * weight + low * (1. - weight);
        let mut gradient = std::array::from_fn(|i| linear(self.gradient[i], high.gradient[i]));
        gradient[axis] += (high.value - self.value) * slope;
        Self {
            value: linear(self.value, high.value),
            gradient,
        }
    }
}

impl Kernel {
    pub fn new() -> Self {
        Self(PermutationTable::new(0))
    }

    /// Evaluates noise 0.9.0's 3D Perlin value and its gradient in one lattice pass.
    /// Saturation at either clamp limit uses a zero gradient, including at
    /// the boundary where the clamped derivative can be undefined.
    #[inline]
    pub(super) fn sample(&self, point: [f64; 3]) -> PerlinSample {
        const SCALE_FACTOR: f64 = 1.154_700_538_379_251_5;
        // The 12 gradients used by noise-rs, indexed by the low four hash bits.
        const GRADIENTS: [[f64; 3]; 16] = [
            [1., 1., 0.],
            [-1., 1., 0.],
            [1., -1., 0.],
            [-1., -1., 0.],
            [1., 0., 1.],
            [-1., 0., 1.],
            [1., 0., -1.],
            [-1., 0., -1.],
            [0., 1., 1.],
            [0., -1., 1.],
            [0., 1., -1.],
            [0., -1., -1.],
            [1., 1., 0.],
            [-1., 1., 0.],
            [0., -1., 1.],
            [0., -1., -1.],
        ];

        #[cfg(test)]
        PERLIN_SAMPLES.set(PERLIN_SAMPLES.get() + 1);

        let corner = Vector3::from(point).floor_to_isize().into_array();
        let distance: [f64; 3] = std::array::from_fn(|i| point[i] - corner[i] as f64);
        let [wx, wy, wz] = distance.map(|t| {
            let t = t.clamp(0., 1.);
            t * t * t * (t * (t * 6. - 15.) + 10.)
        });
        let [dx, dy, dz] = distance.map(|t| {
            let product = t * (t - 1.);
            30. * product * product
        });

        let at_corner = |offset: [isize; 3]| {
            let lattice: [isize; 3] = std::array::from_fn(|i| corner[i] + offset[i]);
            let gradient = GRADIENTS[self.0.hash(&lattice) & 0b1111];
            let [x, y, z] = std::array::from_fn(|i| distance[i] - offset[i] as f64);
            PerlinSample {
                value: x * gradient[0] + y * gradient[1] + z * gradient[2],
                gradient,
            }
        };

        // Match the scalar interpolation order in noise-rs: Z, then Y, then X.
        let along_z = |x, y| at_corner([x, y, 0]).interpolate(at_corner([x, y, 1]), 2, wz, dz);
        let along_y = |x| along_z(x, 0).interpolate(along_z(x, 1), 1, wy, dy);
        let sample = along_y(0).interpolate(along_y(1), 0, wx, dx);
        let value = sample.value * SCALE_FACTOR;
        PerlinSample {
            value: value.clamp(-1., 1.),
            gradient: if value.abs() >= 1. {
                [0.; 3]
            } else {
                sample.gradient.map(|v| v * SCALE_FACTOR)
            },
        }
    }

    pub(super) fn curl(&self, p: [f64; 3]) -> [f64; 3] {
        let [d0, d1, d2] = CURL_SAMPLE_OFFSETS.map(|offset| {
            let point = std::array::from_fn(|i| wrap256(p[i] + offset[i]));
            self.sample(point).gradient
        });
        // Preserve the field's sign from the earlier axis-major Jacobian.
        [d2[1] - d1[2], d0[2] - d2[0], d1[0] - d0[1]]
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
pub(super) fn periodic_product(a: f64, b: f64) -> f64 {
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

/// Exact scheduled birth plus a rational 1/120-second committed grid point.
pub(super) fn periodic_grid_time(born: Duration, step: u64, scale: f32) -> f64 {
    // Duration94 + rate7 + significand24 <=125 bits; a u64 grid index
    // contributes at most94 bits before the same significand multiplication.
    let numerator = born.as_nanos() * 120 + u128::from(step) * 1_000_000_000;
    periodic_scaled_rational(numerator, 120_000_000_000, scale)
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
