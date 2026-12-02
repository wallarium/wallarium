use super::*;
use std::time::Instant;
#[path = "../../wlr-content/tests/support/local_multipass.rs"]
pub mod controls;
#[cfg(target_os = "linux")]
#[path = "../../wlr-content/tests/support/local_multipass_sampling.rs"]
pub mod sampling;

#[test]
#[ignore = "requires matched WLR_SHADER_WORKER and Vulkan GPU"]
fn bloom_reads_the_snapshot_with_the_same_output_bytes_as_the_copy() {
    let worker = controls::worker().unwrap();
    let (_fixture, mut scene) = controls::snapshot_fixture(
        &wlr_shader_worker::ShaderWorkerLauncher::new(&worker),
        Instant::now() + Duration::from_secs(30),
    )
    .unwrap();
    let settings = wlr_content::BloomSettings {
        strength: 0.4,
        threshold: 0.2,
    };
    scene.bloom = Some(settings);
    let sizes = [[scene.width, scene.height], [7, 7]];
    let placement = Placement::new(Fit::Cover, [0.25, 0.5]).unwrap();
    let gpu = Gpu::new(Gpu::instance(), None).expect("Vulkan GPU required");
    let format = wgpu::TextureFormat::Bgra8Unorm;

    let render = |force_copy| -> [Vec<u8>; 2] {
        let mut renderer = SceneRenderer::new(&gpu, &scene, format).unwrap();
        assert!(renderer.snapshot.is_some());
        if force_copy {
            renderer.force_bloom_snapshot_copy(&gpu, settings);
        }
        assert_eq!(
            renderer
                .bloom
                .as_ref()
                .unwrap()
                .composition_view()
                .is_some(),
            force_copy,
            "only the copy path needs a separate bloom composition target"
        );
        renderer.set_placement(placement);
        let publication = renderer.produce(&gpu, Duration::ZERO).unwrap();
        let camera = renderer.camera_offset();
        let outputs =
            sizes.map(|[width, height]| ImageTarget::new(&gpu, width, height, format).unwrap());
        for output in &outputs {
            renderer
                .compose_current(&gpu, &output.texture, camera, publication)
                .unwrap();
        }
        let stats = renderer.production_statistics().unwrap();
        assert_eq!(
            stats.compositions,
            if force_copy { 2 } else { 1 },
            "force_copy={force_copy}"
        );
        assert_eq!((stats.bloom_processings, stats.outputs), (1, 2));
        std::array::from_fn(|index| readback(&gpu, &outputs[index], sizes[index]).unwrap())
    };

    let direct = render(false);
    let copied = render(true);
    for ((size, direct), copied) in sizes.into_iter().zip(direct).zip(copied) {
        assert_eq!(direct, copied, "bloom output at {size:?}");
    }
}

#[test]
fn opaque_prefix_masks_cover_both_compositor_paths() {
    let writes = prefix_color_writes();
    assert!(!writes.contains(wgpu::ColorWrites::ALPHA));
    for channel in [
        wgpu::ColorWrites::RED,
        wgpu::ColorWrites::GREEN,
        wgpu::ColorWrites::BLUE,
    ] {
        assert!(writes.contains(channel));
    }
}

#[test]
#[ignore = "requires matched WLR_SHADER_WORKER and Vulkan GPU; explicit canonical scene snapshot gate"]
fn canonical_prefix_bgra_particle_order_edges_and_identity_are_exact() {
    use wlr_content::{ImageSource, PassTexture, SceneDraw};
    let worker = controls::worker().unwrap();
    let (_fixture, mut scene) = controls::snapshot_fixture(
        &wlr_shader_worker::ShaderWorkerLauncher::new(&worker),
        Instant::now() + Duration::from_secs(30),
    )
    .unwrap();
    let mut particle = particles::layer_test_system();
    particle.perspective = false;
    particle.max_count = 1;
    particle.rate = 1.0;
    particle.start_time = 1.0;
    particle.lifetime = [100.0; 2];
    particle.fade_in = 0.0;
    particle.fade_out = 0.0;
    particle.velocity_min = [0.0; 3];
    particle.velocity_max = [0.0; 3];
    // Simulation stores authored size*.5; the vertex quad spans stored w.
    // Authored2 -> w1 -> centered one-logical-pixel coverage, not a2px sprite.
    particle.size = [2.0; 2];
    // Emitter origins are Y-up scene units (decision
    // `particles/ortho-center-mirror-once`): +0.5 above the centre of the
    // 4x2 scene is raster row 0, column 1. Simulation keeps CParticle's
    // Y-flipped space; the orthographic vertex stage mirrors the centre back.
    particle.emitter_origin = [-0.5, 0.5, 0.0];
    particle.color_min = [0.0, 0.0, 64.0 / 255.0];
    particle.color_max = particle.color_min;
    let samples = particles::layer_test_snapshot(&particle, Duration::ZERO).unwrap();
    assert_eq!(samples.len(), 1);
    assert_eq!(samples[0].0, [-0.5, -0.5, 0.0, 1.0]);
    assert_eq!(samples[0].1, [0.0, 0.0, 64.0 / 255.0, 1.0]);
    scene.particles.push(particle);
    scene.draw_order = Some(vec![
        SceneDraw::Image(0),
        SceneDraw::Image(1),
        SceneDraw::Particles { start: 0, len: 1 },
        SceneDraw::Image(2),
        SceneDraw::Image(3),
    ]);
    let ImageSource::AuthoredBase(identity) = &mut scene.images[3].source else {
        unreachable!()
    };
    let PassTexture::SceneSnapshot(read) = identity.textures.get_mut(&0).unwrap() else {
        unreachable!()
    };
    read.before_draw = 4;
    // Independent source coordinates are 1,.75,.5,.25: edge clamp plus
    // three HALF-texel blends distinguish nearest from linear. Right-edge source
    // alpha17/33 is sampled, so unprotected prefix alpha changes the oracle.
    // Source RGB multiples8 make both these means and later quarter crop exact.
    // Particle blue64 is added AFTER the first read; the later opaque strip and
    // second visible identity remain in source order.
    let expected: [[u8; 4]; 8] = [
        [120, 112, 104, 255],
        [104, 96, 152, 255],
        [72, 64, 56, 255],
        [8, 16, 24, 255],
        [248, 240, 232, 255],
        [232, 224, 216, 255],
        [200, 192, 184, 255],
        [8, 16, 24, 255],
    ];
    let gpu = Gpu::new(Gpu::instance(), None).expect("Vulkan GPU required");
    let mut renderer = SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Bgra8Unorm).unwrap();
    for time in [Duration::ZERO, Duration::from_millis(375)] {
        let native = ImageTarget::new(&gpu, 4, 2, wgpu::TextureFormat::Bgra8Unorm).unwrap();
        let square = ImageTarget::new(&gpu, 4, 4, wgpu::TextureFormat::Bgra8Unorm).unwrap();
        {
            let publication = renderer.produce(&gpu, time).unwrap();
            let stats = renderer.production_statistics().unwrap();
            assert_eq!(
                (
                    stats.productions,
                    stats.effect_passes,
                    stats.particle_snapshots
                ),
                (1, 2, 1),
                "BOTH visible snapshot base passes execute; one particle update per shared frame"
            );
            let camera = renderer.camera_offset();
            for target in [&native, &square] {
                renderer
                    .compose_current(&gpu, &target.texture, camera, publication)
                    .unwrap();
            }
            let stats = renderer.production_statistics().unwrap();
            assert_eq!(
                (
                    stats.productions,
                    stats.particle_snapshots,
                    stats.outputs,
                    stats.compositions
                ),
                (1, 1, 2, 3)
            );
        }
        let decode = |target: &ImageTarget, size| {
            let mut bytes = readback(&gpu, target, size).unwrap();
            for pixel in bytes.as_chunks_mut::<4>().0 {
                pixel.swap(0, 2);
            }
            bytes
        };
        let actual = decode(&native, [4, 2]);
        assert_eq!(
            actual,
            expected.into_iter().flatten().collect::<Vec<_>>(),
            "RGBA prefix/particle pipeline with BGRA output, repeat frame preserves opaque alpha"
        );
        let cropped = decode(&square, [4, 4]);
        // Independent bilinear samples after scene composition. Cover scale is
        // (2,1): x=.3125,.4375,.5625,.6875; y=.125,.375,.625,.875.
        let mut crop_expected = Vec::new();
        for (lo_y, hi_y, fy) in [(0, 0, 0.0), (0, 1, 0.25), (0, 1, 0.75), (1, 1, 0.0)] {
            for (lo_x, hi_x, fx) in [(0, 1, 0.75), (1, 2, 0.25), (1, 2, 0.75), (2, 3, 0.25)] {
                for channel in 0..4 {
                    let row = |y: usize| {
                        expected[y * 4 + lo_x][channel] as f32 * (1.0 - fx)
                            + expected[y * 4 + hi_x][channel] as f32 * fx
                    };
                    crop_expected.push((row(lo_y) * (1.0 - fy) + row(hi_y) * fy).round() as u8);
                }
            }
        }
        assert_eq!(
            cropped, crop_expected,
            "compose ordered logical scene before output crop"
        );
    }
    // A live but zero-blue particle must differ from the immutable literal
    // oracle: top col1 contains blue152 only with the intended blue64 draw.
    scene.particles[0].color_min = [0.0; 3];
    scene.particles[0].color_max = [0.0; 3];
    let mut no_blue = SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Bgra8Unorm).unwrap();
    assert_ne!(
        no_blue.capture(&gpu, [4, 2], Duration::ZERO, 0).unwrap(),
        expected.into_iter().flatten().collect::<Vec<_>>(),
        "nonempty particle raster must contribute blue64"
    );
    scene.particles[0].color_min = [0.0, 0.0, 64.0 / 255.0];
    scene.particles[0].color_max = scene.particles[0].color_min;
    // Moving particle before the first consumer must produce a DIFFERENT stored
    // prefix: its blue becomes red under BGR, not post-consumer blue.
    scene.draw_order.as_mut().unwrap().swap(1, 2);
    let ImageSource::AuthoredBase(first) = &mut scene.images[1].source else {
        unreachable!()
    };
    let PassTexture::SceneSnapshot(read) = first.textures.get_mut(&0).unwrap() else {
        unreachable!()
    };
    read.before_draw = 2;
    let mut changed = SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Bgra8Unorm).unwrap();
    assert_ne!(
        changed.capture(&gpu, [4, 2], Duration::ZERO, 0).unwrap(),
        expected.into_iter().flatten().collect::<Vec<_>>(),
        "authored ordering must affect the unchanged oracle"
    );
}
