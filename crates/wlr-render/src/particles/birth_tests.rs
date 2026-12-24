use crate::particles::{SEED, Simulation, tests::system};
use std::time::Duration;
use wlr_content::{
    ParticleAlpha, ParticleAlphaOscillation, ParticleAngularMotion, ParticleColorChange,
    ParticleEmitterShape, ParticleSizeOscillation, ParticleSystem,
};

fn rich() -> ParticleSystem {
    let mut s = system();
    s.max_count = 64;
    s.rate = 8.;
    s.lifetime = [1., 2.];
    s.start_time = 0.;
    s.speed = 0.55;
    s.emitter_shape = ParticleEmitterShape::Sphere { distance: [1., 7.] };
    s.emitter_origin = [3., -2., 1.];
    s.directions = [0.75, 1.25, 0.5];
    s.sign = [-1., 0., 1.];
    s.velocity_min = [-2., 3., -4.];
    s.velocity_max = [5., -1., 2.];
    s.color_min = [0.2, 0.4, 0.6];
    s.color_max = [0.7, 0.8, 0.9];
    s.color_multiplier = [0.8, 0.6, 0.9];
    s.gravity = [1., -2., 3.];
    s.oscillation_frequency = [0.4, 1.3];
    s.oscillation_scale = [0.2, 1.1];
    s.oscillation_phase = [-0.3, 0.7];
    s.oscillation_mask = [1., 0.5, 0.25];
    s.size = [4., 12.];
    s.size_multiplier = 0.7;
    s.size_exponent = 1.7;
    s.rotation_min = [-0.2, 0.3, -0.4];
    s.rotation_max = [0.5, 0.7, 0.1];
    s.angular_motion = Some(ParticleAngularMotion {
        velocity_min: [-0.1, 0.2, -0.3],
        velocity_max: [0.4, 0.5, 0.2],
        acceleration: [0.2, -0.1, 0.3],
        drag: 0.,
    });
    s.alpha = Some(ParticleAlpha {
        min: 0.2,
        max: 0.8,
        exponent: 1.7,
    });
    s.alpha_multiplier = 0.69;
    s.alpha_oscillation = Some(ParticleAlphaOscillation {
        frequency: [0.4, 1.2],
        phase: [-0.2, 0.3],
        scale: [0.3, 1.],
    });
    s.size_oscillation = Some(ParticleSizeOscillation {
        frequency: [0.7, 1.3],
        phase: [-0.3, 0.2],
        scale: [0.9, 1.1],
    });
    s.color_change = Some(ParticleColorChange {
        start_time: 0.1,
        end_time: 0.9,
        start_value: [0.8, 0.5, 0.7],
        end_value: [0.3, 0.9, 0.6],
    });
    s
}
/// Particles kept for many frames show what a system without a past does, also
/// after time jumps.
#[test]
fn kept_particles_show_what_new_ones_do_in_every_kind_of_system() {
    let mut full = rich();
    full.max_count = 5;
    let mut noisy = rich();
    noisy.turbulence = Some(wlr_content::ParticleTurbulence {
        speed: [5., 9.],
        phase: [0.; 2],
        scale: 0.3,
        time_scale: 1.,
        mask: [1.; 3],
        audio: None,
    });
    let mut world = rich();
    world.placement.worldspace = true;
    for (kind, system) in [rich(), full, noisy, world].into_iter().enumerate() {
        let mut kept = Simulation::new(&system, SEED).unwrap();
        for millis in (0..4000).step_by(16) {
            kept.snapshot(Duration::from_millis(millis)).unwrap();
        }
        for millis in [500, 9_000, 9_016, 100] {
            let time = Duration::from_millis(millis);
            let mut anew = Simulation::new(&system, SEED).unwrap();
            assert_eq!(
                kept.snapshot(time).unwrap(),
                anew.snapshot(time).unwrap(),
                "kind {kind} at {millis} ms"
            );
        }
    }
}
