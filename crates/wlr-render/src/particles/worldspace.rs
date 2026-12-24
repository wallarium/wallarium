//! Frozen affine birth bases map emitter coordinates forward into scene axes.
use super::*;
pub(super) type Matrix = [[f32; 4]; 4];

/// Model of a worldspace system, checked.
pub(super) fn checked(model: Matrix) -> Result<Matrix, RenderError> {
    if model.iter().flatten().any(|value| !value.is_finite()) {
        return Err(RenderError::Input(
            "nonfinite worldspace birth basis".into(),
        ));
    }
    Ok(model)
}

pub(super) fn vector(model: &Matrix, value: [f32; 3]) -> [f32; 3] {
    std::array::from_fn(|row| {
        (0..3)
            .map(|axis| f64::from(model[axis][row]) * f64::from(value[axis]))
            .sum::<f64>() as f32
    })
}

pub(super) fn point(model: &Matrix, value: [f32; 3]) -> [f32; 3] {
    let rotated = vector(model, value);
    std::array::from_fn(|axis| rotated[axis] + model[3][axis])
}

/// Negative if the model mirrors.
pub(super) fn determinant(model: &Matrix) -> f64 {
    let [a, b, c] = [0, 1, 2].map(|axis| {
        let [x, y, z, _] = model[axis].map(f64::from);
        [x, y, z]
    });
    a[0] * (b[1] * c[2] - b[2] * c[1])
        + a[1] * (b[2] * c[0] - b[0] * c[2])
        + a[2] * (b[0] * c[1] - b[1] * c[0])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trail_system() -> ParticleSystem {
        let mut system = super::super::tests::system();
        system.trail = Some(wlr_content::ParticleTrail {
            length: 0.02,
            min_length: 0.,
            max_length: 5.,
        });
        system.placement.worldspace = true;
        system
    }

    fn rotated_model(scale_x: f32) -> Matrix {
        // Authored Z rotation -0.192 rad becomes +0.192 in simulation space.
        let (sin, cos) = 0.192_f32.sin_cos();
        [
            [scale_x * cos, scale_x * sin, 0., 0.],
            [-3. * sin, 3. * cos, 0., 0.],
            [0., 0., 1., 0.],
            [10., 20., 7., 1.],
        ]
    }

    #[test]
    fn worldspace_old_birth_keeps_affine_new_birth_uses_current_and_gravity_is_scene_axis() {
        let mut system = trail_system();
        system.placement.model = [
            [0., 2., 0., 0.],
            [-3., 0., 0., 0.],
            [0., 0., 1., 0.],
            [10., 20., 0., 1.],
        ];
        system.rate = 2.;
        system.max_count = 16;
        system.lifetime = [4.; 2];
        system.velocity_min = [2., 0., 0.];
        system.velocity_max = system.velocity_min;
        system.gravity = [0., 2., 0.];
        let mut simulation = Simulation::new(&system, SEED).unwrap();
        let before = simulation.snapshot(Duration::from_millis(500)).unwrap();
        assert_eq!(before.len(), 1);
        assert_eq!(before[0].position_size[..3], [10., 20., 0.]);
        let moved = [
            [1., 0., 0., 0.],
            [0., 1., 0., 0.],
            [0., 0., 1., 0.],
            [100., 0., 0., 1.],
        ];
        simulation.set_model(moved).unwrap(); // The same private boundary called by preparation.
        let after = simulation.snapshot(Duration::from_secs(1)).unwrap();
        assert_eq!(after.len(), 2);
        assert_eq!(after[0].position_size[..3], [10., 21.75, 0.]);
        assert_eq!(after[1].position_size[..3], [100., 0., 0.]);
        assert_eq!(after[0].velocity[..3], [0., 3., 0.]);
        // A local-mode particle is visibly moved/rotated by the current model instead.
        system.placement.worldspace = false;
        let local = Simulation::new(&system, SEED)
            .unwrap()
            .particle(1, 0.5)
            .unwrap();
        assert_eq!(
            point(
                &moved,
                std::array::from_fn(|axis| local.position_size[axis])
            ),
            [101., -0.25, 0.]
        );
        assert_ne!(after[0].position_size[..3], [101., -0.25, 0.]);
        assert_eq!(
            after[0].color, local.color,
            "no new RNG samples or alpha changes"
        );
        assert_eq!(after[0].rotation, local.rotation);
        assert_eq!(after[0].position_size[3], local.position_size[3]);
        simulation.reset();
        simulation.set_model(system.placement.model).unwrap();
        simulation.snapshot(Duration::from_millis(500)).unwrap();
        simulation.set_model(moved).unwrap();
        assert_eq!(simulation.snapshot(Duration::from_secs(1)).unwrap(), after);
        // Exact death/birth ties release capacity before retaining the new basis.
        system.placement.worldspace = true;
        system.max_count = 1;
        system.lifetime = [0.5; 2];
        let mut tied = Simulation::new(&system, SEED).unwrap();
        tied.snapshot(Duration::from_millis(500)).unwrap();
        tied.set_model(moved).unwrap();
        let tied_frame = tied.snapshot(Duration::from_secs(1)).unwrap();
        assert_eq!(tied_frame.len(), 1);
        assert_eq!(tied_frame[0].position_size[..3], [100., 0., 0.]);
    }

    #[test]
    fn singular_basis_flattens_worldspace_trail_births_with_scene_pixel_size() {
        let mut system = trail_system();
        system.placement.model = rotated_model(0.);
        system.perspective = false;
        system.emitter_shape = ParticleEmitterShape::Sphere { distance: [10.; 2] };
        system.directions[2] = 0.;
        system.linear_drag = 4.;
        system.rate = 2.;
        let mut simulation = Simulation::new(&system, SEED).unwrap();
        simulation.set_model(system.placement.model).unwrap();
        let first = simulation.snapshot(Duration::from_millis(500)).unwrap();
        let second = simulation.snapshot(Duration::from_secs(1)).unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(second.len(), 2);
        let [along_x, along_y, _, _] = system.placement.model[1];
        // The unscaled X direction is normal to the image of the Y/Z plane.
        let normal = [along_y / 3., -along_x / 3.];
        let origin = system.placement.model[3];
        let projection = |x: f32, y: f32| x * normal[0] + y * normal[1];
        for instance in first.iter().chain(&second) {
            let [x, y, z, size] = instance.position_size;
            let [vx, vy, vz, _] = instance.velocity;
            assert!(instance.position_size.iter().all(|v| v.is_finite()));
            assert!(instance.velocity.iter().all(|v| v.is_finite()));
            assert!(projection(x - origin[0], y - origin[1]).abs() < 1e-5);
            assert!(projection(vx, vy).abs() < 1e-5);
            assert_eq!(z, origin[2]);
            assert_eq!(vz, 0.);
            assert_eq!(size, 2., "half the authored size in scene pixels");
        }
        assert_ne!(first[0].position_size[..2], origin[..2]);
    }

    #[test]
    fn worldspace_trail_matches_forward_affine_of_local_motion() {
        let mut system = trail_system();
        let model = rotated_model(2.);
        system.placement.model = model;
        system.emitter_shape = ParticleEmitterShape::Sphere { distance: [10.; 2] };
        system.velocity_min = [3., -4., 2.];
        system.velocity_max = system.velocity_min;
        system.linear_drag = 1.25;
        system.oscillation_scale = [0.8; 2];
        system.oscillation_mask = [1.; 3];
        let mut world = Simulation::new(&system, SEED).unwrap();
        system.placement.worldspace = false;
        let mut local = Simulation::new(&system, SEED).unwrap();
        for age in [Duration::ZERO, Duration::from_millis(375)] {
            let sample =
                |simulation: &mut Simulation| simulation.state_at(1, Duration::ZERO, age).unwrap();
            let world = sample(&mut world);
            let local = sample(&mut local);
            let position = point(&model, std::array::from_fn(|i| local.position_size[i]));
            let velocity = vector(&model, std::array::from_fn(|i| local.velocity[i]));
            for (actual, expected) in world.position_size[..3]
                .iter()
                .chain(&world.velocity[..3])
                .zip(position.into_iter().chain(velocity))
            {
                let tolerance = 8. * f32::EPSILON * expected.abs().max(1.);
                assert!(
                    (actual - expected).abs() <= tolerance,
                    "{actual} vs {expected}"
                );
            }
            assert_eq!(world.position_size[3], local.position_size[3]);
        }
    }

    #[test]
    fn worldspace_trail_uniform_reaches_camera_with_singular_basis() {
        let mut system = trail_system();
        system.placement.model = rotated_model(0.);
        system.placement.parallax_depth = [0.5, -0.25];
        system.placement.pivot = [100., 50.];
        system.perspective = false;
        let camera = crate::CameraState::new(crate::CameraConfig::new(0.5, 0., 1.).unwrap());
        let sample = Some(crate::SceneUv::new([0.75, 0.25]).unwrap());
        let camera = camera
            .advanced(Duration::ZERO, sample)
            .unwrap()
            .advanced(Duration::from_secs(1), sample)
            .unwrap();
        let params = make_uniform_with_atlases(&system, [200, 100], &[]).unwrap();
        let visible = rendered_uniform(
            params,
            200,
            parallax_layer(&system.placement, [200, 100]),
            Some(camera.offset()),
        )
        .unwrap();
        assert_eq!(visible.worldspace_camera, [12.5, 6.25, 0., 0.]);
        assert_eq!(visible.eye_local, [0.; 4]);
        system.placement.worldspace = false;
        assert!(make_uniform_with_atlases(&system, [200, 100], &[]).is_err());
    }

    #[test]
    fn worldspace_rejects_nonfinite_basis_at_creation_and_update() {
        let mut system = trail_system();
        system.placement.model[0][0] = f32::NAN;
        assert!(Simulation::new(&system, SEED).is_err());
        let invalid_model = system.placement.model;
        system.placement.model = rotated_model(0.);
        let mut simulation = Simulation::new(&system, SEED).unwrap();
        assert!(simulation.set_model(invalid_model).is_err());
        let frame = simulation.snapshot(Duration::from_secs(1)).unwrap();
        assert!(!frame.is_empty());
    }

    #[test]
    fn worldspace_turbulence_and_gravity_can_move_off_the_flattened_emitter() {
        let mut system = trail_system();
        system.placement.model[0][0] = 0.;
        system.placement.model[3][0] = 10.;
        system.velocity_min = [200., 0., 0.];
        system.velocity_max = system.velocity_min;
        system.gravity = [4., 0., 0.];
        system.turbulence = Some(wlr_content::ParticleTurbulence {
            speed: [100.; 2],
            phase: [0.; 2],
            scale: 0.5,
            time_scale: 0.,
            mask: [0., 1., 1.],
            audio: None,
        });
        let simulation = Simulation::new(&system, SEED).unwrap();
        let sample = simulation
            .state_at(1, Duration::ZERO, Duration::from_millis(500))
            .unwrap();
        // The authored X velocity is flattened. Only scene gravity acts on X.
        // The turbulence path integrates on a fixed grid: compare within f32 noise.
        assert!((sample.position_size[0] - 10.5).abs() < 1e-3);
        assert!((sample.velocity[0] - 2.).abs() < 1e-3);
        assert!(sample.velocity[1].abs() + sample.velocity[2].abs() > 0.);
    }
}
