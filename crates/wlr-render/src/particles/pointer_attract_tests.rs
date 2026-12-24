use super::*;
use wlr_content::{ParticleControlPoint, ParticleControlPointAttract};

const SCENE_SIZE: [u32; 2] = [200, 120];
const POINTER: [f32; 2] = [0.625, 0.25];

fn system(scale: f32, threshold: f32) -> ParticleSystem {
    let mut system = super::tests::system();
    system.perspective = false;
    system.rate = 1.;
    system.max_count = 4;
    system.lifetime = [3.; 2];
    system.velocity_min = [0.; 3];
    system.velocity_max = [0.; 3];
    system.speed = 2.;
    system.placement.model = [
        [0., 2., 0., 0.],
        [-4., 0., 0., 0.],
        [0., 0., 0.5, 0.],
        [12., -8., 3., 1.],
    ];
    system.control_points.points[1] = ParticleControlPoint {
        offset: [3., 6., 4.],
        follows_pointer: true,
        worldspace: false,
    };
    system
        .control_points
        .attractions
        .push(ParticleControlPointAttract {
            control_point: 1,
            origin: [0.; 3],
            scale,
            threshold,
            before_movement: false,
        });
    system
}

fn distance(instance: &Instance, center: [f64; 3]) -> f64 {
    instance.position_size[..3]
        .iter()
        .zip(center)
        .map(|(&position, center)| (f64::from(position) - center).powi(2))
        .sum::<f64>()
        .sqrt()
}

#[test]
fn particle_pointer_attract_pulls_toward_the_local_point() {
    // So wide that the force is the same all the way.
    let mut system = system(120., 1_000_000.);
    system.control_points.attractions[0].origin = [1., -2., 1.];
    let time = Duration::from_millis(1_250);
    let mut without_pointer = Simulation::new(&system, SEED).unwrap();
    let baseline = without_pointer.snapshot(time).unwrap();

    // UV gives (125,30,0). Offset gives (128,36,4).
    // Centering and reflecting scene Y gives (28,-24,4). Subtracting the
    // translation gives (16,-16,1). Inverse rotation/scale gives (-8,-4,2)
    // in simulation axes, then the operator origin adds (1,-2,1).
    let expected_center = [-7., -6., 3.];
    let mut simulation = Simulation::new(&system, SEED).unwrap();
    simulation.set_pointer_position(Some(POINTER), SCENE_SIZE);
    let moved = simulation.snapshot(time).unwrap();
    let approach = distance(&baseline[0], expected_center) - distance(&moved[0], expected_center);
    // 30 fixed steps, with position integrated before the kick. At speed 2,
    // 120 units/s² gives 2 * 120 * (0 + ... + 29) / (120 * 120) = 7.25 units.
    assert!((approach - 7.25).abs() < 1e-3, "approach was {approach}");
}

#[test]
fn particle_pointer_attraction_rejects_direct_ropetrail_input() {
    let mut system = system(120., 64.);
    system.rope = Some(wlr_content::ParticleRope::Trail {
        length: 0.2,
        segments: 12,
    });
    assert!(matches!(
        Simulation::new(&system, SEED),
        Err(RenderError::Input(message)) if message.contains("ropetrail with pointer attraction")
    ));

    system.rope = Some(wlr_content::ParticleRope::Chain { subdivision: 1 });
    assert!(Simulation::new(&system, SEED).is_ok());
}

#[test]
fn particle_pointer_attraction_contributes_to_direct_negative_drag_envelope() {
    for (drag, scale, accepted) in [(-100., 120., false), (-100., 0., true), (100., 120., true)] {
        let mut system = system(scale, 64.);
        system.lifetime = [2.; 2];
        system.linear_drag = drag;
        let simulation = Simulation::new(&system, SEED);
        if accepted {
            assert!(simulation.is_ok(), "drag {drag}, scale {scale}");
        } else {
            assert!(matches!(
                simulation,
                Err(RenderError::Input(message))
                    if message == "particle drag exceeds finite lifetime motion envelope"
            ));
        }
    }
}

#[test]
fn particle_pointer_attraction_drag_envelope_bounds_unscaled_velocity() {
    for speed in [1e-10, 0.] {
        for (drag, scale, accepted) in [(-50., 120., false), (-50., 0., true), (0., 120., true)] {
            let mut system = system(scale, 64.);
            system.lifetime = [2.; 2];
            system.linear_drag = drag;
            system.speed = speed;
            let simulation = Simulation::new(&system, SEED);
            if accepted {
                assert!(
                    simulation.is_ok(),
                    "speed {speed}, drag {drag}, scale {scale}"
                );
            } else {
                assert!(
                    matches!(
                        simulation,
                        Err(RenderError::Input(message))
                            if message == "particle drag exceeds finite lifetime motion envelope"
                    ),
                    "speed {speed}, drag {drag}, scale {scale}"
                );
            }
        }
    }
}

#[test]
fn particle_pointer_attract_repels_with_negative_scale() {
    let system = system(-120., 64.);
    let time = Duration::from_millis(1_250);
    let mut without = Simulation::new(&system, SEED).unwrap();
    let baseline = without.snapshot(time).unwrap();
    let mut simulation = Simulation::new(&system, SEED).unwrap();
    simulation.set_pointer_position(Some(POINTER), SCENE_SIZE);
    let expected_center = [-8., -4., 2.];
    let moved = simulation.snapshot(time).unwrap();
    assert!(distance(&moved[0], expected_center) > distance(&baseline[0], expected_center));
}

#[test]
fn particle_pointer_attract_has_no_force_outside_the_threshold() {
    let mut simulation = Simulation::new(&system(120., 12.), SEED).unwrap();
    let time = Duration::from_millis(1_250);
    let baseline = simulation.snapshot(time).unwrap();
    simulation.set_pointer_position(Some([POINTER[0], 0.125]), SCENE_SIZE);
    // With offset the pointer is (128,21,4). Center, reflect Y and subtract
    // translation to get (16,-31,1). Inverse rotation/scale gives (-15.5,-4,2).
    let expected_center = [-15.5, -4., 2.];
    let distance = distance(&baseline[0], expected_center);
    assert!(distance > 12. && distance < 24., "distance was {distance}");
    assert_eq!(simulation.snapshot(time).unwrap(), baseline);
}

#[test]
fn particle_pointer_attract_without_a_sample_changes_no_motion() {
    let time = Duration::from_millis(2_077);
    let turbulence = wlr_content::ParticleTurbulence {
        speed: [20., 40.],
        phase: [0.1, 0.5],
        scale: 0.5,
        time_scale: 0.1,
        mask: [1.; 3],
        audio: None,
    };
    for turbulence in [None, Some(turbulence)] {
        let mut system = system(120., 64.);
        system.turbulence = turbulence;
        system.velocity_min = [5., 8., 1.];
        system.velocity_max = system.velocity_min;
        system.gravity = [0., 13., 0.];
        system.linear_drag = 0.7;
        let actual = Simulation::new(&system, SEED)
            .unwrap()
            .snapshot(time)
            .unwrap();
        system.control_points.attractions.clear();
        let expected = Simulation::new(&system, SEED)
            .unwrap()
            .snapshot(time)
            .unwrap();
        assert_eq!(actual.len(), expected.len());
        for (actual, expected) in actual.iter().zip(&expected) {
            for (a, e) in actual.position_size.iter().zip(expected.position_size) {
                assert!(
                    (a - e).abs() < 1e-4,
                    "{a} != {e}, turbulence: {turbulence:?}"
                );
            }
        }
    }
}

#[test]
fn particle_pointer_attract_moves_the_center_without_replaying_cached_steps() {
    let mut system = system(120., 128.);
    system.placement.model = super::tests::system().placement.model;
    system.control_points.points[1].offset = [0.; 3];
    let mut simulation = Simulation::new(&system, SEED).unwrap();
    simulation.set_pointer_position(Some([0.625, 0.5]), SCENE_SIZE);
    let first = simulation.snapshot(Duration::from_millis(1_250)).unwrap();
    assert!(first[0].position_size[0] > 0.);
    let left = Some([0.375, 0.5]);
    simulation.set_pointer_position(left, SCENE_SIZE);
    let time = Duration::from_millis(1_375);
    let continued = simulation.snapshot(time).unwrap();
    assert!(continued[0].position_size[0] > first[0].position_size[0]);

    let mut cold = Simulation::new(&system, SEED).unwrap();
    cold.set_pointer_position(left, SCENE_SIZE);
    assert!(cold.snapshot(time).unwrap()[0].position_size[0] < 0.);
}

#[test]
fn particle_pointer_attract_targets_the_scene_point_after_a_worldspace_birth() {
    let mut system = system(120., 128.);
    system.placement.worldspace = true;
    system.control_points.attractions[0].origin = [1., 0., 2.];
    let mut simulation = Simulation::new(&system, SEED).unwrap();
    simulation.set_pointer_position(Some(POINTER), SCENE_SIZE);
    let birth = simulation.snapshot(Duration::from_secs(1)).unwrap();
    assert_eq!(birth[0].position_size[..3], [12., -8., 3.]);

    let mut moved_model = system.placement.model;
    moved_model[3][0] += 100.;
    simulation.set_model(moved_model).unwrap();
    // Centered and Y-reflected pixel position (28,-24,4) plus the operator
    // origin (1,0,2) transformed by the current linear basis into (0,2,1).
    let scene_center = [28., -22., 5.];
    let moved = simulation.snapshot(Duration::from_millis(1_250)).unwrap();
    assert!(distance(&moved[0], scene_center) < distance(&birth[0], scene_center));
}
