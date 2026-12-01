use super::*;
use std::time::{Duration, Instant};
use wlr_content::DecodedImage;

fn rich() -> ParticleSystem {
    let mut s = super::tests::system();
    s.max_count = 64;
    s.rate = 8.;
    s.lifetime = [1., 2.];
    s.start_time = 0.;
    s.speed = 0.55;
    s.emitter_shape = ParticleEmitterShape::Sphere { distance: [1., 7.] };
    s.emitter_origin = [3., -2., 1.];
    s.directions = [0.75, 1.25, 0.5];
    s.sign = [-1., 0., 1.];
    s.velocity_min = [-2., 3., -4.];
    s.velocity_max = [5., -1., 2.];
    s.color_min = [0.2, 0.4, 0.6];
    s.color_max = [0.7, 0.8, 0.9];
    s.color_multiplier = [0.8, 0.6, 0.9];
    s.gravity = [1., -2., 3.];
    s.oscillation_frequency = [0.4, 1.3];
    s.oscillation_scale = [0.2, 1.1];
    s.oscillation_phase = [-0.3, 0.7];
    s.oscillation_mask = [1., 0.5, 0.25];
    s.size = [4., 12.];
    s.size_multiplier = 0.7;
    s.size_exponent = 1.7;
    s.rotation_min = [-0.2, 0.3, -0.4];
    s.rotation_max = [0.5, 0.7, 0.1];
    s.angular_motion = Some(ParticleAngularMotion {
        velocity_min: [-0.1, 0.2, -0.3],
        velocity_max: [0.4, 0.5, 0.2],
        acceleration: [0.2, -0.1, 0.3],
        drag: 0.,
    });
    s.alpha = Some(ParticleAlpha {
        min: 0.2,
        max: 0.8,
        exponent: 1.7,
    });
    s.alpha_multiplier = 0.69;
    s.alpha_oscillation = Some(ParticleAlphaOscillation {
        frequency: [0.4, 1.2],
        phase: [-0.2, 0.3],
        scale: [0.3, 1.],
    });
    s.size_oscillation = Some(ParticleSizeOscillation {
        frequency: [0.7, 1.3],
        phase: [-0.3, 0.2],
        scale: [0.9, 1.1],
    });
    s.color_change = Some(ParticleColorChange {
        start_time: 0.1,
        end_time: 0.9,
        start_value: [0.8, 0.5, 0.7],
        end_value: [0.3, 0.9, 0.6],
    });
    s
}
fn bytes(values: &[Instance]) -> &[u8] {
    bytemuck::cast_slice(values)
}

#[test]
fn full_instance_bytes_match_unchanged_evaluator_across_ring_replay_and_envelopes() {
    for variant in 0..4 {
        let mut s = rich();
        if variant == 1 {
            s.perspective = false;
            s.emitter_shape = ParticleEmitterShape::Box {
                distance_min: [1., 2., 0.5],
                distance_max: [4., 5., 3.],
            };
            s.sign = [0.; 3];
            s.linear_drag = 0.3;
            s.angular_motion.as_mut().unwrap().drag = 0.2;
            s.alpha_composition = ParticleAlphaComposition::OscillationThenFade;
        }
        if variant == 2 {
            s.size_oscillation = None;
            s.size_exponent = 1.;
            s.fade_in = 0.;
            s.fade_out = 1.;
            s.alpha_change = Some(wlr_content::ParticleAlphaChange {
                time: [0.3, 0.7],
                value: [0.2, 0.9],
            });
            s.alpha_composition = ParticleAlphaComposition::OscillationThenChange;
        }
        if variant == 3 {
            // Flat sphere consumes its independent unused-Z draw; this is NOT Box.
            s.perspective = false;
            s.fade_in = 0.;
            s.fade_out = 1.;
            s.alpha_change = Some(wlr_content::ParticleAlphaChange {
                time: [0.2, 0.8],
                value: [0.7, 0.3],
            });
            s.alpha_composition = ParticleAlphaComposition::ChangeThenOscillation;
            s.size_oscillation = None;
            s.size_changes = vec![
                ParticleSizeChange {
                    start_time: 0.1,
                    end_time: 0.9,
                    start_value: 0.3,
                    end_value: 1.2,
                },
                ParticleSizeChange {
                    start_time: 0.3,
                    end_time: 0.3,
                    start_value: 1.1,
                    end_value: 0.4,
                },
            ];
        }
        let mut cached = Simulation::new(&s, SEED).unwrap();
        let mut original = Simulation::new(&s, SEED).unwrap();
        original.reference_births = true;
        for birth in [1, 23, u64::MAX] {
            let lifetime = random_for_birth(SEED, birth).range(s.lifetime);
            let sample = cached.sample_birth(birth);
            for age in [
                -0.01,
                0.,
                lifetime.next_down(),
                lifetime,
                lifetime.next_up(),
            ] {
                match (
                    cached.cached_particle(&sample, age),
                    original.particle_at(birth, Duration::ZERO, age),
                ) {
                    (Some(actual), Some(expected)) => assert_eq!(
                        bytemuck::bytes_of(&actual),
                        bytemuck::bytes_of(&expected),
                        "exact birth/death age boundary"
                    ),
                    (None, None) => {}
                    _ => panic!("different admission at birth/death boundary"),
                }
            }
        }
        for millis in [
            0, 124, 125, 126, 250, 999, 1000, 1001, 1500, 1500, 2000, 2001, 100_000, 500, 0, 1500,
        ] {
            let time = Duration::from_millis(millis);
            let actual = cached.snapshot(time).unwrap();
            let expected = original.snapshot(time).unwrap();
            assert_eq!(
                bytes(&actual),
                bytes(&expected),
                "variant={variant} time={millis}; original particle_state_motion is preserved independently"
            );
            assert!(cached.birth_cache.len() <= s.max_count as usize);
        }
        // Same populated ID window is warm; no cached previous-frame motion is used.
        let before = cached.birth_work.birth_samples;
        assert_eq!(
            bytes(&cached.snapshot(Duration::from_millis(1500)).unwrap()),
            bytes(&original.snapshot(Duration::from_millis(1500)).unwrap())
        );
        assert_eq!(cached.birth_work.birth_samples, before);
        assert!(cached.birth_work.cached_evaluations > cached.birth_work.birth_samples);
        assert!(original.birth_cache.is_empty());
    }
}

#[test]
fn caller_storage_reuses_bounded_capacity_across_empty_warm_and_backward_snapshots() {
    let s = rich();
    let mut cached = Simulation::new(&s, SEED).unwrap();
    let mut original = Simulation::new(&s, SEED).unwrap();
    original.reference_births = true;
    let mut scratch = Vec::new();
    let mut retained = 0;
    for millis in [0, 1000, 1000, 0, 100_000, 500, 0, 1000] {
        let time = Duration::from_millis(millis);
        let frame = cached
            .snapshot_reusing(time, None, &mut 0, Some(scratch))
            .unwrap();
        assert_eq!(
            bytes(&frame.instances),
            bytes(&original.snapshot(time).unwrap())
        );
        assert!(frame.pages.is_empty());
        if retained != 0 {
            assert_eq!(frame.instances.capacity(), retained);
        }
        retained = frame.instances.capacity();
        scratch = frame.instances;
    }
    assert_eq!(cached.birth_work.instance_capacity_requests, 1);
    assert!(original.birth_work.instance_capacity_requests > 1);
    assert!(retained <= s.max_count as usize);
    let mut fallback = Simulation::new(&s, SEED).unwrap();
    fallback.allow_birth_cache = false;
    fallback.snapshot(Duration::from_secs(1)).unwrap();
    assert!(fallback.birth_cache.is_empty());
    let mut pooled = s;
    pooled.max_count = 1;
    let mut fallback = Simulation::new(&pooled, SEED).unwrap();
    assert!(fallback.pool.is_some());
    fallback.snapshot(Duration::from_secs(1)).unwrap();
    assert!(fallback.birth_cache.is_empty());
    let mut large = rich();
    large.rate = 100.;
    large.lifetime = [20.; 2];
    large.max_count = 2048;
    let mut fallback = Simulation::new(&large, SEED).unwrap();
    assert!(fallback.pool.is_none());
    assert!(!fallback.ordinary_births());
    fallback.snapshot(Duration::from_secs(1)).unwrap();
    assert!(fallback.birth_cache.is_empty());
    pooled.rate = f32::NAN;
    assert!(Simulation::new(&pooled, SEED).is_err());
}

#[test]
#[ignore = "central isolated CPU microbenchmark; source capacity requests are NOT allocator calls"]
fn deterministic_cold_warm_work_and_capacity_microbenchmark() {
    let mut s = rich();
    s.rate = 25.;
    s.lifetime = [8., 20.];
    s.max_count = 720;
    s.start_time = 15.;
    // Unequal cfg(test) work counters are intentionally instrumented in the
    // timed region. These are synthetic wall times, NOT release speedup data.
    let work = |simulation: &Simulation| {
        [
            simulation.birth_work.birth_samples,
            simulation.birth_work.cached_evaluations,
            simulation.birth_work.reference_evaluations,
            simulation.birth_work.instance_capacity_requests,
            simulation.birth_work.instance_requested_bytes,
        ]
    };
    fn delta(after: [u64; 5], before: [u64; 5]) -> [u64; 5] {
        std::array::from_fn(|index| after[index] - before[index])
    }
    for reference in [false, true] {
        let mut sim = Simulation::new(&s, SEED).unwrap();
        sim.reference_births = reference;
        let started = Instant::now();
        let cold = sim
            .snapshot_reusing(Duration::from_secs(10), None, &mut 0, Some(Vec::new()))
            .unwrap();
        let cold_elapsed = started.elapsed();
        let cold_work = work(&sim);
        let mut scratch = cold.instances;
        let cold_samples = sim.birth_work.birth_samples;
        let mut verifier = Simulation::new(&s, SEED).unwrap();
        verifier.reference_births = true;
        assert_eq!(
            bytes(&scratch),
            bytes(&verifier.snapshot(Duration::from_secs(10)).unwrap())
        );
        let started = Instant::now();
        for _ in 0..256 {
            if reference {
                drop(std::mem::take(&mut scratch));
            }
            let frame = sim
                .snapshot_reusing(
                    Duration::from_secs(10),
                    None,
                    &mut 0,
                    if reference {
                        None
                    } else {
                        Some(std::mem::take(&mut scratch))
                    },
                )
                .unwrap();
            let _ = std::hint::black_box(&frame.instances);
            scratch = frame.instances;
        }
        let warm_elapsed = started.elapsed();
        let repeated_work = work(&sim);
        if !reference {
            assert_eq!(sim.birth_work.birth_samples, cold_samples);
            assert_eq!(sim.birth_work.instance_capacity_requests, 1);
        }
        let started = Instant::now();
        for tick in 1..=256u64 {
            if reference {
                drop(std::mem::take(&mut scratch));
            }
            let time = Duration::from_secs(10) + Duration::from_nanos(tick * 8_333_333);
            let frame = sim
                .snapshot_reusing(
                    time,
                    None,
                    &mut 0,
                    if reference {
                        None
                    } else {
                        Some(std::mem::take(&mut scratch))
                    },
                )
                .unwrap();
            let _ = std::hint::black_box(&frame.instances);
            scratch = frame.instances;
        }
        let advancing_elapsed = started.elapsed();
        let advancing_work = work(&sim);
        assert_eq!(
            bytes(&scratch),
            bytes(
                &verifier
                    .snapshot(Duration::from_secs(10) + Duration::from_nanos(256 * 8_333_333))
                    .unwrap()
            )
        );

        let cache_bytes =
            sim.birth_cache.capacity() * std::mem::size_of::<Option<(u64, birth_cache::Birth)>>();
        println!(
            "reference={reference} work_columns=birth_samples,cached_evaluations,reference_evaluations,instance_capacity_requests,instance_requested_bytes cold_work={cold_work:?} repeated256_delta={:?} advancing256_delta={:?} timing=unequally_instrumented_cfg_test_synthetic_wall_time_not_release",
            delta(repeated_work, cold_work),
            delta(advancing_work, repeated_work)
        );
        println!(
            "reference={reference} cold_ns={} warm256_ns={} advancing256_ns={} source_work={:?} retained_birth_bytes={cache_bytes} retained_instance_bytes={} allocator_calls=UNKNOWN",
            cold_elapsed.as_nanos(),
            warm_elapsed.as_nanos(),
            advancing_elapsed.as_nanos(),
            sim.birth_work,
            scratch.capacity() * std::mem::size_of::<Instance>()
        );
    }
}

#[test]
#[ignore = "one central GPU sequence for both birth cache and caller scratch; fresh WLR_PARTICLE_BIRTH_EVIDENCE"]
fn visible_cached_births_and_scratch_match_reference_across_time_repeat_and_seek() {
    use crate::scene_snapshot_tests::controls;
    let root = std::path::PathBuf::from(
        std::env::var_os("WLR_PARTICLE_BIRTH_EVIDENCE").expect("fresh evidence path"),
    );
    controls::directory(&root).unwrap();
    let mut s = rich();
    s.perspective = false;
    s.rate = 4.;
    s.max_count = 16;
    s.start_time = 0.;
    s.emitter_shape = ParticleEmitterShape::Sphere { distance: [0.; 2] };
    s.emitter_origin = [-6., 0., 0.];
    s.directions = [1.; 3];
    s.sign = [0.; 3];
    s.gravity = [0.; 3];
    s.velocity_min = [4., 0., 0.];
    s.velocity_max = [4., 0., 0.];
    s.size = [6.; 2];
    s.size_multiplier = 1.;
    s.rotation_min = [0.; 3];
    s.rotation_max = [0.; 3];
    s.angular_motion = None;
    s.oscillation_scale = [0.2, 0.8];
    s.oscillation_mask = [1., 0.5, 0.25];
    s.color_min = [0.5, 0.25, 0.125];
    s.color_max = [0.5, 0.25, 0.125];
    s.color_multiplier = [1.; 3];
    s.texture = wlr_content::ParticleTexture::Static(DecodedImage {
        width: 1,
        height: 1,
        rgba: vec![255; 4],
    });
    let scene = Scene {
        width: 32,
        height: 16,
        clear_color: [0., 0., 0., 1.],
        images: vec![],
        particles: vec![s],
        particle_atlases: vec![],
        sounds: vec![],
        property_animations: Vec::new(),
        property_modules: vec![],
        draw_order: Some(vec![wlr_content::SceneDraw::Particles { start: 0, len: 1 }]),
        bloom: None,
        parallax: None,
        shake: None,
    };
    let gpu = Gpu::new(Gpu::instance(), None).unwrap();
    let mut cached =
        crate::SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    let mut original =
        crate::SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    original.particles.systems[0]
        .state
        .simulation
        .reference_births = true;
    let small = ImageTarget::new(&gpu, 32, 16, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    let large = ImageTarget::new(&gpu, 64, 32, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    let uploads = cached.source_upload_count();
    let mut last_visible = None;
    let mut metrics = String::new();
    let mut replay = None;
    for (step, millis) in [0, 500, 500, 1500, 0, 1000, 100_000, 500]
        .into_iter()
        .enumerate()
    {
        let time = Duration::from_millis(millis);
        let mut comparison = Vec::new();
        for (optimized, renderer) in [(true, &mut cached), (false, &mut original)] {
            let stats = renderer
                .produce_into(&gpu, time, &[&small, &large])
                .unwrap();
            assert_eq!(stats.productions, 1);
            assert_eq!(stats.particle_snapshots, 1);
            assert_eq!(stats.outputs, 2);
            assert_eq!(stats.compositions, 2);
            assert_eq!(stats.effect_passes, 0);
            metrics.push_str(&format!(
                "step={step} optimized={optimized} stats={stats:?}\n"
            ));
            for (name, target, size) in [("small", &small, [32, 16]), ("large", &large, [64, 32])] {
                let pixels = crate::readback(&gpu, target, size).unwrap();
                controls::write_new(
                    &root.join(format!("{step}-{optimized}-{name}.rgba")),
                    &pixels,
                )
                .unwrap();
                if optimized {
                    comparison.push(pixels);
                } else {
                    assert_eq!(
                        pixels,
                        comparison.remove(0),
                        "full-frame byte equality, including visible sprites"
                    );
                }
            }
        }
        let pixels = crate::readback(&gpu, &small, [32, 16]).unwrap();
        if millis == 0 {
            assert_eq!(pixels, [0u8, 0, 0, 255].repeat(32 * 16));
        }
        if step == 1 {
            assert!(
                pixels.as_chunks::<4>().0.iter().any(|p| p[..3] != [0; 3]),
                "particles genuinely rasterize inside viewport"
            );
            replay = Some(pixels.clone());
            last_visible = Some(pixels);
        } else if step == 3 {
            assert_ne!(
                Some(pixels),
                last_visible,
                "motion/age changes actual raster"
            );
        } else if step == 7 {
            assert_eq!(Some(pixels), replay, "backward replay after ring eviction");
        }
        assert_eq!(cached.source_upload_count(), uploads);
        let draw = &cached.particles.systems[0];
        let spare = &draw.state.simulation.spare.instances;
        assert!(spare.capacity() <= MAX_RETAINED_BIRTHS);
        assert!(!spare.is_empty() || millis == 0);
    }
    controls::write_new(&root.join("sequence.txt"), metrics.as_bytes()).unwrap();
}
