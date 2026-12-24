//! What a ribbon looks like on the screen.
use super::{fireworks_tests::scene, *};

/// The top of the texture is at the newest particle and its bottom at the oldest.
#[test]
#[ignore = "requires a GPU adapter for an offscreen ribbon"]
fn a_ribbon_runs_from_the_top_of_its_texture_at_the_newest_particle() {
    let mut system = tests::system();
    system.perspective = false;
    system.fade_in = 0.;
    system.rate = 1.;
    system.lifetime = [10.; 2];
    system.size = [8.; 2];
    system.emitter_origin = [-15., 0., 0.];
    system.velocity_min = [30., 0., 0.];
    system.velocity_max = [30., 0., 0.];
    system.rope = Some(wlr_content::ParticleRope::Chain { subdivision: 1 });
    system.texture = wlr_content::ParticleTexture::Static(wlr_content::DecodedImage {
        width: 1,
        height: 2,
        rgba: [[255, 0, 0, 255], [0, 255, 0, 255]].concat(),
    });
    let scene = scene(vec![system], [64, 16]);
    let gpu = Gpu::new(Gpu::instance(), None).expect("offscreen ribbon GPU");
    let mut renderer =
        crate::SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    // Births at 1 and 2 s: the newest at x = 17, the oldest at x = 47, and one
    // segment between them.
    let pixels = renderer
        .capture(&gpu, [64, 16], Duration::from_secs(2), 0)
        .unwrap();
    let at = |x: usize| {
        let at = (8 * 64 + x) * 4;
        [pixels[at], pixels[at + 1]]
    };
    assert_eq!(at(19), [255, 0], "newest");
    assert_eq!(at(44), [0, 255], "oldest");
    assert_eq!([at(12), at(52)], [[0; 2]; 2], "beyond the ends");
}
