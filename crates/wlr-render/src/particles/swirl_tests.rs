use super::*;
use wlr_content::{ParticleAlphaOscillation, ParticleSizeChange, ParticleSizeOscillation};
fn system() -> ParticleSystem {
    let mut s = super::tests::system();
    s.lifetime = [4.; 2];
    s.size = [20.; 2];
    s.fade_in = 0.2;
    s.fade_out = 0.8;
    s.alpha = Some(ParticleAlpha {
        min: 0.8,
        max: 0.8,
        exponent: 1.,
    });
    s.alpha_multiplier = 1.;
    s.alpha_oscillation = Some(ParticleAlphaOscillation {
        frequency: [1.; 2],
        scale: [0.2, 1.],
        phase: [0.; 2],
    });
    s.size_oscillation = Some(ParticleSizeOscillation {
        frequency: [1.; 2],
        scale: [0.9, 1.1],
        phase: [0.; 2],
    });
    s
}
fn near(actual: f32, expected: f32, tolerance: f32) {
    assert!(
        (actual - expected).abs() <= tolerance,
        "{actual} != independent literal {expected}"
    );
}
#[test]
fn size_lifetime_phase_and_both_alpha_assignment_orders_have_independent_literals() {
    let mut s = system();
    for (order, alphas) in [
        (
            ParticleAlphaComposition::FadeThenOscillation,
            [0.369_442_73, 0.48, 0.16],
        ),
        (
            ParticleAlphaComposition::OscillationThenFade,
            [0.4, 0.8, 0.8],
        ),
    ] {
        s.alpha_composition = order;
        let simulation = Simulation::new(&s, SEED).unwrap();
        for (age, alpha) in [0.4, 1., 2.].into_iter().zip(alphas) {
            near(simulation.particle(1, age).unwrap().color[3], alpha, 1e-6);
        }
        for (age, size) in [(0., 11.), (1., 10.), (2., 9.), (3., 10.), (1., 10.)] {
            near(
                simulation.particle(1, age).unwrap().position_size[3],
                size,
                1e-5,
            );
        }
    }
    s.lifetime = [8.; 2];
    near(
        Simulation::new(&s, SEED)
            .unwrap()
            .particle(1, 1.)
            .unwrap()
            .position_size[3],
        10.707107,
        1e-5,
    );
    near(
        Simulation::new(&s, SEED)
            .unwrap()
            .particle(1, 2.)
            .unwrap()
            .position_size[3],
        10.,
        1e-5,
    );
    s.lifetime = [4.; 2];
    s.speed = 0.125;
    near(
        Simulation::new(&s, SEED)
            .unwrap()
            .particle(1, 1.)
            .unwrap()
            .position_size[3],
        10.,
        1e-5,
    );
    s.size_oscillation.as_mut().unwrap().phase = [std::f32::consts::PI; 2];
    near(
        Simulation::new(&s, SEED)
            .unwrap()
            .particle(1, 0.)
            .unwrap()
            .position_size[3],
        9.,
        1e-5,
    );
    s.size_oscillation.as_mut().unwrap().phase = [std::f32::consts::FRAC_PI_2; 2];
    near(
        Simulation::new(&s, SEED)
            .unwrap()
            .particle(1, 1.)
            .unwrap()
            .position_size[3],
        9.,
        1e-5,
    );
    s.size_oscillation.as_mut().unwrap().frequency = [0.; 2];
    s.size_oscillation.as_mut().unwrap().phase = [0.; 2];
    s.size_multiplier = 2.;
    near(
        Simulation::new(&s, SEED)
            .unwrap()
            .particle(1, 2.)
            .unwrap()
            .position_size[3],
        22.,
        1e-5,
    );
}
#[test]
fn appended_size_samples_preserve_old_motion_rgb_alpha_turbulence_and_replay() {
    // Independent words24/25 high24=1467950/7338483 after alpha+turb.
    // f32 ranges give f=0.403119117,phase=0.3122230172; independent
    // lifetime cosine envelope gives stored size10.585385356.
    let mut seeded = system();
    seeded.turbulent_velocity = Some(wlr_content::ParticleTurbulentVelocity {
        speed: [0.; 2],
        scale: 0.,
        offset: 0.,
        forward: [0., 1., 0.],
        right: [0., 0., 1.],
        time_scale: 0.,
        phase: [0.; 2],
    });
    seeded.size_oscillation.as_mut().unwrap().frequency = [0.25, 2.];
    seeded.size_oscillation.as_mut().unwrap().phase = [-1., 2.];
    near(
        Simulation::new(&seeded, SEED)
            .unwrap()
            .particle(1, 1.)
            .unwrap()
            .position_size[3],
        10.58539,
        1e-5,
    );

    for capacity in [4, 64] {
        let mut s = system();
        s.max_count = capacity;
        s.rate = 4.;
        s.start_time = 2.;
        s.lifetime = [3., 4.];
        s.size = [18., 22.];
        s.velocity_min = [-1., 2., 3.];
        s.velocity_max = [4., 5., 7.];
        s.color_min = [0.2, 0.3, 0.4];
        s.color_max = [0.7, 0.9, 1.];
        s.rotation_min = [-0.3, 0.1, 0.4];
        s.rotation_max = [0.6, 0.7, 1.2];
        s.alpha = Some(ParticleAlpha {
            min: 0.2,
            max: 0.9,
            exponent: 2.,
        });
        s.turbulent_velocity = Some(wlr_content::ParticleTurbulentVelocity {
            speed: [10., 20.],
            scale: 2.,
            offset: 0.,
            forward: [0., 1., 0.],
            right: [0., 0., 1.],
            time_scale: 0.,
            phase: [0.2, 0.8],
        });
        s.size_oscillation = None;
        let mut baseline = Simulation::new(&s, SEED).unwrap();
        let expected = baseline.snapshot(Duration::from_secs(1)).unwrap();
        s.size_oscillation = Some(ParticleSizeOscillation {
            frequency: [0.25, 2.],
            scale: [1.; 2],
            phase: [-1., 2.],
        });
        let mut noop = Simulation::new(&s, SEED).unwrap();
        assert_eq!(
            expected,
            noop.snapshot(Duration::from_secs(1)).unwrap(),
            "new draws cannot shift any earlier initialized value"
        );
        s.size_oscillation.as_mut().unwrap().scale = [0.9, 1.1];
        let mut changed = Simulation::new(&s, SEED).unwrap();
        let first = changed.snapshot(Duration::from_secs(1)).unwrap();
        assert_eq!(first.len(), expected.len());
        for (actual, old) in first.iter().zip(&expected) {
            assert_eq!(actual.color, old.color);
            assert_eq!(actual.rotation, old.rotation);
            assert_eq!(actual.position_size[..3], old.position_size[..3]);
        }
        assert!(
            first
                .iter()
                .zip(&expected)
                .any(|(a, b)| a.position_size[3] != b.position_size[3])
        );
        assert_eq!(first, changed.snapshot(Duration::from_secs(1)).unwrap());
        changed.snapshot(Duration::from_millis(1250)).unwrap();
        assert_eq!(first, changed.snapshot(Duration::from_secs(1)).unwrap());
        // Reverse fade overwrites the oscillator's result, NOT its RNG draws.
        s.alpha_composition = ParticleAlphaComposition::OscillationThenFade;
        let reverse = Simulation::new(&s, SEED)
            .unwrap()
            .snapshot(Duration::from_secs(1))
            .unwrap();
        s.alpha_composition = ParticleAlphaComposition::FadeThenOscillation;
        s.alpha_oscillation.as_mut().unwrap().scale = [1.; 2];
        let neutral = Simulation::new(&s, SEED)
            .unwrap()
            .snapshot(Duration::from_secs(1))
            .unwrap();
        assert_eq!(
            reverse, neutral,
            "downstream turbulence and size must still see the same two alpha samples"
        );
    }
}
#[test]
fn size_bounds_halfsize_budget_and_unrepresented_mixing_are_explicit() {
    for envelope in [
        ParticleSizeOscillation {
            frequency: [f32::NAN, 1.],
            scale: [0.9, 1.1],
            phase: [0.; 2],
        },
        ParticleSizeOscillation {
            frequency: [0., 1025.],
            scale: [0.9, 1.1],
            phase: [0.; 2],
        },
        ParticleSizeOscillation {
            frequency: [1.; 2],
            scale: [1.1, 0.9],
            phase: [0.; 2],
        },
        ParticleSizeOscillation {
            frequency: [1.; 2],
            scale: [0.9, 1.1],
            phase: [0., f32::INFINITY],
        },
    ] {
        let mut s = system();
        s.size_oscillation = Some(envelope);
        assert!(Simulation::new(&s, SEED).is_err());
    }
    let mut s = system();
    s.size = [1_000_000.; 2];
    s.size_multiplier = 1_000_000.;
    assert!(
        Simulation::new(&s, SEED).is_err(),
        "oscillation cannot raise the existing half-size budget"
    );
    let mut s = system();
    s.size_changes.push(ParticleSizeChange {
        start_time: 0.,
        end_time: 1.,
        start_value: 1.,
        end_value: 1.,
    });
    assert!(Simulation::new(&s, SEED).is_err());
    let mut s = system();
    s.alpha_oscillation = None;
    s.alpha_composition = ParticleAlphaComposition::OscillationThenFade;
    assert!(Simulation::new(&s, SEED).is_err());
}
