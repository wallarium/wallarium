use super::wave2_bench_tests::{heavy_turbulence, snow_946001349};
use super::*;
use wlr_content::{
    MaterialTexture, ParticleEventChild, ParticleRefraction, ParticleRope, ParticleTrail,
    SceneDraw, TextureAddress, TextureFilter, TextureInfo, TextureSampling,
};

fn sprite() -> ParticleSystem {
    let mut system = super::tests::system();
    system.perspective = false;
    system.max_count = 1;
    system.rate = 1.;
    system.start_time = 1.;
    system.lifetime = [100.; 2];
    system.size = [2.; 2];
    system.fade_in = 0.;
    system.fade_out = 1.;
    system.velocity_min = [0.; 3];
    system.velocity_max = [0.; 3];
    system.texture = wlr_content::ParticleTexture::Static(wlr_content::DecodedImage {
        width: 1,
        height: 1,
        rgba: vec![255; 4],
    });
    system
}
fn normal(raw: [u8; 4]) -> MaterialTexture {
    MaterialTexture {
        texels: wlr_content::TexelLayout::Rgba8,
        info: TextureInfo {
            storage: [1; 2],
            logical: [1; 2],
            flags: 2,
            sampling: TextureSampling {
                address: TextureAddress::ClampToEdge,
                mag: TextureFilter::Linear,
                min: TextureFilter::Linear,
                mip: TextureFilter::Linear,
            },
            mip_extents: vec![[1; 2]],
        },
        mips: vec![wlr_content::MaterialLevel {
            width: 1,
            height: 1,
            bytes: raw.to_vec(),
        }],
    }
}
fn refractive(raw: [u8; 4]) -> ParticleSystem {
    let mut system = sprite();
    system.blend = ParticleBlend::Translucent;
    system.emitter_origin = [-0.5, 0., 0.];
    system.alpha_multiplier = 0.5;
    system.refraction = Some(ParticleRefraction {
        normal: wlr_content::ParticleNormal::Texture(wlr_content::ParticleNormalMap {
            texture: normal(raw),
            encoding: wlr_content::NormalEncoding::Uncompressed,
        }),
        amount: 255. / 512.,
    });
    system
}
pub(super) fn scene(particles: Vec<ParticleSystem>, extent: [u32; 2]) -> Scene {
    Scene {
        draw_order: Some(vec![SceneDraw::Particles {
            start: 0,
            len: particles.len(),
        }]),
        parallax: None,
        camera_zoom: wlr_content::CameraZoom::ONE,
        shake: None,
        width: extent[0],
        height: extent[1],
        clear_color: [0., 0., 0., 1.],
        images: vec![],
        particles,
        particle_atlases: vec![],
        sounds: vec![],
        property_animations: Vec::new(),
        property_modules: vec![],
        bloom: None,
    }
}

#[test]
fn continuous_snapshot_reservation_scales_with_pool_capacity() {
    let snapshot_bytes = |max_count| {
        let mut system = snow_946001349();
        system.max_count = max_count;
        let mut input = scene(vec![system], [4, 4]);
        let with_field = reservation(&input).unwrap();
        let tracks = continuous::reservation(&input.particles[0]).unwrap();
        input.particles[0].turbulence = None;
        with_field - reservation(&input).unwrap() - tracks
    };
    let small = 1025;
    let large = 2049;
    let slot_bytes = Simulation::SNAPSHOT_SLOT_BYTES;
    assert!(slot_bytes > 0);
    let small_bytes = snapshot_bytes(small);
    let large_bytes = snapshot_bytes(large);
    assert!(small_bytes >= u64::from(small) * slot_bytes);
    assert!(large_bytes >= u64::from(large) * slot_bytes);
    let added_slots = u64::from(large - small);
    let added_prefix = added_slots / frame_pool::CHUNK_ALIGNMENT as u64;
    assert_eq!(
        large_bytes - small_bytes,
        added_slots * slot_bytes + added_prefix * std::mem::size_of::<usize>() as u64
    );
}

#[test]
fn continuous_scene_reserves_broadcast_chunks_once() {
    let system = snow_946001349();
    let simulation = Simulation::validated(&system, SEED).unwrap();
    assert!(simulation.max_snapshot_batch(false) >= PARALLEL_MIN_PARTICLES);
    let one = reservation(&scene(vec![system], [4, 4])).unwrap();
    let two = reservation(&scene(vec![snow_946001349(), snow_946001349()], [4, 4])).unwrap();
    assert_eq!(two - one, one - continuous::Batch::CHUNK_BYTES);
}

#[test]
fn analytic_snapshot_reservation_includes_partial_prefix_block() {
    let mut system = heavy_turbulence();
    system.max_count = 32;
    system.rate = 8.;
    system.lifetime = [1.; 2];
    let mut input = scene(vec![system], [4, 4]);
    let eight_births = reservation(&input).unwrap();
    input.particles[0].rate = 8.25;
    let nine_births = reservation(&input).unwrap();
    assert_eq!(
        nine_births - eight_births,
        Simulation::SNAPSHOT_SLOT_BYTES + std::mem::size_of::<usize>() as u64
    );
}

#[test]
fn continuous_snapshot_buffers_push_scene_over_profile_limit() {
    const CHILD_SLOTS: u32 = 128;
    let segments = ParticleRope::MAX_TRAIL_SEGMENTS;
    let max_rope_particles = (ParticleRope::MAX_SEGMENTS / u64::from(segments)) as u32;
    let mut child = sprite();
    child.rate = 0.;
    child.start_time = 0.;
    child.emission_burst = Some(max_rope_particles);
    child.turbulence = snow_946001349().turbulence;
    child.rope = Some(ParticleRope::Trail {
        length: 1.,
        segments,
    });
    let mut root = sprite();
    root.event_children.push(ParticleEventChild {
        trigger: wlr_content::ParticleEventTrigger::Death,
        probability: 1.,
        max_count: CHILD_SLOTS,
        systems: vec![child],
    });
    let mut input = scene(vec![root], [4, 4]);
    let old_estimate = |input: &mut Scene, max_count| {
        let child = &mut input.particles[0].event_children[0].systems[0];
        child.max_count = max_count;
        let tracks = continuous::reservation(child).unwrap();
        let turbulence = child.turbulence.take();
        let bytes = reservation(input).unwrap() + u64::from(CHILD_SLOTS) * tracks;
        input.particles[0].event_children[0].systems[0].turbulence = turbulence;
        bytes
    };
    let limit = crate::SCENE_GPU_PROFILE_BYTES;
    let at_one = old_estimate(&mut input, 1);
    let capacity_step = old_estimate(&mut input, 2) - at_one;
    let max_count = 1 + (limit - at_one - 1) / capacity_step;
    assert!(max_count <= u64::from(max_rope_particles));
    let old = old_estimate(&mut input, u32::try_from(max_count).unwrap());

    // This particle-only scene has no other retained charges or initialization
    // extras. These are the bytes SceneRenderer::prepare compares to the limit.
    assert!(old < limit, "old reservation {old}, limit {limit}");
    let new = reservation(&input).unwrap();
    assert!(new > limit, "new reservation {new}, limit {limit}");
}

#[test]
fn trail_velocity_basis_direct_profiles_and_snapshot_authority_are_bounded() {
    let mut system = sprite();
    system.trail = Some(ParticleTrail {
        length: 0.05,
        min_length: 0.,
        max_length: 10.,
    });
    system.velocity_min = [100., 0., 0.];
    system.velocity_max = system.velocity_min;
    system.speed = 2.;
    let mut simulation = Simulation::new(&system, SEED).unwrap();
    let sample = simulation
        .sample_state(1, Duration::from_secs(1), Duration::ZERO, true, &mut 0)
        .unwrap()
        .unwrap();
    assert_eq!(sample.velocity, [200., 0., 0., 0.]);
    assert_eq!(sample.position_size, [0., 0., 0., 1.]);
    let eye = local_eye([
        [2., 0., 0., 0.],
        [0., 3., 0., 0.],
        [0., 0., 4., 0.],
        [8., -9., 20., 1.],
    ])
    .unwrap();
    assert_eq!(eye, [-4., 3., 245., 1.]);
    system.trail.as_mut().unwrap().min_length = 11.;
    assert!(Simulation::new(&system, SEED).is_err());
    // Event-local born0 must sample the original initializer at the absolute
    // stored event birth, not at zero; no new seed or numerical law is involved.
    let mut birth = sprite();
    birth.turbulent_velocity = Some(wlr_content::ParticleTurbulentVelocity {
        speed: [10.; 2],
        scale: 2.,
        offset: 0.,
        forward: [0., 1., 0.],
        right: [0., 0., 1.],
        time_scale: 1.,
        phase: [0.1, 0.9],
    });
    let absolute = Duration::from_secs(1);
    let age = Duration::from_millis(500);
    let reference = Simulation::new(&birth, SEED)
        .unwrap()
        .particle_state(1, absolute, 0.5, true)
        .unwrap();
    let mut event = Simulation::new(&birth, SEED).unwrap();
    event.source_origin = absolute;
    assert_eq!(
        event
            .sample_state(1, Duration::ZERO, age, true, &mut 0)
            .unwrap()
            .unwrap(),
        reference
    );
    assert_ne!(
        reference,
        Simulation::new(&birth, SEED)
            .unwrap()
            .particle_state(1, Duration::ZERO, 0.5, true)
            .unwrap()
    );
    let mut refract = scene(vec![refractive([128, 128, 0, 255])], [4, 1]);
    assert!(reservation(&refract).is_ok());
    refract.draw_order = None;
    assert!(reservation(&refract).is_err());
    refract.draw_order = Some(vec![SceneDraw::Particles { start: 0, len: 1 }]);
    refract.clear_color[3] = 0.5;
    assert!(reservation(&refract).is_err());
    refract.clear_color[3] = 1.;
    normal_mut(&mut refract).mips[0].bytes.pop();
    assert!(reservation(&refract).is_err());
}
fn draw(gpu: &Gpu, scene: &Scene, background: &[u8], time: Duration) -> Vec<u8> {
    let mut renderer = crate::pipeline_builds::scope(gpu, |builds| {
        ParticleRenderer::new(gpu, builds, scene, wgpu::TextureFormat::Rgba8Unorm)
    })
    .unwrap();
    let prepared = renderer.prepare(gpu, time).unwrap();
    assert!(
        prepared
            .systems
            .iter()
            .map(|state| state.count)
            .sum::<u32>()
            > 0,
        "actual live particle draw required"
    );
    // First-party prefix pixels are supplied as the consumer input. This is a
    // production ParticleRenderer test, not a synthetic public-loader admission.
    let target = ImageTarget::upload(
        gpu,
        &wlr_content::DecodedImage {
            width: scene.width,
            height: scene.height,
            rgba: background.to_vec(),
        },
    )
    .unwrap();
    let mut encoder = gpu.device.create_command_encoder(&Default::default());
    renderer
        .draw_range(
            gpu,
            &mut encoder,
            &target.view,
            &prepared,
            0,
            scene.particles.len(),
        )
        .unwrap();
    gpu.queue.submit([encoder.finish()]);
    crate::readback(gpu, &target, [scene.width, scene.height]).unwrap()
}
/// Neighbours share a pass and a refractive system splits the run, while the
/// picture stays the one of a pass per system.
#[test]
#[ignore = "requires Vulkan; passes and pixels of plain and refractive systems in one range"]
fn neighbouring_systems_share_a_pass_and_draw_as_with_one_each() {
    let gpu = Gpu::new(Gpu::instance(), None).expect("explicit particle pass GPU gate");
    let plain = |x: f32, blend| {
        let mut system = sprite();
        system.blend = blend;
        system.emitter_origin = [x, 0., 0.];
        system.alpha_multiplier = 0.5;
        system
    };
    let mut unborn = plain(0., ParticleBlend::Additive);
    unborn.rate = 0.;
    unborn.start_time = 0.;
    let scene = scene(
        vec![
            plain(-0.5, ParticleBlend::Translucent),
            unborn,
            plain(0., ParticleBlend::Additive),
            refractive([128, 128, 7, 255]),
            plain(0.5, ParticleBlend::Translucent),
            plain(-0.5, ParticleBlend::Additive),
        ],
        [4, 1],
    );
    let background = [
        16, 32, 64, 255, 80, 96, 112, 255, 144, 160, 176, 255, 208, 224, 240, 255,
    ];
    let draw = |ranges: &[(usize, usize)]| {
        let mut renderer = crate::pipeline_builds::scope(&gpu, |builds| {
            ParticleRenderer::new(&gpu, builds, &scene, wgpu::TextureFormat::Rgba8Unorm)
        })
        .unwrap();
        let prepared = renderer.prepare(&gpu, Duration::ZERO).unwrap();
        let target = ImageTarget::upload(
            &gpu,
            &wlr_content::DecodedImage {
                width: 4,
                height: 1,
                rgba: background.to_vec(),
            },
        )
        .unwrap();
        let mut encoder = gpu.device.create_command_encoder(&Default::default());
        let passes: u64 = ranges
            .iter()
            .map(|&(start, len)| {
                renderer
                    .draw_range(&gpu, &mut encoder, &target.view, &prepared, start, len)
                    .unwrap()
            })
            .sum();
        gpu.queue.submit([encoder.finish()]);
        (passes, crate::readback(&gpu, &target, [4, 1]).unwrap())
    };
    let (shared, picture) = draw(&[(0, 6)]);
    let (single, expected) = draw(&[(0, 1), (1, 1), (2, 1), (3, 1), (4, 1), (5, 1)]);
    assert_eq!((shared, single), (3, 5));
    assert_eq!(picture, expected);
    assert_ne!(picture, background, "the systems draw");
}

#[test]
#[ignore = "requires Vulkan; actual velocity-aligned quad rasterization"]
fn trail_upward_sprite_velocity_stretch_clamp_and_zero_use_actual_renderer() {
    let gpu = Gpu::new(Gpu::instance(), None).expect("explicit fireworks trail GPU gate");
    let mut system = sprite();
    // Simulation space is the Y mirror of the raster (decision `particles/center-mirror-both-cameras`): +0.5 is row 1.
    system.emitter_origin = [0., 0.5, 0.];
    system.velocity_min = [100., 0., 0.];
    system.velocity_max = system.velocity_min;
    system.trail = Some(ParticleTrail {
        length: 0.02,
        min_length: 0.,
        max_length: 2.,
    });
    system.texture = wlr_content::ParticleTexture::Static(wlr_content::DecodedImage {
        width: 2,
        height: 2,
        rgba: vec![
            128, 0, 0, 255, 128, 0, 0, 255, 0, 0, 128, 255, 0, 0, 128, 255,
        ],
    });
    let mut scene = scene(vec![system], [4, 4]);
    let black = [0, 0, 0, 255].repeat(16);
    let mut expected = black.clone();
    expected[20..24].copy_from_slice(&[0, 0, 128, 255]);
    expected[24..28].copy_from_slice(&[128, 0, 0, 255]);
    assert_eq!(draw(&gpu, &scene, &black, Duration::ZERO), expected);
    scene.particles[0].velocity_min = [200., 0., 0.];
    scene.particles[0].velocity_max = scene.particles[0].velocity_min;
    assert_eq!(
        draw(&gpu, &scene, &black, Duration::ZERO),
        expected,
        "maximum stretch clamps instead of doubling geometry"
    );
    scene.particles[0].velocity_min = [0.; 3];
    scene.particles[0].velocity_max = [0.; 3];
    assert_eq!(
        draw(&gpu, &scene, &black, Duration::ZERO),
        black,
        "finite zero basis retains zero area"
    );
}
#[test]
#[ignore = "requires Vulkan; actual AG/R normal decode, linear-clamp displacement and per-child-system snapshots"]
fn refraction_channel_axis_alpha_and_event_system_boundary_use_actual_renderer() {
    let gpu = Gpu::new(Gpu::instance(), None).expect("explicit fireworks refraction GPU gate");
    let background = vec![
        16, 32, 64, 255, 80, 96, 112, 255, 144, 160, 176, 255, 208, 224, 240, 255,
    ];
    let mut input = scene(vec![refractive([128, 128, 7, 255])], [4, 1]);
    let mut expected = background.clone();
    expected[4..8].copy_from_slice(&[96, 112, 128, 255]);
    assert_eq!(
        draw(&gpu, &input, &background, Duration::ZERO),
        expected,
        "AG decode + R mask gives exactly half-texel positive X displacement"
    );
    input.particles[0].emitter_origin[0] = 1.5;
    assert_eq!(
        draw(&gpu, &input, &background, Duration::ZERO),
        background,
        "positive edge clamps rather than wrapping the snapshot"
    );
    input.particles[0].emitter_origin[0] = -0.5;
    normal_mut(&mut input).mips[0].bytes[3] = 0;
    // Blue samples (64 + 112) / 2 = 88; alpha OVER .5 with 112 gives 100.
    expected[4..8].copy_from_slice(&[64, 80, 100, 255]);
    assert_eq!(draw(&gpu, &input, &background, Duration::ZERO), expected);
    normal_mut(&mut input).mips[0].bytes[3] = 255;
    // A near-zero X under a full mask and a strong amount shows the bias alone.
    let weak = std::mem::replace(
        &mut normal_mut(&mut input).mips[0].bytes,
        vec![255, 128, 0, 128],
    );
    set_amount(&mut input, 4.);
    let unbiased = draw(&gpu, &input, &background, Duration::ZERO);
    set_encoding(&mut input, wlr_content::NormalEncoding::BlockCompressed);
    let biased = draw(&gpu, &input, &background, Duration::ZERO);
    assert!(
        biased[4] > unbiased[4],
        "a block-compressed map decodes X with the smaller bias: {biased:?} {unbiased:?}"
    );
    set_encoding(&mut input, wlr_content::NormalEncoding::Uncompressed);
    set_amount(&mut input, 255. / 512.);
    normal_mut(&mut input).mips[0].bytes = weak;
    if let wlr_content::ParticleTexture::Static(albedo) = &mut input.particles[0].texture {
        albedo.rgba[3] = 128;
    }
    expected[4..8].copy_from_slice(&[88, 104, 120, 255]);
    assert_eq!(
        draw(&gpu, &input, &background, Duration::ZERO),
        expected,
        "albedo alpha affects coverage, not displacement"
    );
    input.particles[0].alpha_multiplier = 0.;
    assert_eq!(draw(&gpu, &input, &background, Duration::ZERO), background);
    let mut vertical = scene(vec![refractive([128, 255, 7, 128])], [1, 4]);
    vertical.particles[0].emitter_origin = [0., 0.5, 0.];
    // Row1 is centered at world Y+.5; positive normalY moves towards row0.
    let mut vertical_expected = background.clone();
    vertical_expected[4..8].copy_from_slice(&[64, 80, 100, 255]);
    assert_eq!(
        draw(&gpu, &vertical, &background, Duration::ZERO),
        vertical_expected
    );
    let mut overlap = scene(vec![refractive([128, 128, 7, 255])], [4, 1]);
    overlap.particles[0].max_count = 2;
    overlap.particles[0].rate = 2.;
    let mut same_system = background.clone();
    same_system[4..8].copy_from_slice(&[104, 120, 136, 255]);
    assert_eq!(
        draw(&gpu, &overlap, &background, Duration::ZERO),
        same_system,
        "both instances read immutable pre-system prefix"
    );
    let mut parent = sprite();
    parent.rate = 4.;
    parent.start_time = 0.;
    parent.lifetime = [0.25; 2];
    parent.emitter_origin = [-0.5, 0., 0.];
    parent.alpha_multiplier = 0.;
    for _ in 0..2 {
        let mut child = refractive([128, 128, 7, 255]);
        child.emitter_origin = [0.; 3];
        child.rate = 0.;
        child.start_time = 0.;
        child.emission_burst = Some(1);
        parent.event_children.push(ParticleEventChild {
            trigger: wlr_content::ParticleEventTrigger::Death,
            probability: 1.,
            max_count: 1,
            systems: vec![child],
        });
    }
    let events = scene(vec![parent], [4, 1]);
    let mut separate = background.clone();
    separate[4..8].copy_from_slice(&[108, 124, 140, 255]);
    assert_eq!(
        draw(&gpu, &events, &background, Duration::from_millis(500)),
        separate,
        "second event child sees first child composition, not root-wide snapshot"
    );
    assert_ne!(same_system, separate);
    // The visible child basis is Rz(+pi/2)*S(2,3,4) in the mirrored simulation
    // space, not local unit axes. Its right=(0,2,0) normalizes to world down,
    // hence positive raster Y: row1 reads towards row2.
    // Stored halfsize.5 compensates scale2 so only row1 is covered. Translation
    // Z7 cannot alter a direction. Local-projection mutant leaves row1 at80;
    // missing normalization shifts one whole texel and gives112 instead of96.
    let mut transformed = refractive([128, 128, 7, 255]);
    transformed.size = [1.; 2];
    // Local X maps to simulation Y -0.5, which the orthographic mirror puts on
    // row1 (decision `particles/center-mirror-both-cameras`).
    transformed.emitter_origin = [-0.25, 0., 0.];
    transformed.placement.model = [
        [0., 2., 0., 0.],
        [-3., 0., 0., 0.],
        [0., 0., 4., 0.],
        [0., 0., 7., 1.],
    ];
    transformed.rate = 0.;
    transformed.start_time = 0.;
    transformed.emission_burst = Some(1);
    let mut parent = sprite();
    parent.alpha_multiplier = 0.;
    parent.emitter_origin = [0.; 3];
    parent.rate = 4.;
    parent.start_time = 0.;
    parent.lifetime = [0.25; 2];
    parent.event_children = vec![ParticleEventChild {
        trigger: wlr_content::ParticleEventTrigger::Death,
        probability: 1.,
        max_count: 1,
        systems: vec![transformed],
    }];
    let transformed_child = scene(vec![parent], [1, 4]);
    let mut transformed_expected = background.clone();
    transformed_expected[4..8].copy_from_slice(&[96, 112, 128, 255]);
    assert_eq!(
        draw(
            &gpu,
            &transformed_child,
            &background,
            Duration::from_millis(500)
        ),
        transformed_expected
    );
}
/// Background row under one refractive system, both at their own camera depth.
/// 1908234776 shape: instance alpha 5 on a soft sprite. The vertex alpha
/// saturates at one before it scales the texel alpha (decision `scene/particle-vertex-alpha-saturate`), so a
/// texel of alpha 64/255 over black stays 64/255 coverage, not 5 × that.
#[test]
#[ignore = "requires Vulkan; vertex alpha saturation before the texel alpha"]
fn instance_alpha_above_one_saturates_before_the_sprite_alpha() {
    let gpu = Gpu::new(Gpu::instance(), None).expect("explicit alpha clamp GPU gate");
    let soft = |alpha: f32| {
        let mut system = sprite();
        system.blend = ParticleBlend::Translucent;
        system.emitter_origin = [-0.5, 0., 0.];
        system.alpha_multiplier = alpha;
        system.texture = wlr_content::ParticleTexture::Static(wlr_content::DecodedImage {
            width: 1,
            height: 1,
            rgba: vec![255, 255, 255, 64],
        });
        scene(vec![system], [4, 1])
    };
    let background = [0, 0, 0, 255].repeat(4);
    let reference = draw(&gpu, &soft(1.), &background, Duration::ZERO);
    let saturated = draw(&gpu, &soft(5.), &background, Duration::ZERO);
    assert_eq!(saturated, reference, "alpha 5 behaves as alpha 1");
    assert!(
        reference[4] < 80,
        "a soft texel stays soft: {}",
        reference[4]
    );
}

fn parallax_scene(image_depth: f32, particle_depth: f32, shift: [f32; 2]) -> Scene {
    let mut system = refractive([128, 128, 7, 255]);
    system.placement.parallax_depth = [particle_depth; 2];
    system.placement.pivot = [2., 0.5];
    system.emitter_origin[0] += shift[1];
    let mut scene = scene(vec![system], [4, 1]);
    scene.images.push(wlr_content::SceneImage {
        // At the scene centre: only the pointer moves the layer.
        pivot: [2., 0.5],
        initially_visible: true,
        source: wlr_content::ImageSource::Texture(wlr_content::DecodedImage {
            width: 4,
            height: 1,
            rgba: vec![
                16, 32, 64, 255, 80, 96, 112, 255, 144, 160, 176, 255, 208, 224, 240, 255,
            ],
        }),
        origin: [2. + shift[0], 0.5, 0.],
        parallax_depth: [image_depth; 2],
        perspective: false,
        size: [4., 1.],
        scale: [1.; 3],
        angles: [0.; 3],
        color: [1.; 4],
        blend_mode: wlr_content::BlendMode::Opaque,
        color_blend_mode: None,
        effects: vec![],
        puppet: None,
        mesh: None,
    });
    scene.draw_order = Some(vec![
        SceneDraw::Image(0),
        SceneDraw::Particles { start: 0, len: 1 },
    ]);
    scene
}
/// Pointer at scene UV (.75,.5), amount and influence 1, settled camera:
/// the X offset is .25, i.e. `4 px * depth * .25` = `depth` scene pixels.
fn parallax_capture(gpu: &Gpu, mut scene: Scene) -> Vec<u8> {
    scene.parallax = Some(wlr_content::CameraParallax {
        amount: 1.,
        delay: 64.,
        mouse_influence: 1.,
    });
    let mut renderer =
        crate::SceneRenderer::new(gpu, &scene, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    renderer.advance_camera(Duration::ZERO).unwrap();
    renderer
        .set_camera_sample(Some([0.75, 0.5]), [4, 1])
        .unwrap();
    renderer.advance_camera(Duration::from_secs(1)).unwrap();
    renderer.capture(gpu, [4, 1], Duration::ZERO, 0).unwrap()
}
fn static_capture(gpu: &Gpu, scene: &Scene) -> Vec<u8> {
    let mut renderer =
        crate::SceneRenderer::new(gpu, scene, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    renderer.capture(gpu, [4, 1], Duration::ZERO, 0).unwrap()
}
#[test]
fn parallax_scene_admits_particle_refraction_prefix() {
    let mut scene = parallax_scene(1., 1., [0.; 2]);
    scene.parallax = Some(wlr_content::CameraParallax {
        amount: 1.,
        delay: 1.,
        mouse_influence: 1.,
    });
    assert!(reservation(&scene).is_ok());
    scene.clear_color[3] = 0.5;
    assert!(reservation(&scene).is_err(), "opaque clear stays required");
}
#[test]
#[ignore = "requires Vulkan; refraction under parallax reads the camera-composed prefix"]
fn refraction_under_parallax_reads_what_lies_under_the_shifted_particle() {
    let gpu = Gpu::new(Gpu::instance(), None).expect("explicit parallax refraction GPU gate");
    // Static background, particle one pixel to the right: the refracted texel
    // is the background under its new place, as if authored there.
    let moved = parallax_capture(&gpu, parallax_scene(0., 1., [0.; 2]));
    assert_eq!(
        moved,
        static_capture(&gpu, &parallax_scene(0., 1., [0., 1.]))
    );
    assert_ne!(
        moved,
        static_capture(&gpu, &parallax_scene(0., 1., [0.; 2])),
        "the camera actually moved the particle"
    );
    // Background and particle at equal depth move together: the prefix the
    // particle refracts is the shifted layer, not the authored placement.
    let together = parallax_capture(&gpu, parallax_scene(1., 1., [0.; 2]));
    assert_eq!(
        together,
        static_capture(&gpu, &parallax_scene(1., 1., [1., 1.]))
    );
    assert_ne!(together, moved);
}
fn set_amount(input: &mut Scene, amount: f32) {
    let refraction = input.particles[0].refraction.as_mut();
    refraction.expect("refractive fixture").amount = amount;
}
fn set_encoding(input: &mut Scene, encoding: wlr_content::NormalEncoding) {
    if let Some(ParticleRefraction {
        normal: wlr_content::ParticleNormal::Texture(map),
        ..
    }) = &mut input.particles[0].refraction
    {
        map.encoding = encoding;
    }
}
fn normal_mut(input: &mut Scene) -> &mut wlr_content::MaterialTexture {
    match &mut input.particles[0]
        .refraction
        .as_mut()
        .expect("refractive fixture")
        .normal
    {
        wlr_content::ParticleNormal::Texture(map) => &mut map.texture,
        wlr_content::ParticleNormal::Atlas(_) => unreachable!("static fixture normal"),
    }
}
