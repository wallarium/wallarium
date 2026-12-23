//! Sprite orientation read off real frames of a turned system: where the quad's
//! authored corner lands, for every orientation and coordinate space.
use super::*;
use wlr_content::ParticleOrientation as O;

const SIDE: u32 = 200;

/// The placement of a layer in the scene centre with these authored radians,
/// as the loader composes it: Z · Y · X in the mirrored simulation space.
fn turned(angles: [f32; 3], scale: [f32; 2]) -> [[f32; 4]; 4] {
    let (sx, cx) = (-angles[0]).sin_cos();
    let (sy, cy) = angles[1].sin_cos();
    let (sz, cz) = (-angles[2]).sin_cos();
    let rotate = |v: [f32; 3]| {
        let v = [v[0], cx * v[1] - sx * v[2], sx * v[1] + cx * v[2]];
        let v = [cy * v[0] + sy * v[2], v[1], -sy * v[0] + cy * v[2]];
        [cz * v[0] - sz * v[1], sz * v[0] + cz * v[1], v[2], 0.]
    };
    [
        rotate([scale[0], 0., 0.]),
        rotate([0., scale[1], 0.]),
        rotate([0., 0., 1.]),
        [0., 0., 0., 1.],
    ]
}

/// One 80-pixel quad: its right half red, its upper half green.
fn sprite(orientation: O, model: [[f32; 4]; 4], worldspace: bool) -> ParticleSystem {
    let mut system = super::tests::system();
    system.perspective = false;
    system.orientation = orientation;
    system.placement.model = model;
    system.placement.worldspace = worldspace;
    system.texture = wlr_content::ParticleTexture::Static(wlr_content::DecodedImage {
        width: 2,
        height: 2,
        rgba: [
            [0, 255, 0, 255],
            [255, 255, 0, 255],
            [0, 0, 255, 255],
            [255, 0, 0, 255],
        ]
        .concat(),
    });
    system.rate = 1.;
    system.max_count = 1;
    system.start_time = 1.;
    system.lifetime = [100.; 2];
    system.velocity_min = [0.; 3];
    system.velocity_max = [0.; 3];
    system.size = [80.; 2];
    system.color_min = [1.; 3];
    system.color_max = [1.; 3];
    system.fade_in = 0.;
    system
}

/// Directions (Y up, scene pixels) from the quad's centre to the middle of
/// its right (red) half and of its upper (green) half.
fn axes(gpu: &Gpu, system: ParticleSystem) -> [[f64; 2]; 2] {
    let scene = Scene {
        width: SIDE,
        height: SIDE,
        clear_color: [0., 0., 0., 1.],
        draw_order: None,
        particles: vec![system],
        images: Vec::new(),
        particle_atlases: Vec::new(),
        sounds: Vec::new(),
        property_animations: Vec::new(),
        property_modules: Vec::new(),
        bloom: None,
        parallax: None,
        camera_zoom: wlr_content::CameraZoom::ONE,
        shake: None,
    };
    let mut renderer =
        crate::SceneRenderer::new(gpu, &scene, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    let pixels = renderer.capture(gpu, [SIDE; 2], Duration::ZERO, 0).unwrap();
    [0, 1].map(|channel| {
        let (mut sum, mut weight) = ([0.; 2], 0.);
        for (index, pixel) in pixels.as_chunks::<4>().0.iter().enumerate() {
            let value = f64::from(pixel[channel]);
            sum[0] += value * ((index as u32 % SIDE) as f64 + 0.5 - 100.);
            sum[1] += value * (100. - (index as u32 / SIDE) as f64 - 0.5);
            weight += value;
        }
        assert!(weight > 0., "the quad is visible");
        sum.map(|v| v / weight)
    })
}

/// Distance of those points on an unturned quad facing the viewer.
fn reach(gpu: &Gpu) -> f64 {
    let model = turned([0.; 3], [1., 1.]);
    let [right, up] = axes(gpu, sprite(O::Screen { world: false }, model, false));
    assert!((right[0] - up[1]).abs() < 0.1 && right[1].abs() < 0.1 && up[0].abs() < 0.1);
    right[0]
}

#[track_caller]
fn assert_axes(actual: [[f64; 2]; 2], reach: f64, right: [f64; 2], up: [f64; 2]) {
    for (actual, expected) in actual.into_iter().zip([right, up]) {
        for (a, e) in actual.into_iter().zip(expected) {
            assert!(
                (a / reach - e).abs() < 0.05,
                "{:?}, expected right {right:?} up {up:?}",
                actual.map(|v| v / reach)
            );
        }
    }
}

const TURN: f32 = 0.7;

#[test]
#[ignore = "requires Vulkan; sprite orientation of a turned system"]
fn sprites_turn_with_the_system_unless_their_renderer_is_worldspace() {
    let gpu = Gpu::new(Gpu::instance(), None).expect("Vulkan GPU required");
    let reach = reach(&gpu);
    let (sin, cos) = f64::from(TURN).sin_cos();
    let fixed = |world| O::Fixed {
        axis: [0., 0., 1.],
        world,
    };
    let up = O::Upright { axis: [0., 1., 0.] };
    let model = turned([0., 0., TURN], [1., 1.]);
    for worldspace in [false, true] {
        for orientation in [O::Screen { world: false }, fixed(false), up] {
            assert_axes(
                axes(&gpu, sprite(orientation, model, worldspace)),
                reach,
                [cos, sin],
                [-sin, cos],
            );
        }
        for orientation in [O::Screen { world: true }, fixed(true), O::UprightInScene] {
            assert_axes(
                axes(&gpu, sprite(orientation, model, worldspace)),
                reach,
                [1., 0.],
                [0., 1.],
            );
        }
    }
}

/// The leaves of 2104051061: a layer turned by 120 degrees about X.
#[test]
#[ignore = "requires Vulkan; screen sprites of a tilted system"]
fn screen_sprites_of_a_tilted_system_face_the_viewer() {
    let gpu = Gpu::new(Gpu::instance(), None).expect("Vulkan GPU required");
    let reach = reach(&gpu);
    let tilt = 120_f32.to_radians();
    let (sin, cos) = f64::from(TURN).sin_cos();
    for worldspace in [false, true] {
        let screen = |angles| {
            let system = sprite(
                O::Screen { world: false },
                turned(angles, [1., 1.]),
                worldspace,
            );
            axes(&gpu, system)
        };
        assert_axes(screen([tilt, 0., 0.]), reach, [1., 0.], [0., 1.]);
        assert_axes(screen([0., tilt, 0.]), reach, [1., 0.], [0., 1.]);
        assert_axes(screen([tilt, 0., TURN]), reach, [cos, sin], [-sin, cos]);
    }
    // A mirrored layer mirrors its sprites, tilted or not.
    for angles in [[0.; 3], [0.5, 0., 0.]] {
        let model = turned(angles, [-1., 1.]);
        assert_axes(
            axes(&gpu, sprite(O::Screen { world: false }, model, false)),
            reach,
            [-1., 0.],
            [0., 1.],
        );
    }
}

#[test]
fn a_collapsed_system_has_no_orientation_to_convert() {
    let placement = |worldspace| wlr_content::ParticlePlacement {
        pivot: [0.; 2],
        model: turned([0., 0., TURN], [0., 1.]),
        worldspace,
        parallax_depth: [0.; 2],
    };
    let fixed = |world| O::Fixed {
        axis: [0., 0., 1.],
        world,
    };
    for worldspace in [false, true] {
        assert!(orientation_basis(fixed(!worldspace), &placement(worldspace)).is_err());
        assert!(orientation_basis(fixed(worldspace), &placement(worldspace)).is_ok());
        assert_eq!(
            orientation_basis(O::Screen { world: false }, &placement(worldspace)).unwrap(),
            [[0.; 4]; 3]
        );
    }
}
