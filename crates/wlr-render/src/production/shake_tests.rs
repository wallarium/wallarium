//! One focused output-pose differential; reference geometry moves by literals.
use super::*;
use std::time::Duration;
use wlr_content::{
    BlendMode, CameraShake, DecodedImage, ImageSource, ParticleSizeChange, Scene, SceneImage,
};

const SHIFT: [f64; 2] = [8., 7.391036260090294]; // A8, r0, s1, camera t=.25.
fn scene(translated: bool, shake: bool) -> Scene {
    let mut fog = crate::particles::layer_test_system();
    fog.perspective = false;
    fog.max_count = 1;
    fog.rate = 1.;
    fog.start_time = 1.;
    fog.fade_in = 0.;
    fog.fade_out = 1.;
    fog.size = [16.; 2];
    fog.velocity_min = [4., 0., 0.];
    fog.velocity_max = fog.velocity_min;
    fog.color_min = [0., 1., 0.];
    fog.color_max = fog.color_min;
    fog.alpha_multiplier = 0.5;
    fog.placement.model[3] = [12., -12., 0., 1.];
    let mut sparkle = crate::particles::layer_test_system();
    sparkle.perspective = false;
    sparkle.max_count = 1;
    sparkle.rate = 1.;
    sparkle.start_time = 1.;
    sparkle.fade_in = 0.;
    sparkle.fade_out = 1.;
    sparkle.size = [16.; 2];
    sparkle.velocity_min = [-4., 0., 0.];
    sparkle.velocity_max = sparkle.velocity_min;
    sparkle.color_min = [0., 0., 1.];
    sparkle.color_max = sparkle.color_min;
    sparkle.placement.model[0][0] = -1.;
    sparkle.placement.model[1][1] = -1.;
    sparkle.placement.model[3] = [-12., 10., 0., 1.];
    sparkle.size_changes = vec![ParticleSizeChange {
        start_time: 0.,
        end_time: 1.,
        start_value: 0.5,
        end_value: 1.,
    }];
    let mut scene = Scene {
        width: 64,
        height: 64,
        clear_color: [0., 0., 0., 1.],
        draw_order: None,
        parallax: None,
        shake: shake.then_some(CameraShake {
            amplitude: 8.,
            roughness: 0.,
            speed: 1.,
        }),
        bloom: None,
        particle_atlases: vec![],
        sounds: vec![],
        property_animations: Vec::new(),
        property_modules: vec![],
        particles: vec![fog, sparkle],
        images: vec![SceneImage {
            initially_visible: true,
            source: ImageSource::Texture(DecodedImage {
                width: 1,
                height: 1,
                rgba: vec![255, 0, 0, 255],
            }),
            origin: [12., 12., 0.],
            size: [6., 6.],
            scale: [1.; 3],
            angles: [0.; 3],
            color: [1.; 4],
            parallax_depth: [0.; 2],
            perspective: false,
            blend_mode: BlendMode::Opaque,
            color_blend_mode: None,
            effects: vec![],
            puppet: None,
            mesh: None,
        }],
    };
    if translated {
        // Independent reference: change the three source geometries themselves.
        // No camera evaluator, RasterPose or production projection helper is used.
        for (axis, shift) in SHIFT.into_iter().enumerate() {
            scene.images[0].origin[axis] += shift as f32;
            for system in &mut scene.particles {
                system.placement.model[3][axis] += shift as f32;
            }
        }
    }
    scene
}
fn frame(
    gpu: &Gpu,
    renderer: &mut SceneRenderer,
    time: Duration,
    size: [u32; 2],
    held: bool,
) -> Vec<u8> {
    let target =
        crate::ImageTarget::new(gpu, size[0], size[1], wgpu::TextureFormat::Rgba8Unorm).unwrap();
    let publication = renderer.produce(gpu, time).unwrap();
    if held {
        renderer
            .production
            .as_mut()
            .expect("successful production")
            .shake_delta = SHIFT;
    }
    renderer
        .compose_current(gpu, &target.texture, renderer.camera_offset(), publication)
        .unwrap();
    let stats = renderer.production_statistics().unwrap();
    assert_eq!(stats.productions, 1);
    assert_eq!(stats.compositions, 1);
    assert_eq!(stats.particle_snapshots, 2);
    crate::readback(gpu, &target, size).unwrap()
}
#[test]
#[ignore = "central bounded Vulkan mixed image/particle shake differential"]
fn local_sprite_and_image_shake_share_one_held_raster_pose_gpu() {
    let folder = std::path::PathBuf::from(
        std::env::var_os("WLR_CAM03_PARTICLE_OUTPUT").expect("private evidence folder"),
    );
    std::fs::create_dir_all(&folder).unwrap();
    let gpu = Gpu::new(Gpu::instance(), None).unwrap();
    for size in [[64, 64], [96, 64]] {
        let mut actual =
            SceneRenderer::new(&gpu, &scene(false, true), wgpu::TextureFormat::Rgba8Unorm).unwrap();
        let mut reference =
            SceneRenderer::new(&gpu, &scene(true, false), wgpu::TextureFormat::Rgba8Unorm).unwrap();
        let mut neutral =
            SceneRenderer::new(&gpu, &scene(false, false), wgpu::TextureFormat::Rgba8Unorm)
                .unwrap();
        let mut previous: Option<Vec<u8>> = None;
        for (label, seconds, held) in [
            ("quarter", 0.25, false),
            ("three-quarter-held-camera", 0.75, true),
        ] {
            let time = Duration::from_secs_f64(seconds);
            let pixels = frame(&gpu, &mut actual, time, size, held);
            let expected = frame(&gpu, &mut reference, time, size, false);
            let unshaken = frame(&gpu, &mut neutral, time, size, false);
            for (suffix, bytes) in [
                ("actual", &pixels),
                ("literal-reference", &expected),
                ("unshaken", &unshaken),
            ] {
                std::fs::write(
                    folder.join(format!("{}x{}-{label}-{suffix}.rgba", size[0], size[1])),
                    bytes,
                )
                .unwrap();
            }
            assert!(
                pixels
                    .iter()
                    .zip(&expected)
                    .all(|(a, b)| a.abs_diff(*b) <= 1),
                "literal geometry translation at {label}, {size:?}"
            );
            for channel in [0, 1, 2] {
                let selected = |bytes: &[u8]| {
                    bytes
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .enumerate()
                        .filter(|(_, p)| p[channel] > 16)
                        .map(|(i, _)| i)
                        .collect::<Vec<_>>()
                };
                let shifted = selected(&pixels);
                assert!(!shifted.is_empty(), "missing geometry channel{channel}");
                assert_ne!(
                    shifted,
                    selected(&unshaken),
                    "unshifted geometry channel{channel}"
                );
            }
            assert_eq!(
                pixels,
                frame(&gpu, &mut actual, time, size, held),
                "same source/camera timestamp"
            );
            if let Some(prior) = previous {
                for channel in [1, 2] {
                    let selected = |bytes: &[u8]| {
                        bytes
                            .as_chunks::<4>()
                            .0
                            .iter()
                            .enumerate()
                            .filter(|(_, p)| p[channel] > 16)
                            .map(|(i, _)| i)
                            .collect::<Vec<_>>()
                    };
                    assert_ne!(
                        selected(&pixels),
                        selected(&prior),
                        "particle authored motion channel{channel} while camera pose is held"
                    );
                }
            }
            previous = Some(pixels);
        }
    }
}
