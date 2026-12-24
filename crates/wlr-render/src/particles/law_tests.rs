use super::*;
use crate::particles::{cells::Block, tests::system};
use wlr_content::ParticleTurbulence;

const SECOND: u64 = 1_000_000_000;
/// The first moment at which one step is behind.
const FIRST: u64 = 8_333_334;

fn near(actual: [f32; 3], expected: [f32; 3], tolerance: f32) {
    for (a, e) in actual.into_iter().zip(expected) {
        assert!((a - e).abs() <= tolerance, "{actual:?} != {expected:?}");
    }
}

/// The vortex of 1427088854 at its loudest, already in simulation axes.
const VORTEX: Vortex = Vortex {
    center: [0.; 3],
    axis: [0., 0., 1.],
    infinite_axis: false,
    distance: [500., 650.],
    speed: [-7500., 0.],
};

#[test]
fn a_vortex_blends_its_speed_between_both_distances() {
    let push = |position| VORTEX.push(position);
    // Simulation Y points down: a particle on the right moves up the screen.
    near(push([100., 0., 0.]), [0., -7500., 0.], 1e-3);
    // A particle above the centre moves to the left.
    near(push([0., -100., 0.]), [-7500., 0., 0.], 1e-3);
    near(push([575., 0., 0.]), [0., -3750., 0.], 1e-3);
    assert_eq!(push([700., 0., 0.]), [0.; 3]);
    assert_eq!(push([0.; 3]), [0.; 3]);
}

#[test]
fn an_infinite_axis_measures_the_distance_from_the_axis() {
    let far_along_axis = [100., 0., 2000.];
    assert_eq!(VORTEX.push(far_along_axis), [0.; 3]);
    let cylinder = Vortex {
        infinite_axis: true,
        ..VORTEX
    };
    near(cylinder.push(far_along_axis), [0., -7500., 0.], 1e-3);
}

#[test]
fn an_attraction_fades_to_its_radius_and_does_not_act_at_its_very_centre() {
    let pull = Attraction {
        center: [3., 4., 0.],
        radius: 10.,
        scale: 5.,
    };
    let push = |position| pull.push(position);
    // Halfway to the edge half of the strength is left, along (3, 4) / 5.
    near(push([0.; 3]), [1.5, 2., 0.], 1e-5);
    // Close by, and close to the edge.
    near(push([4., 4., 0.]), [-4.5, 0., 0.], 1e-5);
    near(push([12., 4., 0.]), [-0.5, 0., 0.], 1e-5);
    assert_eq!(push([3., 4., 0.]), [0.; 3]);
    assert_eq!(push([13., 4., 0.]), [0.; 3]);
    let away = Attraction { scale: -5., ..pull };
    near(away.push([0.; 3]), [-1.5, -2., 0.], 1e-5);
}

/// The curl in f64 from the values of noise-rs at the ends of short steps.
#[test]
fn the_noise_field_is_the_curl_of_three_fields_of_noise_rs() {
    use noise::{NoiseFn as _, Perlin};
    let perlin = Perlin::new(0);
    let shifts = [
        [0., 0., 0.],
        [47.31, 181.97, 23.53],
        [139.83, 61.29, 211.07],
    ];
    let potential = |field: usize, point: [f64; 3]| -> f64 {
        let at: [f64; 3] = std::array::from_fn(|i| point[i] + shifts[field][i]);
        perlin.get(at)
    };
    let slope = |field: usize, axis: usize, point: [f64; 3]| {
        let step = 1e-4;
        let (mut low, mut high) = (point, point);
        low[axis] -= step;
        high[axis] += step;
        (potential(field, high) - potential(field, low)) / (2. * step)
    };
    let noise = Noise::new();
    let mut state = 0x4d59_5df4_d0f3_3173_u64;
    let mut coordinate = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state >> 40) as f32 / (1 << 24) as f32 * 80. - 40.
    };
    let mut compared = 0;
    for _ in 0..4000 {
        let point: [f32; 3] = std::array::from_fn(|_| coordinate());
        let exact = point.map(f64::from);
        // Where noise-rs cuts the value off, the difference has no meaning.
        if (0..3).any(|field| potential(field, exact).abs() > 0.99) {
            continue;
        }
        let curl = [
            slope(2, 1, exact) - slope(1, 2, exact),
            slope(0, 2, exact) - slope(2, 0, exact),
            slope(1, 0, exact) - slope(0, 1, exact),
        ];
        // noise-rs scales the value by 2/sqrt(3); only the direction is used.
        let scale = 1.154_700_538_379_251_5;
        for (actual, expected) in noise.curl(point).into_iter().zip(curl) {
            let off = f64::from(actual) * scale - expected;
            assert!(off.abs() < 2e-4, "{point:?}: off by {off}");
        }
        compared += 1;
    }
    assert!(compared > 3900);
}

#[test]
fn a_field_too_far_out_to_have_fractions_stays_finite() {
    let noise = Noise::new();
    for far in [8_388_608., 1e12, -1e30, f32::MAX] {
        let curl = noise.curl([far, 0.25, 0.5]);
        assert!(curl.iter().all(|v| v.is_finite()), "{far}: {curl:?}");
    }
}

#[test]
fn a_span_agrees_with_the_exact_integrals_at_any_drag() {
    for drag in [0., 1e-6, 0.01, 0.3, 1., 4., 59.9, 60.1, 500., -0.5, -8.] {
        for time in [1e-9, 1e-4, 1. / 120., 0.1, 1., 5.] {
            let span = Span::new(drag, time);
            let (d, t) = (f64::from(drag), f64::from(time));
            let z = d * t;
            let (keep, first, second) = if z.abs() < 1e-3 {
                (
                    (-z).exp(),
                    t * (1. - z / 2. + z * z / 6.),
                    t * t * (0.5 - z / 6. + z * z / 24.),
                )
            } else {
                let first = -(-z).exp_m1() / d;
                ((-z).exp(), first, (t - first) / d)
            };
            for (actual, exact) in [
                (span.keep, keep),
                (span.first, first),
                (span.second, second),
            ] {
                let off = (f64::from(actual) - exact).abs();
                assert!(
                    off <= exact.abs() * 4e-6 + 1e-20,
                    "drag {drag}, {time} s: {} is not {exact}",
                    actual
                );
            }
        }
    }
}

fn block(system: &ParticleSystem) -> Block<1> {
    let mut simulation = crate::particles::Simulation::new(system, 1).unwrap();
    simulation.reset();
    Block::alone(&simulation.birth(crate::particles::Lifespan {
        birth: 1,
        born: std::time::Duration::ZERO,
        dies: std::time::Duration::from_secs(2),
    }))
}

fn resting() -> ParticleSystem {
    let mut system = system();
    system.velocity_min = [0.; 3];
    system.velocity_max = [0.; 3];
    system.speed = 2.;
    // Only a trail reads the velocity.
    system.trail = Some(wlr_content::ParticleTrail {
        length: 0.,
        min_length: 0.,
        max_length: 1.,
    });
    system
}

/// A push of one unit per step along X, even all around.
fn pull() -> Attraction {
    Attraction {
        center: [100., 0., 0.],
        radius: 1e9,
        scale: 120.,
    }
}

#[test]
fn a_force_authored_before_the_movement_moves_a_step_earlier() {
    let system = resting();
    let law = Law::new(&system);
    let after = Forces {
        after: vec![pull()],
        ..Forces::default()
    };
    let before = Forces {
        before: vec![pull()],
        ..Forces::default()
    };
    let shown = |forces: &Forces, age: u64| {
        let poses = block(&system).at(&law, Some(forces), [age]);
        (poses.position[0][0], poses.velocity[0][0])
    };
    // At the first step.
    near([shown(&after, FIRST).0, 0., 0.], [0.; 3], 1e-6);
    near([shown(&before, FIRST).0, 0., 0.], [2. / 120., 0., 0.], 1e-6);
    // Both have the velocity of one kick, times the speed.
    for forces in [&after, &before] {
        assert!((shown(forces, FIRST).1 - 2.).abs() < 1e-5);
    }
    // Within the first step, and later.
    let (still, moving) = (shown(&after, 4_000_000), shown(&before, 4_000_000));
    assert_eq!(still, (0., 0.));
    assert!(moving.0 > 0. && moving.1 > 0.);
    assert!(shown(&before, 40_000_000).0 > shown(&after, 40_000_000).0);
}

#[test]
fn a_force_acts_where_the_swing_takes_the_particle() {
    let mut system = resting();
    system.speed = 1.;
    system.oscillation_frequency = [120. * std::f32::consts::PI; 2];
    system.oscillation_scale = [-12.; 2];
    // The upper end is extended by a turn, so this is a phase of zero.
    system.oscillation_phase = [std::f32::consts::TAU, 0.];
    system.oscillation_mask = [1., 0., 0.];
    let law = Law::new(&system);
    let near_end = Forces {
        before: vec![Attraction {
            center: [25., 0., 0.],
            radius: 5.,
            // One unit from the centre a fifth of it is gone.
            scale: 150.,
        }],
        ..Forces::default()
    };
    // Seen at 0 at birth and at 24 after a step: only the start of the second
    // step is within reach. Halfway through it the swing itself takes back half.
    let poses = block(&system).at(&law, Some(&near_end), [12_500_000]);
    let free = block(&system).at(&law, Some(&Forces::default()), [12_500_000]);
    let gained = poses.velocity[0][0] - free.velocity[0][0];
    assert!((gained - 0.5).abs() < 1e-3, "{gained}");
    assert!(poses.position[0][0] > free.position[0][0]);
}

fn noisy() -> ParticleSystem {
    let mut system = system();
    system.linear_drag = 0.5;
    system.turbulence = Some(ParticleTurbulence {
        speed: [10., 20.],
        phase: [0.1, 0.8],
        scale: 0.5,
        time_scale: 0.1,
        mask: [1.; 3],
        audio: None,
    });
    system
}

/// The moments of the frames do not change the path, bit for bit, and neither
/// does a look back.
#[test]
fn the_path_does_not_depend_on_when_it_was_looked_at() {
    let system = noisy();
    let mut watched = crate::particles::Simulation::new(&system, 1).unwrap();
    let millis = std::time::Duration::from_millis;
    for time in [101, 108, 109, 117, 131, 433, 601, 1099] {
        watched.snapshot(millis(time)).unwrap();
    }
    let shown = watched.snapshot(millis(1100)).unwrap();
    let mut direct = crate::particles::Simulation::new(&system, 1).unwrap();
    assert_eq!(shown, direct.snapshot(millis(1100)).unwrap());
    watched.snapshot(millis(300)).unwrap();
    assert_eq!(shown, watched.snapshot(millis(1100)).unwrap());
}

/// Where no operator acts for a while, steps are one leap of the same law.
#[test]
fn a_leap_without_forces_lands_where_the_formula_does() {
    let mut system = system();
    system.linear_drag = 0.7;
    system.gravity = [3., -50., 2.];
    let law = Law::new(&system);
    let silent = Forces::default();
    for age in [1, FIRST, SECOND / 3, SECOND, 2 * SECOND - 1] {
        let ages = [age];
        let leapt = column(&block(&system).at(&law, Some(&silent), ages).position, 0);
        let free = column(&block(&system).at(&law, None, ages).position, 0);
        near(leapt, free, 2e-5);
    }
}
