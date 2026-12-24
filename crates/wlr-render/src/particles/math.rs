//! Arithmetic of the laws: plain functions without branches, so that a loop over
//! a block of particles becomes SIMD code. They use nothing but exact IEEE
//! operations: any computer gets the same bits.
use std::f32::consts::{FRAC_2_PI, LOG2_E};

/// One value for each particle of a block.
pub(super) type Row<const N: usize> = [f32; N];
pub(super) type Row3<const N: usize> = [Row<N>; 3];

#[inline(always)]
pub(super) fn select(condition: bool, yes: f32, no: f32) -> f32 {
    if condition { yes } else { no }
}

#[inline(always)]
pub(super) fn column<const N: usize>(rows: &Row3<N>, at: usize) -> [f32; 3] {
    [rows[0][at], rows[1][at], rows[2][at]]
}

#[inline(always)]
pub(super) fn put<const N: usize>(rows: &mut Row3<N>, at: usize, value: [f32; 3]) {
    rows[0][at] = value[0];
    rows[1][at] = value[1];
    rows[2][at] = value[2];
}

#[inline(always)]
pub(super) fn dot(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

#[inline(always)]
pub(super) fn cross(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

/// The whole number at or below `value`, also as bits of which the lowest 22 are
/// right, and what is left. From 2^22 on nothing is taken for a fraction: both
/// are zero.
#[inline(always)]
pub(super) fn floor(value: f32) -> (f32, u32, f32) {
    const LARGE: f32 = 4_194_304.;
    // Adding this leaves no bits for a fraction, and the whole part in the lowest.
    const ROUND: f32 = 12_582_912.;
    let value = select(value.abs() < LARGE, value, 0.);
    let shifted = value + ROUND;
    let nearest = shifted - ROUND;
    let above = nearest > value;
    let whole = nearest - select(above, 1., 0.);
    (
        whole,
        shifted.to_bits().wrapping_sub(u32::from(above)),
        value - whole,
    )
}

/// Sine and cosine with an error below 2e-7, besides what the angle itself lacks.
#[inline(always)]
pub(super) fn sin_cos(angle: f32) -> (f32, f32) {
    // Quarter turns, then the rest within an eighth of a turn. Pi/2 is taken off
    // in three parts, so no digit of a small rest is lost.
    let (turns, whole, _) = floor(angle * FRAC_2_PI + 0.5);
    let rest = angle - turns * 1.570_312_5 - turns * 4.837_513e-4 - turns * 7.549_79e-8;
    let rest = select(rest.abs() < 1., rest, 0.);
    let square = rest * rest;
    let sin =
        rest + rest * square * (square * (square * -1.951_529_6e-4 + 8.332_161e-3) - 0.166_666_55);
    let cos =
        square * square * (square * (square * 2.443_315_7e-5 - 1.388_731_6e-3) + 0.041_666_646)
            - square * 0.5
            + 1.;
    let odd = whole & 1 != 0;
    let signed = |value: f32, turns: u32| f32::from_bits(value.to_bits() ^ ((turns & 2) << 30));
    (
        signed(select(odd, cos, sin), whole),
        signed(select(odd, sin, cos), whole.wrapping_add(1)),
    )
}

#[inline(always)]
pub(super) fn exp(power: f32) -> f32 {
    let power = select(power > -87., power, -87.);
    let power = select(power < 88., power, 88.);
    let (twos, whole, _) = floor(power * LOG2_E + 0.5);
    let rest = power - twos * 0.693_359_4 + twos * 2.121_944_4e-4;
    let series = ((((rest * 1.987_569_1e-4 + 1.398_2e-3) * rest + 8.333_452e-3) * rest
        + 0.041_665_796)
        * rest
        + 0.166_666_66)
        * rest
        + 0.5;
    (series * rest * rest + rest + 1.) * f32::from_bits(whole.wrapping_add(127) << 23)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn worst(from: f32, to: f32, of: impl Fn(f32) -> f32, exact: impl Fn(f64) -> f64) -> f64 {
        let steps = 40_000;
        (0..steps)
            .map(|step| from + (to - from) * step as f32 / steps as f32)
            .map(|x| (f64::from(of(x)) - exact(f64::from(x))).abs())
            .fold(0., f64::max)
    }

    #[test]
    fn sine_cosine_and_exponent_are_close_to_the_exact_ones() {
        for reach in [4., 300.] {
            assert!(worst(-reach, reach, |x| sin_cos(x).0, f64::sin) < 2e-7);
            assert!(worst(-reach, reach, |x| sin_cos(x).1, f64::cos) < 2e-7);
        }
        assert!(worst(-20., 0., exp, f64::exp) < 2e-7);
        assert!(worst(-80., 80., |x| exp(x) * exp(-x), |_| 1.) < 2e-6);
        assert_eq!(exp(0.), 1.);
        assert_eq!(sin_cos(0.), (0., 1.));
        for far in [1e9, -1e30, f32::MAX] {
            let (sin, cos) = sin_cos(far);
            assert!(sin.abs() <= 1. && cos.abs() <= 1.);
        }
    }

    #[test]
    fn floor_goes_towards_minus_infinity_and_gives_the_whole_part_as_bits() {
        for value in [-300., -2., -1.5, -0.25, 0., 0.25, 1., 1.75, 4_194_303.5] {
            let (whole, bits, rest) = floor(value);
            assert_eq!(whole, value.floor());
            assert_eq!(rest, value - value.floor());
            assert_eq!(bits & 255, (value.floor() as i32 as u32) & 255);
        }
        assert_eq!(floor(1e9).2, 0.);
    }
}
