//! Puppet composite: the skinned mesh, not the quad, reaches the scene.
use std::{sync::Arc, time::Duration};

use wlr_content::{
    BlendMode, DecodedImage, ImagePuppet, ImageSource, PuppetLayer, PuppetParse, Scene, SceneImage,
};

/// A 16x16 square (local pixels, centered) on one root bone; clip 1 moves the
/// root +16 px in X at 1 s and back at 2 s.
fn square_mdl() -> Vec<u8> {
    let mut b = Vec::new();
    let string = |b: &mut Vec<u8>, s: &str| {
        b.extend_from_slice(s.as_bytes());
        b.push(0);
    };
    let f = |b: &mut Vec<u8>, values: &[f32]| {
        values
            .iter()
            .for_each(|v| b.extend_from_slice(&v.to_le_bytes()))
    };
    string(&mut b, "MDLV0013");
    b.extend_from_slice(&0x0180_0009u32.to_le_bytes());
    b.extend_from_slice(&[1, 0, 0, 0, 1, 0, 0, 0]);
    string(&mut b, "materials/square.json");
    b.extend_from_slice(&0u32.to_le_bytes());
    b.extend_from_slice(&(4u32 * 52).to_le_bytes());
    for (x, y) in [(-8.0, -8.0), (8.0, -8.0), (8.0, 8.0), (-8.0, 8.0)] {
        f(&mut b, &[x, y, 0.0]);
        b.extend_from_slice(&[0; 16]);
        f(&mut b, &[1.0, 0.0, 0.0, 0.0]);
        // Image 32x32: u = x/32 + 0.5, v = 0.5 - y/32.
        f(&mut b, &[x / 32.0 + 0.5, 0.5 - y / 32.0]);
    }
    b.extend_from_slice(&12u32.to_le_bytes());
    for index in [0u16, 1, 2, 0, 2, 3] {
        b.extend_from_slice(&index.to_le_bytes());
    }
    string(&mut b, "MDLS0001");
    b.extend_from_slice(&0u32.to_le_bytes());
    b.extend_from_slice(&1u16.to_le_bytes());
    b.extend_from_slice(&0u16.to_le_bytes());
    string(&mut b, "root");
    b.extend_from_slice(&1i32.to_le_bytes());
    b.extend_from_slice(&u32::MAX.to_le_bytes());
    b.extend_from_slice(&64u32.to_le_bytes());
    f(
        &mut b,
        &[
            1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1.,
        ],
    );
    string(&mut b, "");
    string(&mut b, "MDLA0001");
    b.extend_from_slice(&0u32.to_le_bytes());
    b.extend_from_slice(&1u32.to_le_bytes());
    b.extend_from_slice(&1i32.to_le_bytes());
    b.extend_from_slice(&0i32.to_le_bytes());
    string(&mut b, "Move");
    string(&mut b, "loop");
    f(&mut b, &[1.0]);
    b.extend_from_slice(&2i32.to_le_bytes());
    b.extend_from_slice(&0i32.to_le_bytes());
    b.extend_from_slice(&1u32.to_le_bytes());
    b.extend_from_slice(&0i32.to_le_bytes());
    b.extend_from_slice(&(3u32 * 36).to_le_bytes());
    for x in [0.0, 16.0, 0.0] {
        f(&mut b, &[x, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 1.0, 1.0]);
    }
    b.extend_from_slice(&0u32.to_le_bytes());
    b
}

fn scene(layers: Vec<PuppetLayer>) -> Scene {
    let PuppetParse::Model(model) =
        wlr_content::parse_puppet("square.mdl", &square_mdl()).expect("synthetic puppet parses")
    else {
        panic!("synthetic puppet has a skeleton");
    };
    Scene {
        width: 64,
        height: 64,
        clear_color: [0., 0., 0., 1.],
        images: vec![SceneImage {
            pivot: [0.; 2],
            initially_visible: true,
            source: ImageSource::Texture(DecodedImage {
                width: 1,
                height: 1,
                rgba: vec![255; 4],
            }),
            origin: [32., 32., 0.],
            parallax_depth: [0.; 2],
            perspective: false,
            size: [32., 32.],
            scale: [1.; 3],
            angles: [0.; 3],
            color: [1.; 4],
            blend_mode: BlendMode::Translucent,
            color_blend_mode: None,
            effects: Vec::new(),
            puppet: Some(ImagePuppet::new(Arc::new(model), layers)),
            mesh: None,
        }],
        draw_order: None,
        particles: Vec::new(),
        particle_atlases: Vec::new(),
        sounds: Vec::new(),
        property_animations: Vec::new(),
        property_modules: Vec::new(),
        bloom: None,
        parallax: None,
        camera_zoom: wlr_content::CameraZoom::ONE,
        shake: None,
    }
}

/// Columns `[start, start + 16)` of rows 24..40 are white, everything else black.
fn assert_square_at(pixels: &[u8], start: usize) {
    for row in 0..64usize {
        for col in 0..64usize {
            let inside = (24..40).contains(&row) && (start..start + 16).contains(&col);
            let at = (row * 64 + col) * 4;
            let expected: [u8; 4] = if inside { [255; 4] } else { [0, 0, 0, 255] };
            assert_eq!(&pixels[at..at + 4], &expected, "pixel {col},{row}");
        }
    }
}

#[test]
#[ignore = "explicit Vulkan offscreen gate; run through central runner"]
fn puppet_mesh_replaces_the_quad_and_follows_its_animation_gpu() {
    let gpu = crate::Gpu::new(crate::Gpu::instance(), None).unwrap();
    let still = scene(Vec::new());
    let mut renderer =
        crate::SceneRenderer::new(&gpu, &still, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    assert!(!renderer.has_animated_images());
    // The 32x32 layer quad would cover columns 16..48; only the mesh is drawn.
    assert_square_at(
        &renderer.capture(&gpu, [64, 64], Duration::ZERO, 0).unwrap(),
        24,
    );

    let moving = scene(vec![PuppetLayer {
        animation: 0,
        rate: 1.0,
        blend: 1.0,
        additive: false,
    }]);
    let mut renderer =
        crate::SceneRenderer::new(&gpu, &moving, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    assert!(renderer.has_animated_images());
    assert_square_at(
        &renderer.capture(&gpu, [64, 64], Duration::ZERO, 0).unwrap(),
        24,
    );
    assert_square_at(
        &renderer
            .capture(&gpu, [64, 64], Duration::from_millis(500), 0)
            .unwrap(),
        32,
    );
    assert_square_at(
        &renderer
            .capture(&gpu, [64, 64], Duration::from_secs(1), 0)
            .unwrap(),
        40,
    );
    // Loop: 2.5 s is 0.5 s again.
    assert_square_at(
        &renderer
            .capture(&gpu, [64, 64], Duration::from_millis(2500), 0)
            .unwrap(),
        32,
    );
}
