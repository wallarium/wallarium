use std::time::Duration;

use wlr_content::{PreparedAtlas, Scene, SceneDraw};

use crate::{Gpu, SceneRenderer};

const PAGE_SIDE: u32 = 16;
const FRAME_SIDE: u32 = 8;

fn rotated_frame_tex() -> Vec<u8> {
    let mut tex = b"TEXV0005\0TEXI0001\0".to_vec();
    // RGBA8888, TEXS atlas with nearest filtering and clamped UVs.
    for word in [0, 7, PAGE_SIDE, PAGE_SIDE, PAGE_SIDE, PAGE_SIDE, 0] {
        tex.extend(word.to_le_bytes());
    }
    tex.extend(b"TEXB0002\0");
    let bytes = PAGE_SIDE * PAGE_SIDE * 4;
    for word in [1, 1, PAGE_SIDE, PAGE_SIDE, 0, bytes, bytes] {
        tex.extend(word.to_le_bytes());
    }
    // The logical top-left quadrant is red in frame 0 and green in frame 1.
    // The green quadrant is at the physical bottom-left of its rotated cell.
    for y in 0..PAGE_SIDE {
        for x in 0..PAGE_SIDE {
            let pixel = if x < FRAME_SIDE / 2 && y < FRAME_SIDE / 2 {
                [255, 0, 0, 255]
            } else if (FRAME_SIDE..FRAME_SIDE + FRAME_SIDE / 2).contains(&x)
                && (FRAME_SIDE / 2..FRAME_SIDE).contains(&y)
            {
                [0, 255, 0, 255]
            } else {
                [0, 0, 0, 255]
            };
            tex.extend(pixel);
        }
    }
    tex.extend(b"TEXS0003\0");
    for word in [2, FRAME_SIDE, FRAME_SIDE] {
        tex.extend(word.to_le_bytes());
    }
    let side = FRAME_SIDE as f32;
    // Duration, origin, then stored order width1, width2, height2, height1.
    for frame in [
        [0.5, 0., 0., side, 0., 0., side],
        [0.5, side, side, 0., side, -side, 0.],
    ] {
        tex.extend(0_u32.to_le_bytes()); // Both frames are on page zero.
        for value in frame {
            tex.extend(value.to_le_bytes());
        }
    }
    tex
}

#[test]
#[ignore = "requires a GPU adapter for offscreen particle frame blending"]
fn capture_blends_the_correct_texels_of_adjacent_rotated_frames() {
    let (texture, atlas) = PreparedAtlas::single_from_tex_for_test(&rotated_frame_tex())
        .expect("decode the synthetic RGBA8888 TEXS atlas");
    let mut system = super::tests::system();
    system.texture = texture;
    system.perspective = false;
    system.max_count = 1;
    system.rate = 1.;
    system.lifetime = [1.; 2];
    system.size = [2. * FRAME_SIDE as f32; 2];
    system.velocity_min = [0.; 3];
    system.velocity_max = [0.; 3];
    system.fade_in = 0.;

    let scene = Scene {
        draw_order: Some(vec![SceneDraw::Particles { start: 0, len: 1 }]),
        parallax: None,
        camera_zoom: wlr_content::CameraZoom::ONE,
        shake: None,
        width: PAGE_SIDE,
        height: PAGE_SIDE,
        clear_color: [0., 0., 0., 1.],
        images: vec![],
        particles: vec![system],
        particle_atlases: vec![atlas],
        sounds: vec![],
        property_animations: Vec::new(),
        property_modules: vec![],
        bloom: None,
    };
    let gpu = Gpu::new(Gpu::instance(), None).expect("offscreen frame blending GPU");
    let mut renderer = SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm)
        .expect("prepare the single-particle atlas scene");
    // The first particle is born at 1 s. At 1.25 s its frame position is 0.5.
    let pixels = renderer
        .capture(&gpu, [PAGE_SIDE; 2], Duration::from_millis(1250), 0)
        .expect("capture the particle at half blend");

    // Pixel (6, 5) of the centred 8x8 sprite has local UV (2.5/8, 1.5/8).
    // Its frame texels are (2, 1) and (9, 5). The old basis lands at (10, 9),
    // in the black area beneath the second frame.
    let offset = ((5 * PAGE_SIDE + 6) * 4) as usize;
    let actual = &pixels[offset..offset + 4];
    let expected = [128, 128, 0, 255];
    assert!(
        actual
            .iter()
            .zip(expected)
            .all(|(channel, expected)| channel.abs_diff(expected) <= 1),
        "pixel (6, 5) is {actual:?}, expected the half blend {expected:?}"
    );
}
