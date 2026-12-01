//! Uniform dependency oracle: input pixels stay dynamic while parameters reuse.
use super::*;
use crate::scene_snapshot_tests::controls;
use std::time::{Duration, Instant};
use wlr_content::{Godrays, ImageSource, SceneImage, Tint};

#[test]
#[ignore = "central GPU appointment; matched WLR_SHADER_WORKER and fresh WLR_NATIVE_UNIFORM_EVIDENCE"]
fn native_uniform_reuse_preserves_dynamic_chain_history_and_particles() {
    let root = std::path::PathBuf::from(
        std::env::var_os("WLR_NATIVE_UNIFORM_EVIDENCE").expect("fresh evidence path"),
    );
    controls::directory(&root).unwrap();
    let worker =
        std::path::PathBuf::from(std::env::var_os("WLR_SHADER_WORKER").expect("matched worker"));
    let (_fixture, mut scene) = controls::history_fixture(
        &wlr_shader_worker::ShaderWorkerLauncher::new(&worker),
        Instant::now() + Duration::from_secs(40),
        None,
    )
    .unwrap();
    let index = scene.images.len();
    let module = wlr_content::PropertyModule::tint_color(
        wlr_content::PropertyIdentity {
            object_index: index as u64,
            effect_index: 1,
            pass_index: 0,
        },
        Vec3Target::TintColor {
            image: index,
            effect: 1,
        },
        "export function update(v) { return v; }".into(),
        [0.25, 0.5, 0.75],
    )
    .unwrap();
    let slot = module.slot;
    let pixels = [
        32u8, 64, 128, 255, 128, 32, 64, 255, 64, 128, 32, 255, 160, 80, 16, 255,
    ]
    .repeat(2);
    scene.images.push(SceneImage {
        initially_visible: true,
        source: ImageSource::Texture(DecodedImage {
            width: 4,
            height: 2,
            rgba: pixels,
        }),
        origin: [2., 1., 0.],
        parallax_depth: [0.; 2],
        perspective: false,
        size: [4., 2.],
        scale: [1.; 3],
        angles: [0.; 3],
        color: [1.; 4],
        blend_mode: BlendMode::Opaque,
        color_blend_mode: None,
        effects: vec![
            ImageEffect::Godrays(Godrays {
                mask: None,
                direction: None,
                noise: DecodedImage {
                    width: 2,
                    height: 2,
                    rgba: vec![
                        0, 23, 81, 255, 255, 47, 29, 255, 64, 93, 51, 255, 192, 11, 73, 255,
                    ],
                }
                .into(),
                noise_amount: 1.,
                noise_scale: 1.,
                noise_smoothness: 0.25,
                noise_speed: 0.7,
                threshold: 0.,
                center: [0.2, 0.7],
                color: [0.5, 0.75, 1.],
                intensity: 0.8,
                length: 0.5,
                blur_scale: [0.68; 2],
                samples: 30,
                kernel: 0,
                blend_mode: 7,
            }),
            ImageEffect::Tint(Tint {
                mask: None,
                alpha: 0.25,
                color: [0.25, 0.5, 0.75],
                slot: Some(slot),
                enabled: true,
                blend_mode: 0,
            }),
        ],
        puppet: None,
        mesh: None,
    });
    scene.property_modules.push(module);
    let start = scene.particles.len();
    let mut particle = crate::particles::layer_test_system();
    particle.perspective = false;
    particle.max_count = 1;
    particle.rate = 1.;
    particle.lifetime = [4.; 2];
    particle.placement.model[3][0] = 1000.;
    particle.placement.model[3][1] = 1000.;
    scene.particles.push(particle);
    let order = scene
        .draw_order
        .as_mut()
        .expect("explicit history fixture order");
    order.push(wlr_content::SceneDraw::Image(index));
    order.push(wlr_content::SceneDraw::Particles { start, len: 1 });
    let gpu = Gpu::new(Gpu::instance(), None).unwrap();
    let mut cached = SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    let mut baseline = SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    for pass in &mut baseline.images[index].passes {
        let PreparedPass::Native(pass) = pass else {
            panic!("native fixture")
        };
        // Independent old behavior: every native buffer is written every production.
        pass.uploads = native_uniforms::State::initialized(native_uniforms::Dependency::Time);
    }
    let counts = |renderer: &SceneRenderer| -> Vec<Option<u64>> {
        renderer.images[index]
            .passes
            .iter()
            .map(|pass| {
                let PreparedPass::Native(pass) = pass else {
                    panic!("native fixture")
                };
                pass.uploads.queue_writes
            })
            .collect()
    };
    assert_eq!(
        counts(&cached),
        vec![Some(0); 6],
        "mapped initialization is not Queue::write_buffer"
    );
    assert_eq!(counts(&baseline), vec![Some(0); 6]);
    let small = ImageTarget::new(&gpu, 4, 2, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    let large = ImageTarget::new(&gpu, 8, 4, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    let uploads = cached.source_upload_count();
    let mut first = None;
    let mut metrics = String::new();
    for (step, seconds) in [0, 1, 1, 2].into_iter().enumerate() {
        if step == 2 {
            let before = counts(&cached);
            assert!(cached.set_vec3(slot, [f32::NAN, 0., 0.]).is_err());
            cached.set_vec3(slot, [0.25, 0.5, 0.75]).unwrap();
            baseline.set_vec3(slot, [0.25, 0.5, 0.75]).unwrap();
            assert_eq!(
                counts(&cached),
                before,
                "no-op/rejected writes never upload"
            );
        }
        if step == 3 {
            cached.set_vec3(slot, [0.75, 0.25, 0.5]).unwrap();
            baseline.set_vec3(slot, [0.75, 0.25, 0.5]).unwrap();
        }
        let mut comparison = Vec::new();
        for (optimized, renderer) in [(true, &mut cached), (false, &mut baseline)] {
            let stats = renderer
                .produce_into(&gpu, Duration::from_secs(seconds), &[&small, &large])
                .unwrap();
            assert_eq!(
                stats.effect_passes, 12,
                "uniform reuse never skips dynamic upstream/descendant draws"
            );
            assert_eq!(stats.particle_snapshots, 1);
            assert_eq!(stats.outputs, 2);
            assert_eq!(stats.productions, 1);
            metrics.push_str(&format!(
                "step={step} optimized={optimized} stats={stats:?} queue_writes={:?}\n",
                counts(renderer)
            ));
            for (label, target, size) in [("small", &small, [4, 2]), ("large", &large, [8, 4])] {
                let pixels = readback(&gpu, target, size).unwrap();
                controls::write_new(
                    &root.join(format!("{step}-{optimized}-{label}.rgba")),
                    &pixels,
                )
                .unwrap();
                if optimized {
                    comparison.push(pixels);
                } else {
                    assert_eq!(
                        pixels,
                        comparison.remove(0),
                        "same pixels across time/material/output size"
                    );
                }
            }
        }
        assert_eq!(
            counts(&cached),
            vec![
                Some(step as u64 + 1),
                Some(0),
                Some(0),
                Some(0),
                Some(0),
                Some(u64::from(step == 3))
            ]
        );
        assert_eq!(counts(&baseline), vec![Some(step as u64 + 1); 6]);
        let pixels = readback(&gpu, &small, [4, 2]).unwrap();
        if step == 0 {
            first = Some(pixels);
        } else if step == 1 {
            assert_ne!(
                Some(pixels),
                first,
                "dynamic producer still changes downstream Tint pixels"
            );
        }
        assert_eq!(cached.history_last_time, Some(Duration::from_secs(seconds)));
        assert_eq!(cached.source_upload_count(), uploads);
        for (&a, &b) in cached.histories.iter().zip(&baseline.histories) {
            assert_eq!(
                readback(&gpu, &cached.targets[a], [2, 2]).unwrap(),
                readback(&gpu, &baseline.targets[b], [2, 2]).unwrap()
            );
        }
        if step < 2 {
            let pixel = if step == 0 {
                [64u8, 0, 0, 64]
            } else {
                [32u8, 0, 64, 96]
            };
            assert_eq!(
                readback(&gpu, &cached.targets[cached.histories[0]], [2, 2]).unwrap(),
                pixel.repeat(4)
            );
        }
    }
    controls::write_new(&root.join("uniform-writes.txt"), metrics.as_bytes()).unwrap();
}
