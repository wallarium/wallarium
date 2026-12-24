use super::*;
use crate::particles::{SEED, tests::system as plain};
use wlr_content::{ParticleAudioResponse, ParticleControlPoint, ParticleControlPointAttract};

const SCENE_SIZE: [u32; 2] = [200, 120];
const POINTER: [f32; 2] = [0.625, 0.25];
const PLACED: Matrix = [
    [0., 2., 0., 0.],
    [-4., 0., 0., 0.],
    [0., 0., 0.5, 0.],
    [12., -8., 3., 1.],
];

fn attracted(origin: [f32; 3], before_movement: bool) -> ParticleSystem {
    let mut system = plain();
    system.placement.model = PLACED;
    system.control_points.points[1] = ParticleControlPoint {
        offset: [3., 6., 4.],
        follows_pointer: true,
        worldspace: false,
    };
    system.control_points.attractions = vec![ParticleControlPointAttract {
        control_point: 1,
        origin,
        scale: 120.,
        threshold: 64.,
        before_movement,
    }];
    system
}

#[test]
fn an_attraction_waits_for_the_pointer_and_follows_it_in_the_axes_of_the_layer() {
    let mut field = Field::new(&attracted([1., -2., 1.], false), SEED).unwrap();
    assert!(!field.is_empty());
    assert_eq!(field.forces().count(), 0);
    field.set_pointer(Some(POINTER), SCENE_SIZE);
    let [attraction] = field.forces().after[..] else {
        panic!("one attraction");
    };
    // UV gives (125,30,0). Offset gives (128,36,4).
    // Centering and reflecting scene Y gives (28,-24,4). Subtracting the
    // translation gives (16,-16,1). Inverse rotation/scale gives (-8,-4,2)
    // in simulation axes, then the operator origin adds (1,-2,1).
    assert_eq!(attraction.center, [-7., -6., 3.]);
    assert_eq!((attraction.radius, attraction.scale), (64., 120.));
    // Center (128,21,4) for this one: (28,-39,4), (16,-31,1), (-15.5,-4,2).
    let mut field = Field::new(&attracted([0.; 3], true), SEED).unwrap();
    field.set_pointer(Some([POINTER[0], 0.125]), SCENE_SIZE);
    assert_eq!(field.forces().before[0].center, [-15.5, -4., 2.]);
    assert!(field.forces().after.is_empty());
    field.set_pointer(None, SCENE_SIZE);
    assert_eq!(field.forces().count(), 0);
}

#[test]
fn a_worldspace_attraction_stays_at_the_scene_point_when_the_layer_moves() {
    let mut system = attracted([1., 0., 2.], false);
    system.placement.worldspace = true;
    let mut field = Field::new(&system, SEED).unwrap();
    field.set_pointer(Some(POINTER), SCENE_SIZE);
    let mut model = PLACED;
    model[3][0] += 100.;
    field.set_model(model);
    // Centered and Y-reflected pixel position (28,-24,4) plus the operator
    // origin (1,0,2) transformed by the current linear basis into (0,2,1).
    assert_eq!(field.forces().after[0].center, [28., -22., 5.]);
}

fn whirl(audio: Option<ParticleAudioResponse>) -> ParticleVortex {
    ParticleVortex {
        center: [1., 2., 3.],
        axis: [0., 0., 1.],
        infinite_axis: false,
        distance: [500., 650.],
        speed: [7500., 0.],
        audio,
    }
}

#[test]
fn a_vortex_turns_counterclockwise_on_screen_and_is_mirrored_with_its_layer() {
    let mut system = plain();
    system.control_points.vortices = vec![whirl(None)];
    let vortex = Field::new(&system, SEED).unwrap().forces().vortices[0];
    assert_eq!(vortex.center, [1., -2., 3.]);
    assert_eq!((vortex.axis, vortex.speed[0]), ([0., 0., 1.], -7500.));
    system.placement.worldspace = true;
    system.placement.model = [
        [-0.5, 0., 0., 0.],
        [0., 0.5, 0., 0.],
        [0., 0., 1., 0.],
        [30., 40., 0., 1.],
    ];
    let vortex = Field::new(&system, SEED).unwrap().forces().vortices[0];
    assert_eq!(vortex.center, [29.5, 39., 3.]);
    assert_eq!((vortex.axis, vortex.speed[0]), ([0., 0., 1.], 7500.));
}

#[test]
fn sound_sets_the_strength_and_silence_takes_the_operator_out() {
    let audio = Some(ParticleAudioResponse {
        channels: wlr_content::ParticleAudioChannels::Stereo,
        bands: [0, 1],
        level: wlr_content::ParticleAudioLevel::Mean,
        bounds: [0.5, 1.5],
        exponent: 1.,
    });
    let mut system = plain();
    system.control_points.vortices = vec![whirl(audio)];
    system.turbulence = Some(ParticleTurbulence {
        speed: [10.; 2],
        phase: [0.; 2],
        scale: 0.5,
        time_scale: 0.,
        mask: [1., 0.5, 0.],
        audio,
    });
    let mut field = Field::new(&system, SEED).unwrap();
    assert_eq!((field.count(), field.forces().count()), (2, 0));
    // The response at the middle of the bounds is one half.
    field.set_audio_spectrum(&[[1.; 16]; 2]);
    assert_eq!(field.forces().vortices[0].speed, [-3750., 0.]);
    assert_eq!(field.forces().turbulence.unwrap().strength, [5., 2.5, 0.]);
    field.set_audio_spectrum(&[[0.; 16]; 2]);
    assert_eq!(field.forces().count(), 0);
}
