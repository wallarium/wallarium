use super::*;
use wlr_content::ParticleColorChange;

fn config() -> ParticleSystem {
    let mut particle = super::tests::system();
    particle.lifetime = [4.; 2];
    particle.fade_in = 0.25;
    particle.fade_out = 0.75;
    particle.alpha = Some(ParticleAlpha {
        min: 0.8,
        max: 0.8,
        exponent: 2.,
    });
    particle.alpha_multiplier = 0.5;
    particle.color_min = [0.5, 0.5, 1.];
    particle.color_max = particle.color_min;
    particle.color_multiplier = [1., 0.5, 1.];
    particle.color_change = Some(ParticleColorChange {
        start_time: 0.25,
        end_time: 0.75,
        start_value: [1., 0.2, 0.4],
        end_value: [0.2, 1., 0.8],
    });
    particle
}
fn near_rgb(actual: [f32; 4], expected: [f32; 3]) {
    for (a, b) in actual[..3].iter().zip(expected) {
        assert!(
            (a - b).abs() <= 0.000001,
            "{actual:?} != independent RGB literal {expected:?}"
        );
    }
}
#[test]
fn colorchange_literal_ramp_effective_lifetime_speed_and_collapsed_boundary_are_independent() {
    let particle = config();
    let simulation = Simulation::new(&particle, SEED).unwrap();
    for (age, rgb) in [
        (0., [0.5, 0.05, 0.4]),
        (1., [0.5, 0.05, 0.4]),
        (2., [0.3, 0.15, 0.6]),
        (3., [0.1, 0.25, 0.8]),
    ] {
        near_rgb(simulation.particle(1, age).unwrap().color, rgb);
    }
    let mut longer = config();
    longer.lifetime = [8.; 2];
    let longer = Simulation::new(&longer, SEED).unwrap();
    near_rgb(longer.particle(1, 2.).unwrap().color, [0.5, 0.05, 0.4]);
    near_rgb(longer.particle(1, 4.).unwrap().color, [0.3, 0.15, 0.6]);
    let mut slower = config();
    slower.speed = 0.125;
    near_rgb(
        Simulation::new(&slower, SEED)
            .unwrap()
            .particle(1, 2.)
            .unwrap()
            .color,
        [0.3, 0.15, 0.6],
    );
    let mut collapsed = config();
    let change = collapsed.color_change.as_mut().unwrap();
    change.start_time = 0.5;
    change.end_time = 0.5;
    let collapsed = Simulation::new(&collapsed, SEED).unwrap();
    near_rgb(collapsed.particle(1, 2.).unwrap().color, [0.5, 0.05, 0.4]);
    near_rgb(
        collapsed
            .particle(1, f32::from_bits(2f32.to_bits() + 1))
            .unwrap()
            .color,
        [0.1, 0.25, 0.8],
    );
}
#[test]
fn colorchange_preserves_alpha_fade_motion_rng_and_noop_through_pool_pause_replay() {
    for capacity in [4, 64] {
        let mut particle = config();
        particle.rate = 4.;
        particle.max_count = capacity;
        // Nonconstant preexisting draws make an accidental new RNG draw visible,
        // rather than comparing constant velocity/alpha/rotation endpoints.
        particle.lifetime = [3.5, 4.5];
        particle.emitter_shape = ParticleEmitterShape::Sphere {
            distance: [0.5, 2.],
        };
        particle.velocity_min = [-3., 1., 2.];
        particle.velocity_max = [4., 5., 7.];
        particle.rotation_min = [-0.5, 0.2, 0.7];
        particle.rotation_max = [0.8, 0.6, 1.2];
        particle.color_min = [0.2, 0.3, 0.4];
        particle.color_max = [0.8, 0.9, 1.];
        particle.alpha = Some(ParticleAlpha {
            min: 0.2,
            max: 0.9,
            exponent: 2.,
        });
        let mut changed = Simulation::new(&particle, SEED).unwrap();
        particle.color_change = None;
        let mut baseline = Simulation::new(&particle, SEED).unwrap();
        let reference = baseline.snapshot(Duration::from_secs(1)).unwrap();
        let first = changed.snapshot(Duration::from_secs(1)).unwrap();
        assert_eq!(first.len(), 4);
        assert_eq!(first.len(), reference.len());
        for (a, b) in first.iter().zip(&reference) {
            assert_eq!(
                (a.position_size, a.rotation, a.color[3]),
                (b.position_size, b.rotation, b.color[3]),
                "color envelope must not consume RNG or modify alpha/fade/motion"
            );
        }
        assert!(
            first
                .iter()
                .zip(&reference)
                .any(|(a, b)| a.color[..3] != b.color[..3])
        );
        assert_eq!(
            first,
            changed.snapshot(Duration::from_secs(1)).unwrap(),
            "held time does not accumulate RGB feedback"
        );
        changed.snapshot(Duration::from_millis(1250)).unwrap();
        assert_eq!(first, changed.snapshot(Duration::from_secs(1)).unwrap());
        particle.color_change = Some(ParticleColorChange {
            start_time: 0.,
            end_time: 1.,
            start_value: [1.; 3],
            end_value: [1.; 3],
        });
        assert_eq!(
            reference,
            Simulation::new(&particle, SEED)
                .unwrap()
                .snapshot(Duration::from_secs(1))
                .unwrap(),
            "default white envelope retains complete initialized instances exactly"
        );
    }
    let mut changed = config();
    let mut baseline = config();
    baseline.color_change = None;
    changed.speed = 0.4;
    baseline.speed = 0.4;
    let changed = Simulation::new(&changed, SEED).unwrap();
    let baseline = Simulation::new(&baseline, SEED).unwrap();
    for (age, alpha) in [(0., 0.), (1., 0.4), (2., 0.4), (3., 0.4), (3.5, 0.2)] {
        let actual = changed.particle(1, age).unwrap();
        let original = baseline.particle(1, age).unwrap();
        assert_eq!(actual.color[3], original.color[3]);
        assert!((actual.color[3] - alpha).abs() <= 0.000001);
    }
}
#[test]
fn colorchange_typed_bounds_reject_nonfinite_hdr_and_unordered_times() {
    for change in [
        ParticleColorChange {
            start_time: f32::NAN,
            end_time: 1.,
            start_value: [1.; 3],
            end_value: [1.; 3],
        },
        ParticleColorChange {
            start_time: 0.8,
            end_time: 0.2,
            start_value: [1.; 3],
            end_value: [1.; 3],
        },
        ParticleColorChange {
            start_time: 0.,
            end_time: 1.,
            start_value: [f32::INFINITY, 1., 1.],
            end_value: [1.; 3],
        },
        ParticleColorChange {
            start_time: 0.,
            end_time: 1.,
            start_value: [1.; 3],
            end_value: [1.1, 1., 1.],
        },
    ] {
        let mut particle = config();
        particle.color_change = Some(change);
        assert!(Simulation::new(&particle, SEED).is_err());
    }
}
