use super::*;
use wlr_content::{ParticleControlPoint, ParticleControlPointAttract};

const SCENE_SIZE: [u32; 2] = [200, 120];
const POINTER: [f32; 2] = [0.625, 0.25];

fn system(scale: f32, threshold: f32) -> ParticleSystem {
    let mut system = super::super::tests::system();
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

fn center(simulation: &Simulation) -> Option<[f64; 3]> {
    simulation
        .turbulence
        .as_ref()?
        .pointer
        .as_ref()?
        .attractions[0]
        .center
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
    let mut system = system(120., 64.);
    system.control_points.attractions[0].origin = [1., -2., 1.];
    let time = Duration::from_millis(1_250);
    let mut without_pointer = Simulation::new(&system, SEED).unwrap();
    assert_eq!(center(&without_pointer), None);
    let baseline = without_pointer.snapshot(time).unwrap();

    // UV gives (125,30,0). Offset gives (128,36,4).
    // Centering and reflecting scene Y gives (28,-24,4). Subtracting the
    // translation gives (16,-16,1). Inverse rotation/scale gives (-8,-4,2)
    // in simulation axes, then the operator origin adds (1,-2,1).
    let expected_center = [-7., -6., 3.];
    let mut simulation = Simulation::new(&system, SEED).unwrap();
    simulation.set_pointer_position(Some(POINTER), SCENE_SIZE);
    assert_eq!(center(&simulation), Some(expected_center));
    let moved = simulation.snapshot(time).unwrap();
    let approach = distance(&baseline[0], expected_center) - distance(&moved[0], expected_center);
    // 30 fixed steps, with position integrated before the kick. At speed 2,
    // 120 units/s² gives 2 * 120 * (0 + ... + 29) / (120 * 120) = 7.25 units.
    assert!((approach - 7.25).abs() < 1e-5, "approach was {approach}");
}

#[test]
fn particle_pointer_attraction_order_changes_the_first_grid_and_partial_steps() {
    let mut system = system(120., 64.);
    system.placement.model = worldspace::IDENTITY;
    system.control_points.points[1].offset = [0.; 3];
    let dynamics = Dynamics {
        gravity: system.gravity.map(f64::from),
        drag: system.linear_drag,
        speed: system.speed,
        oscillation: None,
    };
    let initial = Initial {
        position: [0.; 3],
        velocity: [0.; 3],
    };
    let sample = |field: &mut Field, age, work: &mut usize| {
        field
            .sample(
                Query {
                    birth: 1,
                    born: Duration::ZERO,
                    source_origin: Duration::ZERO,
                    age,
                },
                initial,
                dynamics,
                system.max_count,
                work,
            )
            .unwrap()
    };
    let mut after = Field::for_system(&system, SEED).unwrap().unwrap();
    system.control_points.attractions[0].before_movement = true;
    let mut before = Field::for_system(&system, SEED).unwrap().unwrap();
    let solve = |field: &mut Field| {
        field.set_pointer_position(Some([POINTER[0], 0.5]), SCENE_SIZE);
        let mut work = 0;
        let partial = sample(field, Duration::from_millis(4), &mut work);
        assert_eq!(work, 2);
        // The first grid endpoint is between nanoseconds. Read it from the
        // committed track, before the fractional remainder in the sample.
        sample(field, Duration::from_nanos(8_333_334), &mut work);
        let track = &field.cache[&1];
        assert_eq!(track.grid, 1);
        let grid = track.motion;
        let later = sample(field, Duration::from_millis(40), &mut work);
        (partial, grid, later, work)
    };
    let (after_partial, after_grid, after_later, after_work) = solve(&mut after);
    let (before_partial, before_grid, before_later, before_work) = solve(&mut before);
    assert_eq!(after_grid.position, initial.position);
    assert_eq!(before_grid.position, [2. / 120., 0., 0.]);
    assert_eq!(after_grid.velocity, [1., 0., 0.]);
    assert_eq!(before_grid.velocity, after_grid.velocity);
    assert_eq!(after_partial.position, initial.position);
    assert!(before_partial.position[0] > 0.);
    assert!(after_partial.velocity[0] > 0.);
    assert_eq!(before_partial.velocity, after_partial.velocity);
    assert!(before_later.position[0] > after_later.position[0]);
    assert_eq!(before_work, after_work);
}

#[test]
fn particle_pointer_attraction_before_movement_uses_oscillation_at_step_start() {
    let mut system = system(120., 10.);
    system.placement.model = worldspace::IDENTITY;
    system.control_points.points[1].offset = [0.; 3];
    system.control_points.attractions[0].before_movement = true;
    let mut field = Field::for_system(&system, SEED).unwrap().unwrap();
    field.set_pointer_position(Some([POINTER[0], 0.5]), SCENE_SIZE);
    let state = field
        .sample(
            Query {
                birth: 1,
                born: Duration::ZERO,
                source_origin: Duration::ZERO,
                age: Duration::from_micros(12_500),
            },
            Initial {
                position: [0.; 3],
                velocity: [0.; 3],
            },
            Dynamics {
                gravity: [0.; 3],
                drag: 0.,
                speed: 1.,
                oscillation: Some(Oscillation {
                    frequency: [120. * std::f64::consts::PI, 0., 0.],
                    phase: [0.; 3],
                    amplitude: [-12., 0., 0.],
                    basis: None,
                }),
            },
            system.max_count,
            &mut 0,
        )
        .unwrap();
    // The visible X is 0 at birth, 24 at the first grid point and about 12 at
    // the partial endpoint. The force at X=25 reaches only the partial start.
    assert_eq!(field.cache[&1].motion.velocity, [0.; 3]);
    assert!((state.velocity[0] - 0.5).abs() < 1e-12);
    assert!(state.position[0] > 0.);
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
    let mut simulation = Simulation::new(&system(-120., 64.), SEED).unwrap();
    let time = Duration::from_millis(1_250);
    let baseline = simulation.snapshot(time).unwrap();
    simulation.set_pointer_position(Some(POINTER), SCENE_SIZE);
    let expected_center = center(&simulation).unwrap();
    let moved = simulation.snapshot(time).unwrap();
    assert!(distance(&moved[0], expected_center) > distance(&baseline[0], expected_center));
}

#[test]
fn particle_pointer_attract_has_no_force_outside_half_threshold() {
    let mut simulation = Simulation::new(&system(120., 24.), SEED).unwrap();
    let time = Duration::from_millis(1_250);
    let baseline = simulation.snapshot(time).unwrap();
    simulation.set_pointer_position(Some([POINTER[0], 0.125]), SCENE_SIZE);
    // With offset the pointer is (128,21,4). Center, reflect Y and subtract
    // translation to get (16,-31,1). Inverse rotation/scale gives (-15.5,-4,2).
    let expected_center = [-15.5, -4., 2.];
    assert_eq!(center(&simulation), Some(expected_center));
    let distance = distance(&baseline[0], expected_center);
    assert!(distance > 12. && distance < 24., "distance was {distance}");
    assert_eq!(simulation.snapshot(time).unwrap(), baseline);
}

#[test]
fn particle_pointer_attract_without_a_sample_preserves_motion_bits() {
    let time = Duration::from_millis(2_077);
    let turbulence = ParticleTurbulence {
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
        assert_eq!(
            bytemuck::cast_slice::<Instance, u8>(&actual),
            bytemuck::cast_slice::<Instance, u8>(&expected),
            "turbulence: {turbulence:?}",
        );
    }
}

#[test]
fn particle_pointer_attract_moves_the_center_without_replaying_cached_steps() {
    let mut system = system(120., 128.);
    system.placement.model = worldspace::IDENTITY;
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
    assert_eq!(center(&simulation), Some(scene_center));
    let moved = simulation.snapshot(Duration::from_millis(1_250)).unwrap();
    assert!(distance(&moved[0], scene_center) < distance(&birth[0], scene_center));
}
