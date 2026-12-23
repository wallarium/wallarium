use super::*;
use noise::{NoiseFn as _, Perlin};
use wlr_content::ParticleTurbulentVelocity;

fn perlin_points(count: usize) -> impl Iterator<Item = [f64; 3]> {
    let mut state = 0x4d59_5df4_d0f3_3173_u64;
    (0..count).map(move |_| {
        std::array::from_fn(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 12) as f64 * (256. / (1_u64 << 52) as f64)
        })
    })
}

#[test]
fn analytic_noise_value_matches_noise_rs_perlin() {
    let kernel = turbulence::Kernel::new();
    let perlin = Perlin::new(0);
    let assert_value = |point| {
        let expected = perlin.get(point);
        let actual = kernel.sample(point).value;
        assert!(
            (actual - expected).abs() <= 1e-12,
            "Perlin value at {point:?}: {actual} != {expected}"
        );
    };

    for point in perlin_points(10_000) {
        assert_value(point);
    }
    for axis in 0..3 {
        for boundary in 0..=256 {
            for delta in [-1e-9, 0., 1e-9] {
                let mut point = [0.25, 5.5, 7.75];
                point[axis] = f64::from(boundary) + delta;
                assert_value(point);
            }
        }
    }
}

fn perlin_vector(perlin: &Perlin, point: [f64; 3]) -> [f64; 3] {
    turbulence::CURL_SAMPLE_OFFSETS.map(|offset| {
        let shifted: [f64; 3] = std::array::from_fn(|i| turbulence::wrap256(point[i] + offset[i]));
        perlin.get(shifted)
    })
}

fn central_difference_curl(perlin: &Perlin, point: [f64; 3]) -> [f64; 3] {
    const EPSILON: f64 = 1e-4;
    let derivative: [[f64; 3]; 3] = std::array::from_fn(|axis| {
        let mut low = point;
        let mut high = point;
        low[axis] -= EPSILON;
        high[axis] += EPSILON;
        let low = perlin_vector(perlin, low);
        let high = perlin_vector(perlin, high);
        std::array::from_fn(|i| (high[i] - low[i]) / (2. * EPSILON))
    });
    [
        derivative[1][2] - derivative[2][1],
        derivative[2][0] - derivative[0][2],
        derivative[0][1] - derivative[1][0],
    ]
}

#[test]
fn analytic_curl_matches_central_difference_reference() {
    let kernel = turbulence::Kernel::new();
    let perlin = Perlin::new(0);
    let length = |v: [f64; 3]| v.into_iter().map(|x| x * x).sum::<f64>().sqrt();
    let points = perlin_points(11_000)
        .filter(|&p| {
            perlin_vector(&perlin, p)
                .into_iter()
                .all(|v| v.abs() <= 0.999)
        })
        .take(10_000);
    let mut compared = 0;
    for point in points {
        let expected = central_difference_curl(&perlin, point);
        let actual = kernel.curl(point);
        for (a, b) in actual.into_iter().zip(expected) {
            assert!(
                (a - b).abs() <= 1e-6,
                "curl at {point:?}: {actual:?} != {expected:?}"
            );
        }
        if length(expected) > 1e-3 {
            // atan2 of cross and dot preserves precision for nearly parallel vectors.
            let [ax, ay, az] = actual;
            let [bx, by, bz] = expected;
            let cross = [ay * bz - az * by, az * bx - ax * bz, ax * by - ay * bx];
            let dot = ax * bx + ay * by + az * bz;
            let angle = length(cross).atan2(dot);
            assert!(angle <= 1e-6, "curl angle at {point:?}: {angle} rad");
        }
        compared += 1;
    }
    assert_eq!(compared, 10_000, "curl reference sample count");
}

#[test]
fn curl_evaluates_three_lattice_samples() {
    let kernel = turbulence::Kernel::new();
    turbulence::PERLIN_SAMPLES.set(0);
    kernel.curl([0.25, 0.5, 0.75]);
    assert_eq!(turbulence::PERLIN_SAMPLES.get(), 3);
}

fn settings() -> ParticleTurbulentVelocity {
    ParticleTurbulentVelocity {
        speed: [10.; 2],
        scale: 0.5,
        offset: 0.,
        forward: [0., 1., 0.],
        right: [0., 0., 1.],
        time_scale: 1.,
        phase: [0., 1.],
    }
}
fn near(actual: [f64; 3], expected: [f64; 3]) {
    for (a, b) in actual.into_iter().zip(expected) {
        assert!(
            (a - b).abs() < 1e-6,
            "{actual:?} != independent {expected:?}"
        );
    }
}
#[test]
fn turbulence_cone_rotation_projection_and_line_policies_have_literal_directions() {
    let mut config = settings();
    let field = turbulence::Field::new(config);
    near(
        field.direction([1., 0., 0.], true),
        [
            std::f64::consts::FRAC_1_SQRT_2,
            -std::f64::consts::FRAC_1_SQRT_2,
            0.,
        ],
    );
    near(field.direction([0.; 3], true), [0., -1., 0.]);
    // Antiparallel curl still obeys the cone, with a deterministic tangent.
    near(
        field.direction([0., 1., 0.], true),
        [
            0.,
            -std::f64::consts::FRAC_1_SQRT_2,
            std::f64::consts::FRAC_1_SQRT_2,
        ],
    );
    config.scale = 0.;
    config.offset = std::f32::consts::FRAC_PI_2;
    near(
        turbulence::Field::new(config).direction([1., 2., 3.], true),
        [-1., 0., 0.],
    );
    config = settings();
    config.phase = [0.; 2];
    near(
        turbulence::Field::new(config).direction([1., 0., 0.], true),
        [0., -1., 0.],
    );
    config = settings();
    config.scale = 2.;
    near(
        turbulence::Field::new(config).direction([1., 0., 1.], false),
        [1., 0., 0.],
    );
    // A zero SAMPLE from a nonzero authored range is not the line policy.
    let field = turbulence::Field::new(settings());
    assert_ne!(
        field.velocity([2., 3., 4.], Duration::from_millis(250), 0., 10., true),
        [0., -10., 0.]
    );
}
#[test]
fn turbulence_adds_birth_velocity_once_preserving_old_rng_alpha_and_replay() {
    let mut config = super::tests::system();
    config.lifetime = [4.; 2];
    config.rate = 4.;
    config.max_count = 2;
    config.velocity_min = [1., 2., 3.];
    config.velocity_max = config.velocity_min;
    config.speed = 2.;
    config.fade_in = 0.;
    config.fade_out = 1.;
    config.alpha = Some(ParticleAlpha {
        min: 0.2,
        max: 0.9,
        exponent: 2.,
    });
    config.alpha_oscillation = Some(ParticleAlphaOscillation {
        frequency: [0.3, 1.7],
        scale: [0.2, 1.],
        phase: [-0.7, 0.9],
    });
    let baseline = Simulation::new(&config, SEED).unwrap();
    config.turbulent_velocity = Some(ParticleTurbulentVelocity {
        phase: [0.; 2],
        ..settings()
    });
    let mut simulation = Simulation::new(&config, SEED).unwrap();
    let p = simulation
        .particle_at(1, Duration::from_millis(250), 0.5)
        .unwrap();
    near(
        std::array::from_fn(|i| f64::from(p.position_size[i])),
        [1., -12., 3.],
    );
    let original = baseline
        .particle_at(1, Duration::from_millis(250), 0.5)
        .unwrap();
    assert_eq!(p.color, original.color);
    assert_eq!(p.rotation, original.rotation);
    assert_eq!(p.position_size[3], original.position_size[3]);
    let once = simulation.snapshot(Duration::from_secs(1)).unwrap();
    assert_eq!(once, simulation.snapshot(Duration::from_secs(1)).unwrap());
    simulation.snapshot(Duration::from_secs(3)).unwrap();
    assert_eq!(once, simulation.snapshot(Duration::from_secs(1)).unwrap());
    // Independent SplitMix words22/23 =13234824/33947 out of2^24,
    // AFTER 19 draws and the alpha-envelope 20/21, give the speed and phase;
    // the birth is at the origin and speed 2 for half a second adds it once.
    config.turbulent_velocity = Some(ParticleTurbulentVelocity {
        speed: [10., 20.],
        phase: [0.2, 0.8],
        time_scale: 0.,
        scale: 2.,
        ..settings()
    });
    let seeded = Simulation::new(&config, SEED)
        .unwrap()
        .particle_at(1, Duration::from_millis(250), 0.5)
        .unwrap();
    let expected = turbulence::Field::new(config.turbulent_velocity.unwrap()).velocity(
        [0.; 3],
        Duration::from_millis(250),
        0.201_214_04,
        17.888_57,
        config.perspective,
    );
    let ballistic = [1., -2., 3.];
    for axis in 0..3 {
        let actual = seeded.position_size[axis] - ballistic[axis];
        assert!(
            (actual - expected[axis]).abs() < 1e-4,
            "{actual} != {expected:?}"
        );
    }
    config.turbulent_velocity = Some(ParticleTurbulentVelocity {
        phase: [0.; 2],
        ..settings()
    });
    config.linear_drag = 1.;
    let dragged = Simulation::new(&config, SEED)
        .unwrap()
        .particle_at(1, Duration::from_millis(250), std::f32::consts::LN_2)
        .unwrap();
    near(
        std::array::from_fn(|i| f64::from(dragged.position_size[i])),
        [1., -12., 3.],
    );
    config.velocity_min = [-3., -2., 1.];
    config.velocity_max = [4., 5., 7.];
    config.rotation_min = [-0.2, 0.1, 0.4];
    config.rotation_max = [0.6, 0.7, 1.2];
    config.color_min = [0.2, 0.3, 0.4];
    config.color_max = [0.7, 0.8, 1.];
    config.size = [1., 3.];
    config.turbulent_velocity.as_mut().unwrap().speed = [0.; 2];
    let mut noop = Simulation::new(&config, SEED).unwrap();
    config.turbulent_velocity = None;
    let mut original = Simulation::new(&config, SEED).unwrap();
    assert_eq!(
        noop.snapshot(Duration::from_secs(1)).unwrap(),
        original.snapshot(Duration::from_secs(1)).unwrap()
    );
}
#[test]
fn turbulence_published_kernel_literals_and_periodic_duration_preserve_late_nanoseconds() {
    use noise::NoiseFn;
    let perlin = noise::Perlin::new(0);
    // Independent published-source scalar reference: rand0.8.8/0.8.5 shuffle,
    // rand_xorshift0.3 seed0. No production helper supplies these literals.
    for (p, value) in [
        ([0.5; 3], 0.14433756729740643),
        ([0.25, 0.5, 0.75], -0.270_115_370_806_738_5),
        ([-0.25, 0.125, 1.75], -0.020838821525416284),
    ] {
        assert!((perlin.get(p) - value).abs() < 1e-12);
    }
    let field = turbulence::Field::new(ParticleTurbulentVelocity {
        scale: 2.,
        time_scale: 1_000_000.,
        ..settings()
    });
    // Analytic curl literals; agreement with central differences is checked in
    // `analytic_curl_matches_central_difference_reference`.
    for (p, literal) in [
        (
            [0.25, 0.5, 0.75],
            [
                0.496_781_320_177_823_45,
                1.279_691_020_660_052,
                0.011_686_358_414_444_542,
            ],
        ),
        (
            [0.5; 3],
            [
                0.347_432_708_214_273_7,
                -1.434_956_370_271_467,
                -0.788_649_760_476_147_2,
            ],
        ),
    ] {
        for (actual, expected) in field.curl(p).into_iter().zip(literal) {
            assert!(
                (actual - expected).abs() < 1e-8,
                "actual kernel curl {actual} != {expected}"
            );
        }
    }
    for (clock, scale, literal) in [
        (Duration::new(100_000_000, 1), 1_000_000., 0.001),
        (Duration::new(100_000_000, 1), -1_000_000., 255.999),
        (Duration::from_millis(511_500), 0.5, 255.75),
        (Duration::from_millis(512_500), 0.5, 0.25),
        (Duration::MAX, 1., 255.999999999),
    ] {
        assert!((turbulence::periodic_time(clock, scale) - literal).abs() < 1e-12);
    }
    let late = field.velocity(
        [2.5, 5., 7.5],
        Duration::new(100_000_000, 1),
        0.25,
        10.,
        true,
    );
    assert_eq!(
        late,
        field.velocity([2.5, 5., 7.5], Duration::new(0, 1), 0.25, 10., true)
    );
    assert_ne!(
        late,
        field.velocity([2.5, 5., 7.5], Duration::ZERO, 0.25, 10., true)
    );
    assert!(turbulence::periodic_time(Duration::MAX, f32::MAX).is_finite());
    for invalid in [
        ParticleTurbulentVelocity {
            forward: [f32::NAN, 0., 0.],
            ..settings()
        },
        ParticleTurbulentVelocity {
            time_scale: f32::INFINITY,
            ..settings()
        },
        ParticleTurbulentVelocity {
            speed: [0., f32::INFINITY],
            ..settings()
        },
    ] {
        assert!(!invalid.is_valid());
    }
}

#[test]
fn turbulence_uses_stored_tick_birth_after_capacity_drops_not_admission_id_or_frame_time() {
    let mut config = super::tests::system();
    config.rate = 4.;
    config.max_count = 1;
    config.lifetime = [0.4; 2];
    config.turbulent_velocity = Some(ParticleTurbulentVelocity {
        scale: 2.,
        phase: [0.2; 2],
        time_scale: 0.5,
        ..settings()
    });
    let mut direct = Simulation::new(&config, SEED).unwrap();
    let expected = direct
        .particle_at(2, Duration::from_millis(750), 0.25)
        .unwrap();
    // Birth .25 dies .65; tick .5 is dropped; second admission is tick .75.
    assert_eq!(
        direct.snapshot(Duration::from_secs(1)).unwrap(),
        vec![expected]
    );
    assert_ne!(
        expected.position_size,
        direct
            .particle_at(2, Duration::from_millis(500), 0.25)
            .unwrap()
            .position_size
    );
    assert_ne!(
        expected.position_size,
        direct
            .particle_at(2, Duration::from_secs(1), 0.25)
            .unwrap()
            .position_size
    );
    let mut partitioned = Simulation::new(&config, SEED).unwrap();
    partitioned.snapshot(Duration::from_millis(500)).unwrap();
    assert_eq!(
        partitioned.snapshot(Duration::from_secs(1)).unwrap(),
        vec![expected]
    );
    partitioned.snapshot(Duration::from_secs(2)).unwrap();
    assert_eq!(
        partitioned.snapshot(Duration::from_secs(1)).unwrap(),
        vec![expected]
    );
}

#[test]
fn authored_forward_enters_the_y_mirrored_simulation_space() {
    // smoke1: forward +Y, narrow cone. A zero curl yields the flipped forward,
    // which the orthographic vertex mirror draws rising (decision `particles/center-mirror-both-cameras`).
    let field = turbulence::Field::new(ParticleTurbulentVelocity {
        forward: [0., 1., 0.],
        ..settings()
    });
    near(field.direction([0.; 3], false), [0., -1., 0.]);
    near(field.direction([0.; 3], true), [0., -1., 0.]);
}

#[test]
fn wrap256_matches_rem_euclid_bit_for_bit() {
    fn assert_matches(x: f64) {
        let expected = x.rem_euclid(256.);
        let actual = turbulence::wrap256(x);
        if expected.is_nan() {
            assert!(actual.is_nan(), "wrap256({x:?}) returned {actual:?}");
        } else {
            assert_eq!(actual.to_bits(), expected.to_bits(), "wrap256({x:?})");
        }
    }

    for magnitude in [
        0.,
        256.,
        512.,
        255.999_999_999_999_97,
        1e-4,
        1e-300,
        f64::MIN_POSITIVE,
        f64::from_bits(1),
        2_f64.powi(52),
        2_f64.powi(53),
        2_f64.powi(60),
        2_f64.powi(61),
        2_f64.powi(62),
        f64::MAX,
        f64::INFINITY,
        f64::NAN,
    ] {
        for x in [magnitude, -magnitude] {
            assert_matches(x);
            assert_matches(x.next_up());
            assert_matches(x.next_down());
        }
    }

    let mut state = 0x4d59_5df4_d0f3_3173_u64;
    let mut next_word = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    for _ in 0..200_000 {
        assert_matches(f64::from_bits(next_word()));
        let unit = (next_word() >> 12) as f64 / (1_u64 << 52) as f64;
        assert_matches(-1. + unit * 601.);
    }
}
