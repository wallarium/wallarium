use super::*;
use wlr_content::ParticleAngularMotion;

fn spinning_system() -> ParticleSystem {
    let mut system = super::tests::system();
    system.angular_motion = Some(ParticleAngularMotion {
        velocity_min: [0.5, -0.25, 0.125],
        velocity_max: [0.5, -0.25, 0.125],
        acceleration: [0.2, 0.4, -0.6],
        drag: 0.,
    });
    system
}

#[test]
fn angular_dynamics_use_radians_constant_acceleration_and_one_speed_factor() {
    let mut system = spinning_system();
    system.rotation_min = [0.25, -0.5, 1.];
    system.rotation_max = system.rotation_min;
    // Independent polynomial values at age 1.5s, before any full revolution.
    for (speed, expected) in [
        (0., [0., 0., 0.]),
        (0.5, [0.6125, -0.2125, 0.25625]),
        (2., [2.45, -0.85, 1.025]),
    ] {
        system.speed = speed;
        let simulation = Simulation::new(&system, SEED).unwrap();
        let actual = simulation.particle(1, 1.5).unwrap().rotation;
        for axis in 0..3 {
            assert!(
                (actual[axis] - expected[axis]).abs() < 1e-6,
                "speed {speed}, axis {axis}: {actual:?} != {expected:?}"
            );
        }
        assert_eq!(actual[3], 0., "rotation padding must remain zero");
    }
}

#[test]
fn angular_velocity_without_force_is_linear_and_absent_operator_is_static() {
    let mut system = spinning_system();
    system.angular_motion.as_mut().unwrap().acceleration = [0.; 3];
    let moving = Simulation::new(&system, SEED).unwrap();
    assert_eq!(moving.particle(1, 0.).unwrap().rotation, [0.; 4]);
    assert_eq!(
        moving.particle(1, 1.).unwrap().rotation,
        [0.5, -0.25, 0.125, 0.]
    );
    system.angular_motion = None;
    system.rotation_min = [0.25, -0.5, 1.];
    system.rotation_max = system.rotation_min;
    let stationary = Simulation::new(&system, SEED).unwrap();
    assert_eq!(
        stationary.particle(1, 0.).unwrap().rotation,
        stationary.particle(1, 1.5).unwrap().rotation,
        "an absent angular operator preserves initialized orientation"
    );
}

#[test]
fn multiple_turns_wrap_to_a_bounded_equivalent_orientation() {
    let mut system = spinning_system();
    let velocity = [1000.5, -2500.75, 7400.125];
    system.angular_motion = Some(ParticleAngularMotion {
        velocity_min: velocity,
        velocity_max: velocity,
        acceleration: [0.; 3],
        drag: 0.,
    });
    let simulation = Simulation::new(&system, SEED).unwrap();
    let actual = simulation.particle(1, 1.).unwrap().rotation;
    for axis in 0..3 {
        assert!(actual[axis].abs() <= std::f32::consts::PI);
        // Compare directions without repeating the production remainder formula.
        for (got, expected) in [
            (
                f64::from(actual[axis]).sin(),
                f64::from(velocity[axis]).sin(),
            ),
            (
                f64::from(actual[axis]).cos(),
                f64::from(velocity[axis]).cos(),
            ),
        ] {
            // A thousand turns leave an f32 this much of an angle.
            assert!((got - expected).abs() < 1e-3, "axis {axis}: {actual:?}");
        }
    }
}

#[test]
fn rotating_saturated_particles_preserve_seek_and_frame_partition_invariance() {
    let mut system = spinning_system();
    system.max_count = 3;
    system.rate = 20.;
    system.start_time = 0.5;
    system.lifetime = [0.2, 1.];
    system.angular_motion.as_mut().unwrap().velocity_max = [-1., 2., -3.];
    let mut direct = Simulation::new(&system, SEED).unwrap();
    let expected = direct.snapshot(Duration::from_secs(10)).unwrap();
    assert!(!expected.is_empty());
    let mut partitioned = Simulation::new(&system, SEED).unwrap();
    for millis in (0..10000).step_by(37) {
        partitioned.snapshot(Duration::from_millis(millis)).unwrap();
    }
    assert_eq!(
        partitioned.snapshot(Duration::from_secs(10)).unwrap(),
        expected
    );
    partitioned.snapshot(Duration::from_secs(20)).unwrap();
    assert_eq!(
        partitioned.snapshot(Duration::from_secs(10)).unwrap(),
        expected
    );
    assert_eq!(
        partitioned.snapshot(Duration::from_secs(10)).unwrap(),
        expected
    );
}

#[test]
fn angular_ranges_and_force_are_validated_before_gpu_allocation() {
    for bad in [f32::NAN, f32::INFINITY, 1_000_001.] {
        for field in 0..3 {
            let mut system = spinning_system();
            let motion = system.angular_motion.as_mut().unwrap();
            match field {
                0 => motion.velocity_min[0] = bad,
                1 => motion.velocity_max[1] = bad,
                _ => motion.acceleration[2] = bad,
            }
            assert!(
                Simulation::new(&system, SEED).is_err(),
                "field {field}: {bad}"
            );
        }
    }
}

#[test]
#[ignore = "requires Vulkan; exact angular motion sprite coverage and replay"]
fn angular_velocity_and_force_rotate_sprite_coverage_with_exact_replay() {
    let gpu = Gpu::new(Gpu::instance(), None).expect("explicit angular sprite GPU gate");
    let mut captures = Vec::new();
    // A rectangular white sprite distinguishes quarter-turns without proprietary assets.
    for (speed, velocity, acceleration, quarter_turn) in [
        (0., std::f32::consts::PI, 0., false),
        (0.5, std::f32::consts::PI, 0., true),
        (1., 0., std::f32::consts::PI, true),
    ] {
        let mut particle = super::tests::system();
        particle.perspective = false;
        particle.texture = wlr_content::ParticleTexture::Static(wlr_content::DecodedImage {
            width: 2,
            height: 1,
            rgba: vec![255; 8],
        });
        particle.max_count = 1;
        particle.rate = 1.;
        particle.start_time = 1.;
        particle.lifetime = [10.; 2];
        particle.size = [160.; 2];
        particle.velocity_min = [0.; 3];
        particle.velocity_max = [0.; 3];
        particle.fade_in = 0.;
        particle.speed = speed;
        particle.angular_motion = Some(ParticleAngularMotion {
            velocity_min: [0., 0., velocity],
            velocity_max: [0., 0., velocity],
            acceleration: [0., 0., acceleration],
            drag: 0.,
        });
        let scene = Scene {
            draw_order: None,
            parallax: None,
            camera_zoom: wlr_content::CameraZoom::ONE,
            shake: None,
            width: 200,
            height: 200,
            clear_color: [0., 0., 0., 1.],
            images: vec![],
            particles: vec![particle],
            particle_atlases: Vec::new(),
            sounds: vec![],
            property_animations: Vec::new(),
            property_modules: Vec::new(),
            bloom: None,
        };
        let mut renderer =
            crate::SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm).unwrap();
        let first = renderer
            .capture(&gpu, [200, 200], Duration::ZERO, 0)
            .unwrap();
        let rotated = renderer
            .capture(&gpu, [200, 200], Duration::from_secs(1), 0)
            .unwrap();
        assert_eq!(
            first,
            renderer
                .capture(&gpu, [200, 200], Duration::ZERO, 0)
                .unwrap(),
            "backward angular capture must replay exactly"
        );
        for (pixels, quarter) in [(&first, false), (&rotated, quarter_turn)] {
            let mut checked = 0;
            for y in 0..200 {
                for x in 0..200 {
                    let dx = (x as f32 + 0.5 - 100.).abs();
                    let dy = (y as f32 + 0.5 - 100.).abs();
                    let (half_x, half_y) = if quarter { (20., 40.) } else { (40., 20.) };
                    let white = dx < half_x - 2. && dy < half_y - 2.;
                    if white || dx > half_x + 2. || dy > half_y + 2. {
                        let expected = if white { 255 } else { 0 };
                        let offset = (y * 200 + x) * 4;
                        assert_eq!(
                            &pixels[offset..offset + 4],
                            &[expected, expected, expected, 255],
                            "speed {speed}, force {acceleration}, quarter {quarter}, pixel {x},{y}"
                        );
                        checked += 1;
                    }
                }
            }
            assert!(checked > 38_000, "independent geometric coverage {checked}");
        }
        if quarter_turn {
            assert_ne!(first, rotated, "motion must be visible");
        } else {
            assert_eq!(first, rotated, "zero speed must freeze orientation");
        }
        captures.push(rotated);
    }
    assert_eq!(
        captures[1], captures[2],
        "velocity and acceleration controls reach the same quarter-turn"
    );
    assert_ne!(
        captures[0], captures[1],
        "stationary negative control distinguishes motion"
    );
}
