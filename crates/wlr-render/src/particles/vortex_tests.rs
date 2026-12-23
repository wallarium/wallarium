//! `vortex`: tangential acceleration about a control point.
use super::*;

const LOUD: [[f32; 16]; 2] = [[1.; 16]; 2];
const SILENT: [[f32; 16]; 2] = [[0.; 16]; 2];

/// The operator of 1427088854 at the emitter origin, without its sound.
fn settings() -> ParticleVortex {
    ParticleVortex {
        center: [0.; 3],
        axis: [0., 0., 1.],
        infinite_axis: false,
        distance: [500., 650.],
        speed: [7500., 0.],
        audio: None,
    }
}

fn placement() -> ParticlePlacement {
    crate::particles::tests::system().placement
}

fn acceleration(vortex: &Vortex, position: [f64; 3]) -> [f64; 3] {
    let mut acceleration = [0.; 3];
    vortex.add_acceleration(position, &mut acceleration);
    acceleration
}

fn assert_near(actual: [f64; 3], expected: [f64; 3]) {
    for (a, e) in actual.into_iter().zip(expected) {
        assert!((a - e).abs() < 1e-6, "{actual:?} != {expected:?}");
    }
}

#[test]
fn speed_blends_between_both_distances_and_turns_counterclockwise_on_screen() {
    let vortex = Vortex::new(settings(), &placement());
    // Simulation Y points down: a particle on the right moves up the screen.
    assert_near(acceleration(&vortex, [100., 0., 0.]), [0., -7500., 0.]);
    // A particle above the centre moves to the left.
    assert_near(acceleration(&vortex, [0., -100., 0.]), [-7500., 0., 0.]);
    assert_near(acceleration(&vortex, [575., 0., 0.]), [0., -3750., 0.]);
    assert_near(acceleration(&vortex, [700., 0., 0.]), [0.; 3]);
    assert_near(acceleration(&vortex, [0.; 3]), [0.; 3]);
}

#[test]
fn an_infinite_axis_measures_the_distance_from_the_axis() {
    let far_along_axis = [100., 0., 2000.];
    let sphere = Vortex::new(settings(), &placement());
    assert_near(acceleration(&sphere, far_along_axis), [0.; 3]);
    let cylinder = Vortex::new(
        ParticleVortex {
            infinite_axis: true,
            ..settings()
        },
        &placement(),
    );
    assert_near(acceleration(&cylinder, far_along_axis), [0., -7500., 0.]);
}

#[test]
fn a_worldspace_vortex_follows_its_layer_and_keeps_its_sense_when_mirrored() {
    let mut placement = placement();
    placement.worldspace = true;
    placement.model = [
        [-0.5, 0., 0., 0.],
        [0., 0.5, 0., 0.],
        [0., 0., 1., 0.],
        [30., 40., 0., 1.],
    ];
    let vortex = Vortex::new(settings(), &placement);
    // The layer is mirrored in X, so the visible turn is mirrored as well.
    assert_near(acceleration(&vortex, [130., 40., 0.]), [0., 7500., 0.]);
}

#[test]
fn sound_drives_the_strength_and_silence_stops_the_particles() {
    let audio = ParticleAudioResponse {
        channels: wlr_content::ParticleAudioChannels::Stereo,
        bands: [0, 1],
        bounds: [0.5, 1.5],
        exponent: 1.,
    };
    let mut system = crate::particles::tests::system();
    system.control_points.vortices.push(ParticleVortex {
        audio: Some(audio),
        ..settings()
    });
    let mut field = Field::for_system(&system, 1).unwrap().unwrap();
    assert!(field.is_active() && field.follows_input());
    assert_near(field.acceleration([100., 0., 0.], 0.), [0.; 3]);
    // The response at the middle of the bounds is one half.
    field.set_audio_spectrum(&LOUD);
    assert_near(field.acceleration([100., 0., 0.], 0.), [0., -3750., 0.]);
    field.set_audio_spectrum(&SILENT);
    assert_near(field.acceleration([100., 0., 0.], 0.), [0.; 3]);
}
