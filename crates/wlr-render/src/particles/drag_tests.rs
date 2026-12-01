use super::*;

fn dragged() -> ParticleSystem {
    let mut system = super::tests::system();
    system.lifetime = [5.; 2];
    system.velocity_min = [10., -10., 0.];
    system.velocity_max = system.velocity_min;
    system.gravity = [2., -2., 0.];
    system.linear_drag = 1.;
    system.angular_motion = Some(ParticleAngularMotion {
        velocity_min: [0.5, 0., 0.],
        velocity_max: [0.5, 0., 0.],
        acceleration: [0.25, 0., 0.],
        drag: 1.,
    });
    system
}

#[test]
fn drag_numeric_oracles_preserve_force_y_sign_and_single_speed_factor() {
    // Independent closed numbers: d=1 gives x=10-8/e, angle=.5-.25/e;
    // d=-1 gives x=12e-14. The Y input is flipped exactly once as before.
    for (drag, displacement, angle) in [
        (1., 7.056_964_470_628_461, 0.408_030_139_707_139_4),
        (-1., 18.619_381_941_508_54, 1.038_711_371_344_284),
    ] {
        let mut system = dragged();
        system.linear_drag = drag;
        system.angular_motion.as_mut().unwrap().drag = drag;
        for speed in [0., 0.5, 2.] {
            system.speed = speed;
            let particle = Simulation::new(&system, SEED)
                .unwrap()
                .particle(1, 1.)
                .unwrap();
            for value in &particle.position_size[..2] {
                assert!((f64::from(*value) - f64::from(speed) * displacement).abs() < 3e-6);
            }
            assert_eq!(particle.rotation[0], (f64::from(speed) * angle) as f32);
        }
    }
}

#[test]
fn near_zero_signed_drag_is_continuous_at_long_lifetime_without_cancellation() {
    // Independently expanded integral at T3600,v2,a.125: zero817200 and
    // first signed correction ∓.098496; second correction is <9e-9.
    for (drag, literal) in [(1e-10, 817_199.901_504_009), (-1e-10, 817_200.098_496_009)] {
        assert!((motion_offset(2., 0.125, 1., drag, 3600.) - literal).abs() < 1e-7);
    }
    for drag in [f32::from_bits(1), -f32::from_bits(1), 1e-15, -1e-15] {
        assert!((motion_offset(2., 0.125, 1., drag, 3600.) - 817_200.).abs() < 1e-5);
    }
    assert!((motion_offset(2., 0.125, 1., 1e6, 3600.) - 0.000_451_999_999_875).abs() < 1e-15);
    assert_eq!(motion_offset(2., 3., 1., -1e6, 0.), 0.);
    for drag in [1e-10, -1e-10] {
        let mut system = dragged();
        system.lifetime = [3600.; 2];
        system.linear_drag = drag;
        system.angular_motion.as_mut().unwrap().drag = drag;
        let particle = Simulation::new(&system, SEED)
            .unwrap()
            .particle(1, 3599.)
            .unwrap();
        assert!(
            particle
                .position_size
                .iter()
                .chain(&particle.rotation)
                .all(|value| value.is_finite())
        );
    }
}

#[test]
fn drag_has_no_frame_partition_backseek_or_prewarm_history() {
    for capacity in [3, 100] {
        let mut system = dragged();
        system.max_count = capacity;
        system.rate = 20.;
        system.start_time = 0.5;
        system.lifetime = [0.2, 1.];
        system.linear_drag = 0.7;
        system.angular_motion.as_mut().unwrap().drag = -0.15;
        let expected = Simulation::new(&system, SEED)
            .unwrap()
            .snapshot(Duration::from_secs(10))
            .unwrap();
        assert!(!expected.is_empty());
        let mut stepped = Simulation::new(&system, SEED).unwrap();
        for millis in (0..10000).step_by(37) {
            stepped.snapshot(Duration::from_millis(millis)).unwrap();
        }
        assert_eq!(stepped.snapshot(Duration::from_secs(10)).unwrap(), expected);
        stepped.snapshot(Duration::from_secs(20)).unwrap();
        assert_eq!(stepped.snapshot(Duration::from_secs(10)).unwrap(), expected);
    }
    let mut warm = dragged();
    warm.rate = 1.;
    warm.start_time = 2.5;
    let mut cold = dragged();
    cold.rate = 1.;
    assert_eq!(
        Simulation::new(&warm, SEED)
            .unwrap()
            .snapshot(Duration::ZERO)
            .unwrap(),
        Simulation::new(&cold, SEED)
            .unwrap()
            .snapshot(Duration::from_millis(2500))
            .unwrap()
    );
}

#[test]
fn zero_drag_keeps_legacy_polynomial_bytes_rng_and_additive_oscillation() {
    let mut zero = dragged();
    zero.linear_drag = 0.;
    zero.angular_motion.as_mut().unwrap().drag = 0.;
    let particle = Simulation::new(&zero, SEED)
        .unwrap()
        .particle(1, 1.5)
        .unwrap();
    assert_eq!(particle.position_size[..3], [17.25, 17.25, 0.]);
    assert_eq!(particle.rotation, [1.03125, 0., 0., 0.]);
    zero.oscillation_scale = [0.5, 1.5];
    zero.oscillation_mask = [1., 2., 3.];
    zero.color_min = [0.1, 0.2, 0.3];
    let mut signed_zero = dragged();
    signed_zero.linear_drag = -0.;
    signed_zero.angular_motion.as_mut().unwrap().drag = -0.;
    signed_zero.oscillation_scale = zero.oscillation_scale;
    signed_zero.oscillation_mask = zero.oscillation_mask;
    signed_zero.color_min = zero.color_min;
    let baseline = Simulation::new(&zero, SEED)
        .unwrap()
        .particle(1, 1.)
        .unwrap();
    assert_eq!(
        baseline,
        Simulation::new(&signed_zero, SEED)
            .unwrap()
            .particle(1, 1.)
            .unwrap()
    );
    let mut moving = zero;
    moving.linear_drag = 1.;
    let drag = Simulation::new(&moving, SEED)
        .unwrap()
        .particle(1, 1.)
        .unwrap();
    assert_eq!(baseline.color, drag.color);
    assert_eq!(baseline.rotation, drag.rotation);
    for axis in 0..2 {
        assert!(
            (f64::from(drag.position_size[axis] - baseline.position_size[axis])
                - (7.056_964_470_628_461 - 11.))
                .abs()
                < 2e-6
        );
    }
}

#[test]
fn direct_dto_rejects_bad_drag_and_growth_instead_of_dropping_particles() {
    for bad in [
        f32::NAN,
        f32::INFINITY,
        f32::NEG_INFINITY,
        1_000_001.,
        -1_000_001.,
    ] {
        let mut linear = dragged();
        linear.linear_drag = bad;
        assert!(Simulation::new(&linear, SEED).is_err());
        let mut angular = dragged();
        angular.angular_motion.as_mut().unwrap().drag = bad;
        assert!(Simulation::new(&angular, SEED).is_err());
    }
    for angular in [false, true] {
        let mut system = dragged();
        system.lifetime = [1.; 2];
        if angular {
            system.angular_motion.as_mut().unwrap().drag = -100.;
        } else {
            system.linear_drag = -100.;
        }
        assert!(Simulation::new(&system, SEED).is_err());
        system.speed = 0.;
        let frozen = Simulation::new(&system, SEED)
            .unwrap()
            .particle(1, 0.5)
            .unwrap();
        assert_eq!(frozen.position_size[..3], [0.; 3]);
    }
    let mut finite = dragged();
    finite.lifetime = [1.; 2];
    finite.linear_drag = -50.;
    assert!(
        Simulation::new(&finite, SEED)
            .unwrap()
            .particle(1, 0.99)
            .unwrap()
            .position_size
            .iter()
            .all(|v| v.is_finite())
    );
    finite.velocity_min = [0.; 3];
    finite.velocity_max = [0.; 3];
    finite.gravity = [0.; 3];
    finite.linear_drag = -1e6;
    assert_eq!(
        Simulation::new(&finite, SEED)
            .unwrap()
            .particle(1, 0.5)
            .unwrap()
            .position_size[..3],
        [0.; 3]
    );
}
