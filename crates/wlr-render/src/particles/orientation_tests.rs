//! Upright/fixed sprite bases in the instance's coordinate frame.
use super::*;
use wlr_content::ParticleOrientation as O;

fn rotation_z(angle: f32, scale: f32) -> [[f32; 4]; 4] {
    let (s, c) = angle.sin_cos();
    [
        [c * scale, s * scale, 0., 0.],
        [-s * scale, c * scale, 0., 0.],
        [0., 0., scale, 0.],
        [10., 20., 0., 1.],
    ]
}

fn close(a: [f32; 4], b: [f32; 4]) -> bool {
    a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-5)
}

fn placement(model: [[f32; 4]; 4], worldspace: bool) -> wlr_content::ParticlePlacement {
    wlr_content::ParticlePlacement {
        pivot: [0.; 2],
        model,
        worldspace,
        parallax_depth: [0.; 2],
    }
}

#[test]
fn screen_keeps_the_disabled_zero_basis() {
    assert_eq!(
        orientation_basis(O::Screen, &placement(rotation_z(1.0, 2.0), false)).unwrap(),
        [[0.; 4]; 3]
    );
}

#[test]
fn local_basis_rotates_with_the_system_and_world_basis_does_not() {
    // 3047405322 Rain_Splash: upright about Z with renderer Worldspace on a
    // system rotated by 3.126 rad and scaled 2.5.
    let model = rotation_z(3.126, 2.5);
    let local_placement = placement(model, false);
    let local = orientation_basis(
        O::Upright {
            axis: [0., 0., 1.],
            world: false,
        },
        &local_placement,
    )
    .unwrap();
    assert!(close(local[0], [1., 0., 0., 1.]));
    assert!(close(local[1], [0., 0., 1., 0.]));
    assert!(close(local[2], [0., -1., 0., 0.]));
    let world = orientation_basis(
        O::Upright {
            axis: [0., 0., 1.],
            world: true,
        },
        &local_placement,
    )
    .unwrap();
    // model · local-basis = scale · world-basis: the rotation is undone,
    // the system scale still sizes the sprite.
    for (column, expected) in world
        .iter()
        .zip([[1., 0., 0.], [0., 0., 1.], [0., -1., 0.]])
    {
        let mapped: [f32; 3] =
            std::array::from_fn(|row| (0..3).map(|k| model[k][row] * column[k]).sum::<f32>());
        for (value, want) in mapped.iter().zip(expected) {
            assert!((value - 2.5 * want).abs() < 1e-4, "{mapped:?}");
        }
    }
    assert_eq!(world[0][3], 1., "enabled");
    assert!(
        orientation_basis(
            O::Fixed {
                axis: [0., 0., 1.],
                world: true
            },
            &placement([[0.; 4]; 4], false),
        )
        .is_err()
    );
}

#[test]
fn worldspace_sprite_uses_scene_orientation_or_rotates_local_orientation() {
    let mut model = rotation_z(std::f32::consts::FRAC_PI_2, 2.);
    model[1] = model[1].map(|v| v * 1.5);
    let mut world_placement = placement(model, true);
    let fixed_local = O::Fixed {
        axis: [0., 0., 1.],
        world: false,
    };
    let fixed_scene = O::Fixed {
        axis: [0., 0., 1.],
        world: true,
    };
    let local = orientation_basis(fixed_local, &world_placement).unwrap();
    assert!(close(local[0], [0., 1., 0., 1.]));
    assert!(close(local[1], [-1., 0., 0., 0.]));
    assert!(close(local[2], [0., 0., 1., 0.]));
    let scene = [[1., 0., 0., 1.], [0., 1., 0., 0.], [0., 0., 1., 0.]];
    assert_eq!(
        orientation_basis(fixed_scene, &world_placement).unwrap(),
        scene
    );
    for axis in [0, 2] {
        world_placement.model = model;
        world_placement.model[axis] = [0.; 4];
        assert!(orientation_basis(fixed_local, &world_placement).is_err());
        assert_eq!(
            orientation_basis(fixed_scene, &world_placement).unwrap(),
            scene
        );
        assert_eq!(
            orientation_basis(O::Screen, &world_placement).unwrap(),
            [[0.; 4]; 3]
        );
    }
}
