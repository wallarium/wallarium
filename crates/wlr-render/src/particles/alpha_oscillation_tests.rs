use super::*;
use wlr_content::ParticleAlphaOscillation;

fn config() -> ParticleSystem {
    let mut system = super::tests::system();
    system.lifetime = [4.; 2];
    system.fade_in = 0.;
    system.fade_out = 1.;
    system.alpha = Some(ParticleAlpha {
        min: 0.5,
        max: 0.5,
        exponent: 1.,
    });
    system.alpha_multiplier = 1.;
    system.alpha_oscillation = Some(ParticleAlphaOscillation {
        frequency: [1.; 2],
        scale: [0.2, 1.],
        phase: [0.; 2],
    });
    system
}
fn near(actual: f32, expected: f32) {
    assert!(
        (actual - expected).abs() <= 0.000001,
        "{actual} != independent alpha literal {expected}"
    );
}
#[test]
fn normalized_alpha_envelope_uses_effective_lifetime_phase_and_initialized_alpha_once() {
    let mut system = config();
    let simulation = Simulation::new(&system, SEED).unwrap();
    for (age, expected) in [(0., 0.5), (1., 0.3), (2., 0.1), (3., 0.3)] {
        near(simulation.particle(1, age).unwrap().color[3], expected);
    }
    assert!(
        simulation.particle(1, 4.).is_none(),
        "lifetime boundary remains independent of oscillation"
    );
    system.lifetime = [8.; 2];
    let longer = Simulation::new(&system, SEED).unwrap();
    near(longer.particle(1, 1.).unwrap().color[3], 0.44142136);
    near(longer.particle(1, 2.).unwrap().color[3], 0.3);
    system.alpha_oscillation.as_mut().unwrap().phase = [std::f32::consts::FRAC_PI_2; 2];
    near(
        Simulation::new(&system, SEED)
            .unwrap()
            .particle(1, 0.)
            .unwrap()
            .color[3],
        0.3,
    );
    system.alpha_oscillation.as_mut().unwrap().phase = [std::f32::consts::PI; 2];
    near(
        Simulation::new(&system, SEED)
            .unwrap()
            .particle(1, 0.)
            .unwrap()
            .color[3],
        0.1,
    );
    system = config();
    system.alpha = Some(ParticleAlpha {
        min: 0.8,
        max: 0.8,
        exponent: 2.,
    });
    system.alpha_multiplier = 0.5;
    near(
        Simulation::new(&system, SEED)
            .unwrap()
            .particle(1, 1.)
            .unwrap()
            .color[3],
        0.24,
    );
    for (frequency, scale, expected) in [
        (0., [0.2, 1.], 0.4),
        (1., [1., 1.], 0.4),
        (1., [0., 0.], 0.),
    ] {
        system.alpha_oscillation = Some(ParticleAlphaOscillation {
            frequency: [frequency; 2],
            scale,
            phase: [0.; 2],
        });
        near(
            Simulation::new(&system, SEED)
                .unwrap()
                .particle(1, 1.)
                .unwrap()
                .color[3],
            expected,
        );
    }
}

#[test]
fn alpha_operator_preserves_rng_physics_and_reconstructs_per_birth_samples_on_pause_replay() {
    // Independent SplitMix64 integer words for SEED/birth1: 19
    // lifetime/spawn/size/colour/axis/birthalpha draws, then word20=16733661 and
    // word21=795020 (each /2^24). Ranges yield f=1.99545686,
    // phase=-0.857839346; age1/life4/base.5 gives alpha 0.17026828.
    // An UNUSED scale draw would instead select word22=13234824 for phase
    // and yield 0.2580417, decisively different from this literal.
    let mut fixed = config();
    fixed.alpha_oscillation = Some(ParticleAlphaOscillation {
        frequency: [0.25, 2.],
        scale: [0.2, 1.],
        phase: [-1., 2.],
    });
    near(
        Simulation::new(&fixed, SEED)
            .unwrap()
            .particle(1, 1.)
            .unwrap()
            .color[3],
        0.17026828,
    );
    for capacity in [4, 64] {
        let mut system = config();
        system.max_count = capacity;
        system.rate = 4.;
        system.alpha_oscillation = None;
        let mut baseline = Simulation::new(&system, SEED).unwrap();
        system.alpha_oscillation = Some(ParticleAlphaOscillation {
            frequency: [0.25, 2.],
            scale: [0.2, 1.],
            phase: [-1., 2.],
        });
        let mut changed = Simulation::new(&system, SEED).unwrap();
        let reference = baseline.snapshot(Duration::from_secs(1)).unwrap();
        let first = changed.snapshot(Duration::from_secs(1)).unwrap();
        assert_eq!(reference.len(), first.len());
        assert_eq!(first.len(), 4);
        for (a, b) in first.iter().zip(&reference) {
            assert_eq!(
                (a.position_size, a.rotation, &a.color[..3]),
                (b.position_size, b.rotation, &b.color[..3]),
                "birth/lifetime/motion/color/rotation draw order unchanged"
            );
        }
        assert!(
            first
                .iter()
                .zip(&reference)
                .any(|(a, b)| a.color[3] != b.color[3])
        );
        assert_eq!(
            first,
            changed.snapshot(Duration::from_secs(1)).unwrap(),
            "held active time neither resamples nor feeds previous alpha back"
        );
        changed.snapshot(Duration::from_millis(1250)).unwrap();
        assert_eq!(
            first,
            changed.snapshot(Duration::from_secs(1)).unwrap(),
            "backward replay reconstructs stable per-birth samples"
        );
        system.alpha_oscillation.as_mut().unwrap().scale = [1., 1.];
        let unchanged = Simulation::new(&system, SEED)
            .unwrap()
            .snapshot(Duration::from_secs(1))
            .unwrap();
        assert_eq!(
            reference, unchanged,
            "no-op envelope retains complete initialized instances exactly"
        );
    }
}

#[test]
fn alpha_envelope_typed_bounds_reject_nonfinite_and_invalid_fade_bounds() {
    for envelope in [
        ParticleAlphaOscillation {
            frequency: [f32::NAN, 1.],
            scale: [0., 1.],
            phase: [0.; 2],
        },
        ParticleAlphaOscillation {
            frequency: [1.; 2],
            scale: [0., f32::INFINITY],
            phase: [0.; 2],
        },
        ParticleAlphaOscillation {
            frequency: [1.; 2],
            scale: [0., 1.],
            phase: [0., f32::NEG_INFINITY],
        },
        ParticleAlphaOscillation {
            frequency: [2., 1.],
            scale: [0., 1.],
            phase: [0.; 2],
        },
        ParticleAlphaOscillation {
            frequency: [1.; 2],
            scale: [0., 1.1],
            phase: [0.; 2],
        },
    ] {
        let mut system = config();
        system.alpha_oscillation = Some(envelope);
        assert!(Simulation::new(&system, SEED).is_err());
    }
    let mut system = config();
    system.fade_in = 1.1;
    assert!(Simulation::new(&system, SEED).is_err());
}

#[test]
fn ordered_alpha_change_assigns_initialized_alpha_without_feedback_or_extra_draws() {
    let mut system = config();
    system.alpha_multiplier = 0.8;
    system.alpha_change = Some(wlr_content::ParticleAlphaChange {
        time: [0.5, 0.75],
        value: [0., 1.],
    });
    system.alpha_composition = ParticleAlphaComposition::OscillationThenChange;
    let replacement = Simulation::new(&system, SEED).unwrap();
    // Initialized alpha is .5*.8=.4; later assignment replaces the oscillator.
    for (age, expected) in [(0., 0.), (2., 0.), (2.5, 0.2), (3., 0.4)] {
        near(replacement.particle(1, age).unwrap().color[3], expected);
        near(replacement.particle(1, age).unwrap().color[3], expected);
    }
    system.alpha_composition = ParticleAlphaComposition::ChangeThenOscillation;
    let product = Simulation::new(&system, SEED).unwrap();
    near(product.particle(1, 3.).unwrap().color[3], 0.24);
    assert_ne!(replacement.particle(1, 3.), product.particle(1, 3.));
    system.alpha_change.as_mut().unwrap().time = [0.5; 2];
    let collapsed = Simulation::new(&system, SEED).unwrap();
    near(collapsed.particle(1, 2.).unwrap().color[3], 0.);
    near(collapsed.particle(1, 3.).unwrap().color[3], 0.24);
    system.alpha_change.as_mut().unwrap().time = [0.75, 0.5];
    assert!(Simulation::new(&system, SEED).is_err());
}
