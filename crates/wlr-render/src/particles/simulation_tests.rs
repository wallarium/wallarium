use super::*;
use crate::particles::{SEED, tests::system};
use wlr_content::{ParticleAudioChannels, ParticleTrail, ParticleVortex};

const fn millis(millis: u64) -> Duration {
    Duration::from_millis(millis)
}

/// Nothing outside the numbers reaches the GPU: the frame is refused, and the
/// system goes on once its layer is sound again.
#[test]
fn a_particle_out_of_the_numbers_refuses_the_frame() {
    let mut system = system();
    system.placement.worldspace = true;
    let sound = system.placement.model;
    let mut simulation = Simulation::new(&system, SEED).unwrap();
    let mut huge = sound;
    huge[0][0] = f32::MAX;
    simulation.set_model(huge).unwrap();
    let error = simulation.snapshot(millis(1000)).unwrap_err();
    assert!(error.to_string().contains("exceeds finite storage"));
    simulation.set_model(sound).unwrap();
    assert_eq!(simulation.snapshot(millis(1000)).unwrap().len(), 10);
}

/// Every restart gives all cells back: a scene that loops for days keeps its size.
#[test]
fn a_restart_leaves_no_cells_behind() {
    let mut simulation = Simulation::new(&system(), SEED).unwrap();
    let mut blocks = |time| {
        simulation.snapshot(time).unwrap();
        simulation.cells.blocks_mut().len()
    };
    let first = blocks(millis(1900));
    for _ in 0..50 {
        blocks(millis(100));
        assert_eq!(blocks(millis(1900)), first);
    }
}

/// After the sound stops, the last push must not go on in the velocity that a trail
/// shows between two steps.
#[test]
fn silence_leaves_the_velocity_alone() {
    let mut system = system();
    system.emitter_origin = [20., 0., 0.];
    system.trail = Some(ParticleTrail {
        length: 0.05,
        min_length: 0.,
        max_length: 10.,
    });
    system.control_points.vortices = vec![ParticleVortex {
        center: [0.; 3],
        axis: [0., 0., 1.],
        infinite_axis: true,
        distance: [0., 1000.],
        speed: [5000., 5000.],
        audio: Some(ParticleAudioResponse {
            channels: ParticleAudioChannels::Left,
            bands: [0, 15],
            bounds: [0., 1.],
            exponent: 1.,
        }),
    }];
    let mut simulation = Simulation::new(&system, SEED).unwrap();
    simulation.set_audio_spectrum(&[[1.; 16]; 2]);
    let loud = simulation.snapshot(millis(500)).unwrap()[0].velocity;
    assert!(loud[0].hypot(loud[1]) > 100.);
    simulation.set_audio_spectrum(&[[0.; 16]; 2]);
    let shown = [508, 511, 514, 520].map(|at| simulation.snapshot(millis(at)).unwrap()[0].velocity);
    for velocity in shown {
        assert_eq!(velocity, shown[0]);
    }
}
