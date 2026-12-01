use super::*;
use crate::{DecodedImage, Gpu, ImageTarget, SceneRenderer, authored, readback, timed_image};
use std::time::{Duration, Instant};
use wlr_content::{
    AuthoredPass, BlendMode, HostUniform, ImageEffect, ImageLayerState, ImageSource,
    LayerOutputRead, PassContext, PreparedUniform, RawImage, RawImageSource, Scene, SceneImage,
    ScriptOwner, ScriptedUniform, TextureAddress, TextureFilter, TextureSampling, Tint,
    shader::{
        compiler,
        model::{CompilerRoute, Stage, UniformBlock, UniformField, ValueType},
    },
};

fn tint(color: [f32; 3]) -> ImageEffect {
    ImageEffect::Tint(Tint {
        mask: None,
        alpha: 0.5,
        color,
        slot: None,
        enabled: true,
        blend_mode: 0,
    })
}
fn image() -> SceneImage {
    SceneImage {
        initially_visible: true,
        source: ImageSource::Texture(DecodedImage {
            width: 1,
            height: 1,
            rgba: vec![128, 64, 32, 255],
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
        effects: vec![tint([0., 0.5, 0.25]), tint([0.5, 0., 0.5])],
        puppet: None,
        mesh: None,
    }
}
fn scene() -> Scene {
    Scene {
        width: 4,
        height: 2,
        clear_color: [0.; 4],
        images: vec![image()],
        particles: vec![],
        particle_atlases: vec![],
        sounds: vec![],
        property_animations: Vec::new(),
        property_modules: vec![],
        draw_order: None,
        bloom: None,
        parallax: None,
        shake: None,
    }
}
fn raw(animated: bool) -> RawImageSource {
    let pixels = if animated {
        // Two literal 1x1 frames. Four-bit clear8/index/end9, no encoder dependency.
        let mut gif = b"GIF89a\x01\0\x01\0\xf2\0\0".to_vec();
        for rgb in [
            [0, 0, 0],
            [255, 0, 0],
            [0, 255, 0],
            [0, 0, 255],
            [255, 255, 255],
            [255, 255, 0],
            [255, 0, 255],
            [0, 255, 255],
        ] {
            gif.extend(rgb);
        }
        for index in [1u8, 2] {
            gif.extend_from_slice(b"\x21\xf9\x04\x04\x0a\0\0\0\x2c\0\0\0\0\x01\0\x01\0\0\x03\x02");
            gif.extend_from_slice(&[8 | index << 4, 9, 0]);
        }
        gif.push(0x3b);
        wlr_content::decode_raw_image(
            &gif,
            "firstparty.gif",
            wlr_content::Limits::default(),
            &mut || Ok(()),
        )
        .unwrap()
    } else {
        RawImage::Static(DecodedImage {
            width: 1,
            height: 1,
            rgba: vec![255; 4],
        })
    };
    RawImageSource::new(
        pixels,
        TextureSampling {
            address: TextureAddress::ClampToEdge,
            mag: TextureFilter::Linear,
            min: TextureFilter::Linear,
            mip: TextureFilter::Linear,
        },
    )
}

fn sampling() -> TextureSampling {
    wlr_content::SceneSnapshotRead::sampling_policy()
}

fn draw(output: usize, input: usize) -> (usize, Reads) {
    (
        output,
        Reads {
            targets: vec![input],
            ..Reads::default()
        },
    )
}

#[test]
fn text_copy_and_both_static_blurs_are_cacheable_with_shared_scratch() {
    let mut text = authored::tests::local_image();
    let ImageSource::TextureWithInfo { image, copy } = text.source else {
        unreachable!()
    };
    text.source = ImageSource::Texture(DecodedImage {
        width: image.width,
        height: image.height,
        rgba: image.bytes,
    });
    let ImageEffect::AuthoredPass(first_blur) = &mut text.effects[0] else {
        unreachable!()
    };
    first_blur.source_copy = Some(copy);
    let plan = authored::ImagePlan::new(&text, false, false).unwrap();
    assert!(matches!(
        plan.source,
        Some(authored::SourcePath::Normalize {
            initialize: false,
            ..
        })
    ));
    let scratch = plan.scratch.unwrap();
    let copy = scratch.copy().unwrap();
    let x = scratch.output(0).unwrap();
    let y = scratch.output(1).unwrap();
    assert_eq!(copy, y);
    assert_ne!(copy, x);

    let upload = usize::MAX; // The upload is outside the scratch pool.
    let mut cache = Cache::new(1);
    cache.push_image(Layer::new(
        0,
        [draw(copy, upload), draw(x, copy), draw(y, x)],
        y,
        false,
    ));
    assert!(cache.image_static(0));
    assert_eq!(cache.images[0].cacheable_prefix(), 3);
    cache.prepare(1, &[true; 1]);
    assert_eq!(cache.planned_prefix(0), 0);
    cache.commit();
    cache.prepare(2, &[true; 1]);
    assert_eq!(cache.planned_prefix(0), 3);
    cache.invalidate(0, 2);
    cache.prepare(2, &[true; 1]);
    assert_eq!(
        cache.planned_prefix(0),
        0,
        "Y overwrote the COPY needed by X"
    );
}

#[test]
fn dynamic_authored_inputs_stop_the_prefix() {
    use HostUniformKind::{ParallaxPosition, PointerPosition};
    let with_host = |kind| dynamic_uniform(&[], false, &[HostUniform { offset: 0, kind }]);
    for dynamic in [
        dynamic_uniform(&[0], false, &[]),
        dynamic_uniform(&[], true, &[]),
        with_host(ParallaxPosition),
        with_host(PointerPosition),
    ] {
        let (output, mut reads) = draw(2, 1);
        reads.dynamic = dynamic;
        let mut cache = Cache::new(1);
        cache.push_image(Layer::new(
            0,
            [draw(1, 0), (output, reads), draw(3, 2)],
            3,
            false,
        ));
        assert!(!cache.image_static(0));
        assert_eq!(cache.images[0].cacheable_prefix(), 1);
    }

    let sampling = sampling();
    for texture in [
        PassTexture::LocalHistory {
            id: wlr_content::LocalHistoryId {
                scope: 0,
                target: 0,
            },
            extent: [1, 1],
            sampling,
            anisotropy: 1,
        },
        PassTexture::SceneSnapshot(wlr_content::SceneSnapshotRead {
            before_draw: 1,
            extent: [1, 1],
            sampling,
            layer_quad: true,
            layer_reflection: false,
            group: false,
        }),
        PassTexture::Raw(raw(true)),
    ] {
        let mut reads = Reads::default();
        reads.authored_texture(&texture, None);
        assert_eq!(
            Layer::new(0, [draw(1, 0), (2, reads), draw(3, 2)], 3, false).cacheable_prefix(),
            1,
            "{texture:?}",
        );
    }
    let mut reads = Reads::default();
    reads.authored_texture(&PassTexture::Raw(raw(false)), None);
    assert_eq!(Layer::new(0, [(1, reads)], 1, false).cacheable_prefix(), 1);
}

#[test]
fn image_static_follows_source_and_earlier_layer_outputs_after_replacement() {
    let read = |output, image| {
        let mut reads = Reads::default();
        reads.authored_texture(
            &PassTexture::LayerOutput(LayerOutputRead {
                image,
                extent: [1, 1],
                sampling: sampling(),
            }),
            None,
        );
        (output, reads)
    };
    let mut cache = Cache::new(5);
    cache.push_image(Layer::new(0, [], 0, false));
    cache.push_image(Layer::new(1, [read(1, 0)], 1, false));
    cache.push_image(Layer::new(2, [read(2, 1)], 2, false));
    cache.push_image(Layer::new(3, [read(3, 4)], 3, false));
    cache.push_image(Layer::new(4, [], 4, false));
    assert!((0..3).all(|image| cache.image_static(image)));
    assert!(!cache.image_static(3), "a forward LayerOutput is dynamic");
    assert!(cache.image_static(4));

    cache.replace_image(0, Layer::new(0, [], 0, true));
    assert!((0..3).all(|image| !cache.image_static(image)));
    assert!(cache.image_static(4));

    cache.replace_image(0, Layer::new(0, [], 0, false));
    assert!((0..3).all(|image| cache.image_static(image)));
}

#[test]
fn tint_and_static_raw_are_cacheable_until_an_animated_input_or_unknown_native_pass() {
    for animated in [false, true] {
        let timed = timed_image::TimedSource::new(&raw(animated));
        let mut cache = Cache::new(1);
        cache.push_image(Layer::new(0, [draw(1, 0)], 1, timed.is_animated()));
        assert_eq!(cache.image_static(0), !animated);
        assert_eq!(cache.images[0].cacheable_prefix(), usize::from(!animated));

        let tint = Reads::native(6., [1, 3, 1], &[(3, timed)]);
        let layer = Layer::new(0, [draw(1, 0), (2, tint)], 2, false);
        assert_eq!(layer.cacheable_prefix(), if animated { 1 } else { 2 });
    }

    for mode in [1., 2., 7., 8., 9., 42.] {
        let reads = Reads::native(mode, [1; 3], &[]);
        let tint = Reads::native(6., [2; 3], &[]);
        let layer = Layer::new(0, [draw(1, 0), (2, reads), (3, tint)], 3, false);
        assert_eq!(layer.cacheable_prefix(), 1, "mode {mode}");
    }
}

#[test]
fn live_prefix_read_blocks_suffix_overwrite_and_final_target_is_live() {
    let (output, mut reads) = draw(3, 2);
    reads.dynamic = true;
    reads.authored_texture(
        &PassTexture::LocalTarget {
            id: wlr_content::LocalTargetId {
                scope: 0,
                version: 1,
            },
            extent: [1, 1],
            sampling: sampling(),
            anisotropy: 1,
        },
        Some(2),
    );
    // The dynamic pass reads the prefix's slot 2 and a later pass replaces it.
    let layer = Layer::new(
        0,
        [draw(1, 0), draw(2, 1), (output, reads), draw(2, 3)],
        2,
        false,
    );
    assert_eq!(layer.cacheable_prefix(), 1);

    let (output, mut reads) = draw(1, 2);
    reads.dynamic = true;
    let layer = Layer::new(0, [draw(1, 0), draw(2, 1), (output, reads)], 1, false);
    assert_eq!(
        layer.cacheable_prefix(),
        0,
        "the final slot is externally visible"
    );
}

#[test]
fn final_pulse_reuse_keeps_the_prefix_and_rewinds_an_invalidated_reader() {
    let (upload, first, pulse_input, separate_output) = (0, 1, 2, 3);
    let producer = |output, retained| {
        Layer::new(
            0,
            [
                draw(first, upload),
                draw(pulse_input, first),
                (output, Reads::native(7., [pulse_input; 3], &[])),
            ],
            retained,
            false,
        )
    };
    assert_eq!(
        producer(separate_output, separate_output).cacheable_prefix(),
        2
    );

    let mut cache = Cache::new(2);
    // Preparation pins the Pulse input for the cache. LayerOutput binds the
    // Pulse output, which the dynamic last pass writes before any external read.
    cache.push_image(producer(first, pulse_input));
    assert_eq!(cache.images[0].cacheable_prefix(), 2);
    let mut reads = Reads::default();
    reads.authored_texture(
        &PassTexture::LayerOutput(LayerOutputRead {
            image: 0,
            extent: [1, 1],
            sampling: sampling(),
        }),
        None,
    );
    cache.push_image(Layer::new(1, [(4, reads)], 4, false));

    cache.prepare(1, &[true; 2]);
    cache.commit();
    cache.prepare(2, &[true; 2]);
    assert_eq!(cache.planned_prefix(0), 2);
    assert_eq!(
        cache.planned_prefix(1),
        0,
        "LayerOutput sees each new Pulse revision"
    );
    cache.invalidate(0, 1);
    cache.prepare(2, &[true; 2]);
    assert_eq!(
        cache.planned_prefix(0),
        0,
        "Pulse overwrote the input of draw B"
    );
}

#[test]
fn cache_publication_and_layer_output_revisions_follow_successful_submit() {
    let mut cache = Cache::new(3);
    cache
        .images
        .push(Layer::new(0, [draw(1, 0), draw(2, 1)], 2, false));
    let mut upstream = Reads::default();
    upstream.authored_texture(
        &PassTexture::LayerOutput(LayerOutputRead {
            image: 0,
            extent: [1, 1],
            sampling: sampling(),
        }),
        None,
    );
    cache.images.push(Layer::new(
        1,
        [draw(4, 3), (5, upstream), draw(6, 5)],
        6,
        false,
    ));
    cache.images.push(Layer::new(
        2,
        [(
            7,
            Reads {
                layers: vec![1],
                ..Reads::default()
            },
        )],
        7,
        false,
    ));
    let plan = |cache: &mut Cache, revision| {
        cache.prepare(revision, &[true; 3]);
        [
            cache.planned_prefix(0),
            cache.planned_prefix(1),
            cache.planned_prefix(2),
        ]
    };
    assert_eq!(plan(&mut cache, 1), [0, 0, 0]);
    assert_eq!(
        cache.reusable_prefix(0),
        0,
        "planning alone publishes nothing"
    );
    assert_eq!(plan(&mut cache, 1), [0, 0, 0]);
    cache.commit();
    assert_eq!(plan(&mut cache, 2), [2, 3, 1]);
    cache.invalidate(0, 1);
    assert_eq!(plan(&mut cache, 2), [1, 1, 0]);
    assert_eq!(cache.images[0].revision, 1);
    assert_eq!(
        plan(&mut cache, 2),
        [1, 1, 0],
        "a failed submission never refreshes hits"
    );
    cache.commit();
    assert_eq!(cache.images[0].revision, 2);
    assert_eq!(plan(&mut cache, 3), [2, 3, 1]);
    cache.source_changed(0);
    assert_eq!(plan(&mut cache, 3), [0, 1, 0]);
}

#[test]
fn layer_output_detects_source_writes_without_any_producer_passes() {
    let mut cache = Cache::new(2);
    cache.images.push(Layer::new(0, [], 0, false));
    cache.images.push(Layer::new(
        1,
        [(
            1,
            Reads {
                layers: vec![0],
                ..Reads::default()
            },
        )],
        1,
        false,
    ));
    cache.prepare(1, &[true; 2]);
    cache.commit();
    cache.prepare(2, &[true; 2]);
    assert_eq!(cache.planned_prefix(1), 1);
    cache.source_changed(0);
    cache.prepare(2, &[true; 2]);
    assert_eq!(cache.planned_prefix(1), 0);
    cache.commit();
    cache.prepare(3, &[true; 2]);
    assert_eq!(cache.planned_prefix(1), 1);
}

#[test]
fn a_dormant_consumer_rebuilds_its_cache_after_a_producer_changes() {
    let mut cache = Cache::new(2);
    cache.push_image(Layer::new(0, [], 0, false));
    let mut reads = Reads::default();
    reads.authored_texture(
        &PassTexture::LayerOutput(LayerOutputRead {
            image: 0,
            extent: [1, 1],
            sampling: sampling(),
        }),
        None,
    );
    cache.push_image(Layer::new(1, [(1, reads)], 1, false));
    cache.prepare(1, &[true, true]);
    cache.commit();
    assert_eq!(cache.reusable_prefix(1), 1);

    cache.source_changed(0);
    cache.prepare(2, &[true, false]);
    cache.commit();
    cache.prepare(3, &[true, true]);
    assert_eq!(cache.planned_prefix(1), 0);
}

#[test]
fn uniform_helpers_find_active_fields_and_compare_values() {
    let fields = [ScriptedUniform {
        owner: ScriptOwner::Base,
        key: "gain".into(),
        offset: 4,
        components: 1,
    }];
    assert!(
        authored::script_fields(&fields, ScriptOwner::Base, "inactive")
            .next()
            .is_none()
    );
    let gain = authored::script_fields(&fields, ScriptOwner::Base, "gain")
        .next()
        .unwrap();
    let offset = gain.offset.into();
    let mut bytes = [0; 16];
    let mut replace_gain =
        |gain: f32| authored::replace_uniform_value(&mut bytes, offset, &gain.to_le_bytes());
    assert!(!replace_gain(0.));
    assert!(replace_gain(0.5));
    assert!(!replace_gain(0.5));

    assert!(authored::layer_model_fields(&[]).next().is_none());
    let hosts = [HostUniform {
        offset: 0,
        kind: HostUniformKind::LayerModelMatrix,
    }];
    let offset = authored::layer_model_fields(&hosts).next().unwrap();
    let mut bytes = [0; 64];
    let matrix = crate::layer_model_matrix([1., 2., 3.], [1.; 3], 0.);
    let value = bytemuck::bytes_of(&matrix);
    assert!(authored::replace_uniform_value(&mut bytes, offset, value));
    assert!(!authored::replace_uniform_value(&mut bytes, offset, value));
}

#[test]
#[ignore = "Root GPU appointment only, held WLR_SHADER_WORKER and fresh WLR_EFFECT_CACHE_EVIDENCE; bounded worker/GPU lifetime externally"]
fn cached_tint_pixels_revisions_and_history_match_uncached_two_output_production() {
    use crate::scene_snapshot_tests::controls;
    let root = evidence("tint-history");
    // Freeze independent two replacement-mix/UNORM-store results before GPU use.
    let initial = [96u8, 48, 88, 255];
    let changed = [128u8, 48, 72, 255];
    controls::write_new(&root.join("initial.expected.rgba"), &initial.repeat(8)).unwrap();
    controls::write_new(&root.join("changed.expected.rgba"), &changed.repeat(8)).unwrap();
    let worker = controls::worker().unwrap();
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
            effect_index: 0,
            pass_index: 0,
        },
        wlr_content::Vec3Target::TintColor {
            image: index,
            effect: 0,
        },
        "export function update(value) { return value; }".into(),
        [0., 0.5, 0.25],
    )
    .unwrap();
    let slot = module.slot;
    let mut tint_image = image();
    let ImageEffect::Tint(first) = &mut tint_image.effects[0] else {
        unreachable!()
    };
    first.slot = Some(slot);
    scene.images.push(tint_image);
    scene.property_modules.push(module);
    let mut particle = crate::particles::layer_test_system();
    particle.perspective = false;
    particle.max_count = 1;
    particle.rate = 1.;
    particle.lifetime = [4.; 2];
    // Keep the real simulation/draw path, outside this literal image probe.
    particle.placement.model[3][0] = 1000.;
    particle.placement.model[3][1] = 1000.;
    let particle_start = scene.particles.len();
    scene.particles.push(particle);
    let order = scene
        .draw_order
        .as_mut()
        .expect("history fixture explicit order");
    order.push(wlr_content::SceneDraw::Image(index));
    order.push(wlr_content::SceneDraw::Particles {
        start: particle_start,
        len: 1,
    });
    let gpu = Gpu::new(Gpu::instance(), None).unwrap();
    let mut cached = SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    let mut uncached = SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    uncached.effect_cache.disable();
    let small = ImageTarget::new(&gpu, 4, 2, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    let large = ImageTarget::new(&gpu, 8, 4, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    let mut metrics = String::new();
    let uploads = cached.source_upload_count();
    for (step, seconds) in [0, 1, 1, 2].into_iter().enumerate() {
        if step == 2 {
            assert!(cached.set_vec3(slot, [f32::NAN, 0., 0.]).is_err());
            cached.set_vec3(slot, [0., 0.5, 0.25]).unwrap();
            uncached.set_vec3(slot, [0., 0.5, 0.25]).unwrap();
        }
        if step == 3 {
            cached.set_vec3(slot, [0.5, 0.5, 0.]).unwrap();
            uncached.set_vec3(slot, [0.5, 0.5, 0.]).unwrap();
        }
        if step == 1 {
            cached
                .set_audio_spectrum(&wlr_content::AudioSpectrum::from_bands16(
                    [1.; 16], [0.; 16],
                ))
                .unwrap();
            uncached
                .set_audio_spectrum(&wlr_content::AudioSpectrum::from_bands16(
                    [1.; 16], [0.; 16],
                ))
                .unwrap();
        }
        let expected = if step == 3 { changed } else { initial };
        let mut cached_pixels = Vec::new();
        for (is_cached, renderer) in [(true, &mut cached), (false, &mut uncached)] {
            let stats = renderer
                .produce_into(&gpu, Duration::from_secs(seconds), &[&small, &large])
                .unwrap();
            assert_eq!(stats.productions, 1);
            assert_eq!(stats.outputs, 2);
            assert_eq!(
                stats.particle_snapshots, 1,
                "source simulation is never cached"
            );
            assert_eq!(
                stats.effect_passes,
                if is_cached && (step == 1 || step == 2) {
                    6
                } else {
                    8
                }
            );
            metrics.push_str(&format!("step={step} cached={is_cached} stats={stats:?}\n"));
            for (label, output, size) in [("small", &small, [4, 2]), ("large", &large, [8, 4])] {
                let pixels = readback(&gpu, output, size).unwrap();
                controls::write_new(
                    &root.join(format!("{step}-{is_cached}-{label}.rgba")),
                    &pixels,
                )
                .unwrap();
                assert_eq!(pixels, expected.repeat((size[0] * size[1]) as usize));
                if is_cached {
                    cached_pixels.push(pixels);
                } else {
                    assert_eq!(pixels, cached_pixels.remove(0));
                }
            }
        }
        assert_eq!(cached.layer_revision, step as u64 + 1);
        assert_eq!(cached.history_last_time, Some(Duration::from_secs(seconds)));
        assert_eq!(cached.source_upload_count(), uploads);
        for (&left, &right) in cached.histories.iter().zip(&uncached.histories) {
            assert_eq!(
                readback(&gpu, &cached.targets[left], [2, 2]).unwrap(),
                readback(&gpu, &uncached.targets[right], [2, 2]).unwrap()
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
                pixel.repeat(4),
                "history advances while Tint final is reused"
            );
        }
    }
    controls::write_new(&root.join("statistics.txt"), metrics.as_bytes()).unwrap();
}

fn synthetic_draw(pass: &mut AuthoredPass, body: &str, uniform: Option<(&str, ValueType)>) {
    let declaration = if let Some((name, ty)) = uniform {
        pass.pipeline.uniform_blocks = vec![UniformBlock {
            stage: Stage::Fragment,
            binding: 1,
            byte_len: 16 * ty.locations(),
            fields: vec![UniformField {
                name: name.into(),
                ty,
                array_len: 1,
                offset: 0,
                material: None,
                value: None,
            }],
        }];
        let glsl = ty.glsl();
        format!("layout(set=0,binding=1,std140) uniform Params {{ {glsl} {name}; }} params;")
    } else {
        String::new()
    };
    pass.pipeline.fragment = format!(
        "#version 450\n{declaration}
        layout(set=0,binding=4) uniform texture2D image;
        layout(set=0,binding=5) uniform sampler sampling;
        layout(location=0) in vec2 uv;
        layout(location=0) out vec4 color;
        vec4 sample_at(vec2 pos) {{ return texture(sampler2D(image,sampling),pos); }}
        void main() {{ {body} }}"
    );
    pass.program = compiler::compile(&pass.pipeline, CompilerRoute::NagaGlsl).unwrap();
    let vertices = [
        [-1.0f32, 1., 0., 0., 0.],
        [-1., -1., 0., 0., 1.],
        [1., 1., 0., 1., 0.],
        [1., 1., 0., 1., 0.],
        [-1., -1., 0., 0., 1.],
        [1., -1., 0., 1., 1.],
    ];
    pass.geometry.bytes = bytemuck::cast_slice(&vertices).to_vec();
}

fn evidence(label: &str) -> std::path::PathBuf {
    let root = std::path::PathBuf::from(
        std::env::var_os("WLR_EFFECT_CACHE_EVIDENCE").expect("fresh evidence path required"),
    )
    .join(label);
    std::fs::create_dir_all(root.parent().expect("evidence label has a parent")).unwrap();
    crate::scene_snapshot_tests::controls::directory(&root).unwrap();
    root
}

const TEXT_STORAGE: [u32; 2] = [8, 4];
const TEXT_EXTENT: [u32; 2] = [7, 3];

fn text_canvas(ink_at: [usize; 2], ink: [u8; 4]) -> DecodedImage {
    let [width, height] = TEXT_STORAGE;
    let [logical_width, logical_height] = TEXT_EXTENT;
    // Bright padding makes accidental reads past the logical extent visible.
    let mut pixels = vec![[255; 4]; (width * height) as usize];
    for row in pixels
        .chunks_exact_mut(width as usize)
        .take(logical_height as usize)
    {
        row[..logical_width as usize].fill([0, 0, 0, 255]);
    }
    pixels[ink_at[1] * width as usize + ink_at[0]] = ink;
    DecodedImage {
        width,
        height,
        rgba: pixels.into_iter().flatten().collect(),
    }
}

fn blur_121(input: &[[u8; 4]], [dx, dy]: [usize; 2], gain: f32) -> Vec<[u8; 4]> {
    let [width, height] = TEXT_EXTENT.map(|extent| extent as usize);
    let pixel = |x, y| input[y * width + x];
    let mut output = Vec::with_capacity(input.len());
    for y in 0..height {
        for x in 0..width {
            let before = pixel(x.saturating_sub(dx), y.saturating_sub(dy));
            let center = pixel(x, y);
            let after = pixel((x + dx).min(width - 1), (y + dy).min(height - 1));
            output.push(std::array::from_fn(|channel| {
                let weighted = u16::from(before[channel])
                    + 2 * u16::from(center[channel])
                    + u16::from(after[channel]);
                let gain = if channel < 3 { gain } else { 1. };
                // Store each pass in UNORM8. The fixture avoids half-way ties.
                (f32::from(weighted) * 0.25 * gain).round() as u8
            }));
        }
    }
    output
}

fn expected_text_blur(canvas: &DecodedImage, gain: f32) -> Vec<u8> {
    let [width, height] = TEXT_EXTENT.map(|extent| extent as usize);
    let copy: Vec<[u8; 4]> = canvas
        .rgba
        .chunks_exact(canvas.width as usize * 4)
        .take(height)
        .flat_map(|row| row[..width * 4].as_chunks::<4>().0.iter().copied())
        .collect();
    let horizontal = blur_121(&copy, [1, 0], 1.);
    blur_121(&horizontal, [0, 1], gain)
        .into_iter()
        .flatten()
        .collect()
}

fn text_scene() -> Scene {
    let mut scene = scene();
    let mut layer = authored::tests::local_image();
    // Live text shape: a decoded RGBA8 canvas whose COPY metadata rides on the
    // first authored effect, so in-place replacement keeps every binding.
    let ImageSource::TextureWithInfo { mut copy, .. } = layer.source else {
        unreachable!()
    };
    layer.source = ImageSource::Texture(text_canvas([2, 1], [224, 128, 64, 255]));
    // The quad covers the 7×3 output exactly, so output pixel (x, y) samples
    // texel (x, y) in the final pass. All blur taps also land at texel centers.
    layer.origin = [3.5, 1.5, 0.];
    let [ImageEffect::AuthoredPass(x), ImageEffect::AuthoredPass(y)] = layer.effects.as_mut_slice()
    else {
        unreachable!()
    };
    let sampling = TextureSampling {
        address: TextureAddress::ClampToEdge,
        mag: TextureFilter::Nearest,
        min: TextureFilter::Nearest,
        mip: TextureFilter::Nearest,
    };
    copy.info.flags |= 1; // No interpolation.
    copy.info.sampling = sampling;
    x.source_copy = Some(copy);
    // local_image normally downsamples X. Keep both axes at the logical
    // extent to test the two kernels without resampling between them.
    for pass in [&mut **x, &mut **y] {
        pass.output_extent = TEXT_EXTENT;
        let PassContext::LocalEffect(local) = &mut pass.context else {
            unreachable!()
        };
        local.output_sampling = sampling;
        let Some(PassTexture::LocalTarget {
            extent,
            sampling: input_sampling,
            anisotropy,
            ..
        }) = pass.textures.get_mut(&1)
        else {
            unreachable!()
        };
        *extent = TEXT_EXTENT;
        *input_sampling = sampling;
        *anisotropy = 1;
    }
    synthetic_draw(
        x,
        "vec2 d = vec2(1.0/7.0,0.0); color = (sample_at(uv-d)+2.0*sample_at(uv)+sample_at(uv+d))*0.25;",
        None,
    );
    synthetic_draw(
        y,
        "vec2 d = vec2(0.0,1.0/3.0); vec4 blur = (sample_at(uv-d)+2.0*sample_at(uv)+sample_at(uv+d))*0.25; color = vec4(blur.rgb*params.gain,blur.a);",
        Some(("gain", ValueType::Float)),
    );
    y.uniforms.push(PreparedUniform {
        binding: 1,
        bytes: bytemuck::bytes_of(&[1.0f32, 0., 0., 0.]).to_vec(),
        time_offsets: vec![],
        audio_spectrum: vec![],
        host_values: vec![],
        scripted: vec![ScriptedUniform {
            offset: 0,
            components: 1,
            owner: ScriptOwner::Effect { effect: 0, pass: 1 },
            key: "gain".into(),
        }],
        animated: vec![],
    });
    let ImageEffect::Tint(mut disabled) = tint([0.; 3]) else {
        unreachable!()
    };
    disabled.enabled = false;
    layer.effects.insert(0, ImageEffect::Tint(disabled));
    [scene.width, scene.height] = TEXT_EXTENT;
    scene.images[0] = layer;
    scene
}

fn capture_production(
    renderer: &mut SceneRenderer,
    gpu: &Gpu,
    output: &ImageTarget,
    time: Duration,
    expected_passes: u64,
) -> Vec<u8> {
    let stats = renderer.produce_into(gpu, time, &[output]).unwrap();
    assert_eq!(stats.effect_passes, expected_passes, "{time:?}");
    readback(
        gpu,
        output,
        [output.texture.width(), output.texture.height()],
    )
    .unwrap()
}

fn visibility_state(image: &SceneImage, visible: bool) -> ImageLayerState {
    ImageLayerState {
        origin: image.origin,
        size: image.size,
        scale: image.scale,
        angles: image.angles,
        color: image.color,
        visible,
    }
}

#[test]
fn hidden_effect_chain_runs_only_after_visibility_changes() {
    let mut scene = scene();
    scene.images[0].initially_visible = false;
    let gpu = Gpu::new(Gpu::instance(), None).unwrap();
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let output = ImageTarget::new(&gpu, 4, 2, format).unwrap();
    let mut renderer = SceneRenderer::new(&gpu, &scene, format).unwrap();
    assert_eq!(
        capture_production(&mut renderer, &gpu, &output, Duration::ZERO, 0),
        vec![0; 32]
    );
    renderer
        .set_image_layer(&gpu, 0, &visibility_state(&scene.images[0], true))
        .unwrap();
    let revealed = capture_production(&mut renderer, &gpu, &output, Duration::ZERO, 2);
    scene.images[0].initially_visible = true;
    let mut reference = SceneRenderer::new(&gpu, &scene, format).unwrap();
    assert_eq!(
        revealed,
        capture_production(&mut reference, &gpu, &output, Duration::ZERO, 2)
    );
    renderer
        .set_image_layer(&gpu, 0, &visibility_state(&scene.images[0], false))
        .unwrap();
    assert_eq!(
        capture_production(&mut renderer, &gpu, &output, Duration::ZERO, 0),
        vec![0; 32]
    );
}

#[test]
fn hidden_history_layer_shows_accumulated_feedback_on_first_visible_frame() {
    let mut scene = history_visibility_scene();
    let gpu = Gpu::new(Gpu::instance(), None).unwrap();
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let output = ImageTarget::new(&gpu, 4, 2, format).unwrap();
    let mut renderer = SceneRenderer::new(&gpu, &scene, format).unwrap();
    scene.images[0].initially_visible = true;
    let mut reference = SceneRenderer::new(&gpu, &scene, format).unwrap();

    for seconds in [0, 1] {
        let time = Duration::from_secs(seconds);
        renderer.produce(&gpu, time).unwrap();
        reference.produce(&gpu, time).unwrap();
    }

    renderer
        .set_image_layer(&gpu, 0, &visibility_state(&scene.images[0], true))
        .unwrap();
    let show_time = Duration::from_secs(2);
    let revealed = capture_production(&mut renderer, &gpu, &output, show_time, 2);
    let continuous = capture_production(&mut reference, &gpu, &output, show_time, 2);
    assert_eq!(revealed, continuous, "hidden frames contribute to feedback");

    let mut fresh = SceneRenderer::new(&gpu, &scene, format).unwrap();
    let first_frame = capture_production(&mut fresh, &gpu, &output, show_time, 2);
    assert_ne!(
        revealed, first_frame,
        "fresh history changes the first visible frame"
    );
}

fn history_visibility_scene() -> Scene {
    use wlr_content::{
        LocalHistoryId, LocalPass, LocalTargetCopy, LocalTargetId, MaterialLevel, SourceCopy,
        TexelLayout, TextureInfo,
    };

    let mut scene = scene();
    let layer = &mut scene.images[0];
    layer.initially_visible = false;
    let extent = [1, 1];
    let sampling = TextureSampling {
        address: TextureAddress::ClampToEdge,
        mag: TextureFilter::Nearest,
        min: TextureFilter::Nearest,
        mip: TextureFilter::Nearest,
    };
    layer.source = ImageSource::TextureWithInfo {
        image: MaterialLevel {
            width: 1,
            height: 1,
            bytes: vec![0, 0, 0, 255],
        },
        copy: SourceCopy {
            texels: TexelLayout::Rgba8,
            info: TextureInfo {
                storage: extent,
                logical: extent,
                flags: 3,
                sampling,
                mip_extents: vec![extent],
            },
            additional_mips: vec![],
        },
    };

    let local = LocalPass {
        scope: 0,
        draw: 0,
        ingress_extent: extent,
        output_sampling: sampling,
        pixel_quad: false,
    };
    let history = LocalHistoryId {
        scope: 0,
        target: 0,
    };
    let scratch = LocalTargetId {
        scope: 0,
        version: 1,
    };
    let mut accumulate = authored::tests::ready();
    accumulate.context = PassContext::LocalEffect(local);
    accumulate.output_extent = extent;
    accumulate.textures.insert(
        1,
        PassTexture::LocalHistory {
            id: history,
            extent,
            sampling,
            anisotropy: 1,
        },
    );
    synthetic_draw(
        &mut accumulate,
        "float red = mix(sample_at(uv).r, 0.25 * (1.0 + params.g_Time), 0.5);
         color = vec4(red, 0.0, 0.0, 1.0);",
        Some(("g_Time", ValueType::Float)),
    );
    accumulate.uniforms.push(PreparedUniform {
        binding: 1,
        bytes: vec![0; 16],
        time_offsets: vec![0],
        audio_spectrum: vec![],
        host_values: vec![],
        scripted: vec![],
        animated: vec![],
    });

    let mut display = authored::tests::ready();
    display.context = PassContext::LocalEffect(LocalPass { draw: 2, ..local });
    display.output_extent = extent;
    display.textures.insert(
        1,
        PassTexture::LocalTarget {
            id: scratch,
            extent,
            sampling,
            anisotropy: 1,
        },
    );
    synthetic_draw(&mut display, "color = sample_at(uv);", None);
    layer.effects = vec![
        ImageEffect::AuthoredPass(Box::new(accumulate)),
        ImageEffect::LocalCopy(LocalTargetCopy {
            local: LocalPass { draw: 1, ..local },
            source: scratch,
            destination: history,
            extent,
        }),
        ImageEffect::AuthoredPass(Box::new(display)),
    ];
    scene
}

#[test]
fn hidden_composition_group_leaves_its_target_and_effects_untouched() {
    use wlr_content::{SceneDraw, SceneSnapshotRead};

    let mut scene = scene();
    scene.clear_color[3] = 1.;
    let mut group = image();
    group.initially_visible = false;
    group.effects.clear();
    let mut base = authored::tests::ready();
    base.context = PassContext::Base;
    base.output_extent = [4, 2];
    synthetic_draw(&mut base, "color = sample_at(uv);", None);
    let sampler = &mut base.pipeline.samplers[0];
    sampler.slot = 0;
    sampler.texture_binding = 2;
    sampler.sampler_binding = 3;
    sampler.asset = Some("_rt_FullFrameBuffer".into());
    base.pipeline.fragment = base
        .pipeline
        .fragment
        .replace("binding=4", "binding=2")
        .replace("binding=5", "binding=3");
    base.program = compiler::compile(&base.pipeline, CompilerRoute::NagaGlsl).unwrap();
    base.textures.clear();
    base.textures.insert(
        0,
        PassTexture::SceneSnapshot(SceneSnapshotRead {
            before_draw: 1,
            extent: [4, 2],
            sampling: sampling(),
            layer_quad: true,
            layer_reflection: false,
            group: true,
        }),
    );
    group.source = ImageSource::AuthoredBase(Box::new(base));
    scene.images.push(group);
    scene.draw_order = Some(vec![
        SceneDraw::GroupMember { group: 1, image: 0 },
        SceneDraw::Image(1),
    ]);

    let gpu = Gpu::new(Gpu::instance(), None).unwrap();
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let output = ImageTarget::new(&gpu, 4, 2, format).unwrap();
    let mut renderer = SceneRenderer::new(&gpu, &scene, format).unwrap();
    let group_target = renderer.snapshot.as_ref().unwrap().groups[&1];
    let sentinel = DecodedImage {
        width: 4,
        height: 2,
        rgba: [25, 50, 75, 255].repeat(8),
    };
    renderer.targets[group_target].write_source(&gpu, 0, &sentinel);
    assert_eq!(
        capture_production(&mut renderer, &gpu, &output, Duration::ZERO, 0),
        [0, 0, 0, 255].repeat(8)
    );
    assert_eq!(
        readback(&gpu, &renderer.targets[group_target], [4, 2]).unwrap(),
        sentinel.rgba
    );
    renderer
        .set_image_layer(&gpu, 1, &visibility_state(&scene.images[1], true))
        .unwrap();
    let shown = capture_production(&mut renderer, &gpu, &output, Duration::ZERO, 3);
    assert_ne!(shown, sentinel.rgba);
    assert_ne!(shown, [0, 0, 0, 255].repeat(8));
}

#[test]
fn a_timed_image_reveals_the_current_frame_without_hidden_uploads() {
    let mut scene = scene();
    scene.images[0].source = ImageSource::Raw(raw(true));
    scene.images[0].initially_visible = false;
    let gpu = Gpu::new(Gpu::instance(), None).unwrap();
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let output = ImageTarget::new(&gpu, 4, 2, format).unwrap();
    let mut renderer = SceneRenderer::new(&gpu, &scene, format).unwrap();
    let initial_uploads = renderer.source_upload_count().unwrap();
    capture_production(&mut renderer, &gpu, &output, Duration::from_millis(110), 0);
    assert_eq!(renderer.source_upload_count(), Some(initial_uploads));

    let show_time = Duration::from_millis(150);
    renderer
        .set_image_layer(&gpu, 0, &visibility_state(&scene.images[0], true))
        .unwrap();
    let shown = capture_production(&mut renderer, &gpu, &output, show_time, 2);
    assert_eq!(renderer.source_upload_count(), Some(initial_uploads + 1));
    scene.images[0].initially_visible = true;
    let mut reference = SceneRenderer::new(&gpu, &scene, format).unwrap();
    let first = capture_production(&mut reference, &gpu, &output, Duration::ZERO, 2);
    assert_ne!(shown, first);
    assert_eq!(
        shown,
        capture_production(&mut reference, &gpu, &output, show_time, 2)
    );
}

#[test]
#[ignore = "requires Vulkan hardware; exercises final AudioPulse reuse through scene preparation"]
fn prepared_final_pulse_reuses_the_first_draw_and_caches_its_input() {
    let mut scene = scene();
    let extent = [scene.width, scene.height];
    let layer = &mut scene.images[0];
    layer.source = ImageSource::Raw(RawImageSource::new(
        RawImage::Static(DecodedImage {
            width: extent[0],
            height: extent[1],
            rgba: [128, 64, 32, 255].repeat((extent[0] * extent[1]) as usize),
        }),
        sampling(),
    ));
    let authored_draw = |body: &str| {
        let mut pass = authored::tests::ready();
        pass.output_extent = extent;
        pass.textures
            .insert(1, PassTexture::CurrentImage(sampling()));
        synthetic_draw(&mut pass, body, None);
        ImageEffect::AuthoredPass(Box::new(pass))
    };
    layer.effects = vec![
        authored_draw("color = sample_at(uv).bgra;"),
        authored_draw("vec4 c = sample_at(uv); color = vec4(c.rgb * 0.5, c.a);"),
        ImageEffect::AudioPulse(wlr_content::AudioPulse {
            mask_uv_scale: [1.; 2],
            mask: None,
            channel: 3,
            frequencies: [0, 15],
            bounds: [0., 1.],
            exponent: 1.,
            amount: 1.,
            blend_mode: 0,
            tints: [[1.; 3], [0., 0.5, 1.]],
            pulse_alpha: false,
            pulse_color: true,
        }),
    ];

    let gpu = Gpu::new(Gpu::instance(), None).expect("explicit Vulkan gate");
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let output = ImageTarget::new(&gpu, extent[0], extent[1], format).unwrap();
    let mut renderer = SceneRenderer::new(&gpu, &scene, format).unwrap();
    let [
        PreparedPass::Authored(first),
        PreparedPass::Authored(second),
        PreparedPass::Native(pulse),
    ] = renderer.images[0].passes.as_slice()
    else {
        panic!("expected two prepared authored draws followed by native AudioPulse");
    };
    assert_ne!(first.output, second.output);
    assert_eq!(pulse.output, first.output, "Pulse reuses draw A's slot");
    assert_eq!(pulse.inputs, [second.output; 3], "Pulse samples draw B");

    let first_frame = capture_production(&mut renderer, &gpu, &output, Duration::ZERO, 3);
    let spectrum = wlr_content::AudioSpectrum::from_bands16([1.; 16], [1.; 16]);
    let time = Duration::from_millis(375);
    renderer.set_audio_spectrum(&spectrum).unwrap();
    let cached_frame = capture_production(&mut renderer, &gpu, &output, time, 1);
    assert_ne!(cached_frame, first_frame, "Pulse responds to the spectrum");

    let mut fresh = SceneRenderer::new(&gpu, &scene, format).unwrap();
    fresh.set_audio_spectrum(&spectrum).unwrap();
    assert_eq!(
        cached_frame,
        capture_production(&mut fresh, &gpu, &output, time, 3),
        "cached authored draws produce the same frame as fresh draws"
    );
}

#[test]
#[ignore = "Root GPU appointment only, Vulkan GPU and fresh WLR_EFFECT_CACHE_EVIDENCE; bounded GPU lifetime externally"]
fn cached_text_blurs_match_uncached_across_pixel_and_uniform_updates() {
    let root = evidence("text-blur");
    let scene = text_scene();
    let gpu = Gpu::new(Gpu::instance(), None).unwrap();
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let mut cached = SceneRenderer::new(&gpu, &scene, format).unwrap();
    let mut uncached = SceneRenderer::new(&gpu, &scene, format).unwrap();
    uncached.effect_cache.disable();
    assert_eq!(
        cached.images[0].passes.len(),
        3,
        "disabled Tint creates no pass"
    );
    let [
        crate::PreparedPass::Authored(copy),
        crate::PreparedPass::Authored(x),
        crate::PreparedPass::Authored(y),
    ] = cached.images[0].passes.as_slice()
    else {
        panic!("expected prepared COPY, X and Y")
    };
    assert_eq!(copy.output, y.output, "scratch aliases COPY and Y");
    assert_ne!(copy.output, x.output);

    let output = ImageTarget::new(&gpu, scene.width, scene.height, format).unwrap();
    // Put the replacement impulse on the top edge to exercise clamp-to-edge.
    let replacement = text_canvas([4, 0], [64, 192, 224, 255]);
    let ImageSource::Texture(initial) = &scene.images[0].source else {
        unreachable!()
    };
    let initial_expected = expected_text_blur(initial, 1.);
    let replacement_expected = expected_text_blur(&replacement, 1.);
    let dimmed_expected = expected_text_blur(&replacement, 0.5);
    let owner = ScriptOwner::Effect { effect: 0, pass: 1 };
    for (step, expected_passes) in [3, 0, 0, 3, 0, 0, 3, 0].into_iter().enumerate() {
        for renderer in [&mut cached, &mut uncached] {
            match step {
                3 => renderer
                    .replace_image_texture(&gpu, 0, &replacement)
                    .unwrap(),
                5 => renderer
                    .set_script_constant(&gpu, 0, owner, "gain", &[1.])
                    .unwrap(),
                6 => renderer
                    .set_script_constant(&gpu, 0, owner, "gain", &[0.5])
                    .unwrap(),
                7 => assert!(
                    renderer
                        .set_script_constant(&gpu, 0, owner, "gain", &[0.25, 1.])
                        .is_err()
                ),
                _ => {}
            }
        }
        let time = Duration::from_secs(step as u64);
        let expected = match step {
            0..=2 => &initial_expected,
            3..=5 => &replacement_expected,
            _ => &dimmed_expected,
        };
        let pixels = capture_production(&mut cached, &gpu, &output, time, expected_passes);
        // The full-frame checks include each impulse's diagonal. Initially
        // (3, 0) is [14, 8, 4, 255]. Y reading COPY would leave it black.
        assert_eq!(&pixels, expected, "cached frame {step}");
        assert_eq!(
            &capture_production(&mut uncached, &gpu, &output, time, 3),
            expected,
            "uncached frame {step}"
        );
        crate::scene_snapshot_tests::controls::write_new(
            &root.join(format!("{step}.rgba")),
            &pixels,
        )
        .unwrap();
    }

    let mut recreated = SceneRenderer::new(&gpu, &scene, format).unwrap();
    assert_eq!(
        capture_production(&mut recreated, &gpu, &output, Duration::ZERO, 3),
        initial_expected
    );
}

#[test]
#[ignore = "Root GPU appointment only, Vulkan GPU and fresh WLR_EFFECT_CACHE_EVIDENCE; bounded GPU lifetime externally"]
fn grown_text_canvas_rebuilds_and_warms_its_cache_prefix() {
    let root = evidence("grown-text");
    let gpu = Gpu::new(Gpu::instance(), None).unwrap();
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let mut scene = text_scene();
    let ImageEffect::AuthoredPass(y) = &mut scene.images[0].effects[2] else {
        unreachable!()
    };
    y.output_scale = Some(0.9);
    let output = ImageTarget::new(&gpu, scene.width, scene.height, format).unwrap();
    let mut renderer = SceneRenderer::new(&gpu, &scene, format).unwrap();
    let owner = ScriptOwner::Effect { effect: 0, pass: 1 };
    renderer
        .set_script_constant(&gpu, 0, owner, "gain", &[0.5])
        .unwrap();
    let time = Duration::ZERO;
    let before = capture_production(&mut renderer, &gpu, &output, time, 3);
    assert_eq!(
        capture_production(&mut renderer, &gpu, &output, time, 0),
        before
    );

    let grown = &mut scene.images[0];
    let extent = [10, 6];
    grown.source = ImageSource::Texture(DecodedImage {
        width: extent[0],
        height: extent[1],
        rgba: [192, 96, 48, 255].repeat((extent[0] * extent[1]) as usize),
    });
    grown.size = extent.map(|side| side as f32);
    let [
        _,
        ImageEffect::AuthoredPass(x),
        ImageEffect::AuthoredPass(y),
    ] = grown.effects.as_mut_slice()
    else {
        unreachable!()
    };
    let copy = &mut x.source_copy.as_mut().unwrap().info;
    copy.logical = extent;
    copy.storage = extent;
    copy.mip_extents = vec![extent];
    for pass in [&mut **x, &mut **y] {
        let PassContext::LocalEffect(local) = &mut pass.context else {
            unreachable!()
        };
        local.ingress_extent = extent;
        let Some(PassTexture::LocalTarget { extent: input, .. }) = pass.textures.get_mut(&1) else {
            unreachable!()
        };
        *input = extent;
    }
    x.output_extent = extent;
    // Dividing by 0.9 rounds the old 7x3 extent back to 7x3. At 10x6,
    // Y is 11x6, so it needs a different slot and COPY only runs at setup.
    y.output_extent = [11, 6];
    renderer
        .grow_text_canvas(&gpu, 0, grown, &layer_state(grown))
        .unwrap();
    assert_eq!(renderer.image_texture_extent(0), Some(extent));
    assert_eq!(renderer.effect_cache.reusable_prefix(0), 0);

    let pixels = capture_production(&mut renderer, &gpu, &output, time, 2);
    assert_eq!(
        pixels,
        [96, 48, 24, 255].repeat((scene.width * scene.height) as usize)
    );
    assert_eq!(renderer.effect_cache.reusable_prefix(0), 2);
    assert_eq!(
        capture_production(&mut renderer, &gpu, &output, time, 0),
        pixels
    );
    crate::scene_snapshot_tests::controls::write_new(&root.join("grown.rgba"), &pixels).unwrap();
}

fn layer_state(image: &SceneImage) -> ImageLayerState {
    ImageLayerState {
        origin: image.origin,
        size: image.size,
        scale: image.scale,
        angles: image.angles,
        color: image.color,
        visible: true,
    }
}

fn authored_color_and_model_scene() -> Scene {
    let mut scene = scene();
    let layer = &mut scene.images[0];
    let mut base = authored::tests::ready();
    base.context = PassContext::Base;
    base.output_extent = [4, 2];
    synthetic_draw(
        &mut base,
        "color = vec4(sample_at(uv).rgb * params.g_Color, 1.0);",
        Some(("g_Color", ValueType::Vec3)),
    );
    base.uniforms.push(PreparedUniform {
        binding: 1,
        bytes: bytemuck::bytes_of(&[1.0f32, 1., 1., 0.]).to_vec(),
        time_offsets: vec![],
        audio_spectrum: vec![],
        host_values: vec![],
        scripted: vec![],
        animated: vec![],
    });
    layer.source = ImageSource::AuthoredBase(Box::new(base));

    let mut effect = authored::tests::ready();
    effect.output_extent = [4, 2];
    effect
        .textures
        .insert(1, PassTexture::CurrentImage(sampling()));
    synthetic_draw(
        &mut effect,
        "vec4 c = sample_at(uv);
        float green = params.g_LayerModelMatrix[3].x > 2.0 ? 1.0 : 0.0;
        color = vec4(c.r, green, c.b, c.a);",
        Some(("g_LayerModelMatrix", ValueType::Mat4)),
    );
    effect.uniforms.push(PreparedUniform {
        binding: 1,
        bytes: vec![0; 64],
        time_offsets: vec![],
        audio_spectrum: vec![],
        host_values: vec![HostUniform {
            offset: 0,
            kind: HostUniformKind::LayerModelMatrix,
        }],
        scripted: vec![],
        animated: vec![],
    });
    layer.effects = vec![ImageEffect::AuthoredPass(Box::new(effect))];
    scene
}

#[test]
#[ignore = "Root GPU appointment only, Vulkan GPU and fresh WLR_EFFECT_CACHE_EVIDENCE; bounded GPU lifetime externally"]
fn scene_renderer_setters_invalidate_from_changed_active_passes() {
    use crate::scene_snapshot_tests::controls;

    let root = evidence("live-setters");
    let gpu = Gpu::new(Gpu::instance(), None).unwrap();
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let time = Duration::ZERO;

    let scene = text_scene();
    let output = ImageTarget::new(&gpu, scene.width, scene.height, format).unwrap();
    let mut renderer = SceneRenderer::new(&gpu, &scene, format).unwrap();
    let warmed = capture_production(&mut renderer, &gpu, &output, time, 3);
    let owner = ScriptOwner::Effect { effect: 0, pass: 1 };
    renderer
        .set_script_constant(&gpu, 0, owner, "gain", &[1.])
        .unwrap();
    assert_eq!(
        capture_production(&mut renderer, &gpu, &output, time, 0),
        warmed
    );
    renderer
        .set_script_constant(&gpu, 0, owner, "gain", &[0.5])
        .unwrap();
    let dimmed = capture_production(&mut renderer, &gpu, &output, time, 3);
    assert_ne!(dimmed, warmed);

    let mut state = layer_state(&scene.images[0]);
    state.origin[0] += 0.5;
    state.scale[0] = 4. / state.size[0];
    renderer.set_image_layer(&gpu, 0, &state).unwrap();
    let moved = capture_production(&mut renderer, &gpu, &output, time, 0);
    // The quad now covers x in [2, 6). Its cached blur still contributes to the
    // middle row, where output pixel (3, 1) samples blur texel (2, 1).
    let middle_row = &moved[scene.width as usize * 4..];
    assert_eq!(&middle_row[..4], &[0; 4]);
    assert_eq!(&middle_row[12..16], &[28, 16, 8, 255]);
    assert_eq!(&middle_row[24..28], &[0; 4]);
    controls::write_new(&root.join("composite-moved.rgba"), &moved).unwrap();

    let scene = authored_color_and_model_scene();
    let output = ImageTarget::new(&gpu, scene.width, scene.height, format).unwrap();
    let mut renderer = SceneRenderer::new(&gpu, &scene, format).unwrap();
    let warmed = capture_production(&mut renderer, &gpu, &output, time, 2);
    // Pixel (1, 0) stays inside the quad when the origin moves right by one.
    assert_eq!(&warmed[4..8], &[17, 0, 17, 255]);
    let mut state = layer_state(&scene.images[0]);
    state.origin[0] += 1.;
    renderer.set_image_layer(&gpu, 0, &state).unwrap();
    let moved = capture_production(&mut renderer, &gpu, &output, time, 1);
    assert_eq!(&moved[4..8], &[17, 255, 17, 255]);
    renderer.set_image_layer(&gpu, 0, &state).unwrap();
    assert_eq!(
        capture_production(&mut renderer, &gpu, &output, time, 0),
        moved
    );
    controls::write_new(&root.join("model-moved.rgba"), &moved).unwrap();

    state.color[0] = 0.;
    renderer.set_image_layer(&gpu, 0, &state).unwrap();
    let recolored = capture_production(&mut renderer, &gpu, &output, time, 2);
    assert_eq!(&recolored[4..8], &[0, 255, 17, 255]);
    renderer.set_image_layer(&gpu, 0, &state).unwrap();
    assert_eq!(
        capture_production(&mut renderer, &gpu, &output, time, 0),
        recolored
    );
    controls::write_new(&root.join("base-recolored.rgba"), &recolored).unwrap();
}

#[test]
#[ignore = "Root GPU appointment only, Vulkan GPU and fresh WLR_EFFECT_CACHE_EVIDENCE; bounded GPU lifetime externally"]
fn authored_base_is_reused_before_time_dependent_effect_and_static_tail() {
    let root = evidence("authored-base");
    let mut scene = scene();
    let layer = &mut scene.images[0];
    let mut base = authored::tests::ready();
    base.context = PassContext::Base;
    base.output_extent = [4, 2];
    synthetic_draw(&mut base, "color = vec4(sample_at(uv).rgb,1.0);", None);
    layer.source = ImageSource::AuthoredBase(Box::new(base));
    let mut clock = authored::tests::ready();
    clock.output_extent = [4, 2];
    clock
        .textures
        .insert(1, PassTexture::CurrentImage(sampling()));
    synthetic_draw(
        &mut clock,
        "vec4 c = sample_at(uv); color = vec4(c.rgb*params.g_Time,c.a);",
        Some(("g_Time", ValueType::Float)),
    );
    clock.uniforms.push(PreparedUniform {
        binding: 1,
        bytes: vec![0; 16],
        time_offsets: vec![0],
        audio_spectrum: vec![],
        host_values: vec![],
        scripted: vec![],
        animated: vec![],
    });
    layer.effects = vec![ImageEffect::AuthoredPass(Box::new(clock)), tint([1.; 3])];

    let gpu = Gpu::new(Gpu::instance(), None).unwrap();
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let output = ImageTarget::new(&gpu, 4, 2, format).unwrap();
    let mut renderer = SceneRenderer::new(&gpu, &scene, format).unwrap();
    let mut previous = None;
    for seconds in 0..3 {
        let pixels = capture_production(
            &mut renderer,
            &gpu,
            &output,
            Duration::from_secs(seconds),
            if seconds == 0 { 3 } else { 2 },
        );
        if let Some(previous) = previous {
            assert_ne!(pixels, previous, "the clock reaches the post-time Tint");
        }
        crate::scene_snapshot_tests::controls::write_new(
            &root.join(format!("{seconds}.rgba")),
            &pixels,
        )
        .unwrap();
        previous = Some(pixels);
    }
}

#[test]
fn property_animation_authored_constant_renders_after_cached_prefix() {
    use wlr_content::{AnimatedUniform, PropertyAnimation};

    let mut scene = scene();
    let extent = [scene.width, scene.height];
    let layer = &mut scene.images[0];
    let mut base = authored::tests::ready();
    base.context = PassContext::Base;
    base.output_extent = extent;
    synthetic_draw(&mut base, "color = vec4(sample_at(uv).rgb,1.0);", None);
    layer.source = ImageSource::AuthoredBase(Box::new(base));

    let mut effect = authored::tests::ready();
    effect.output_extent = extent;
    effect
        .textures
        .insert(1, PassTexture::CurrentImage(sampling()));
    synthetic_draw(
        &mut effect,
        "color = vec4(params.amount, 0.0, sample_at(uv).r, 1.0);",
        Some(("amount", ValueType::Float)),
    );
    let animation = PropertyAnimation::from_json(
        &serde_json::json!({
            "c0": [{"frame": 0, "value": 0}, {"frame": 30, "value": 1}],
            "options": {"fps": 30, "length": 30, "mode": "single"}
        }),
        &[0.0],
        "effect.json",
        "amount",
    )
    .unwrap();
    effect.uniforms.push(PreparedUniform {
        binding: 1,
        bytes: vec![0; 16],
        time_offsets: vec![],
        audio_spectrum: vec![],
        host_values: vec![],
        scripted: vec![],
        animated: vec![AnimatedUniform {
            offset: 0,
            components: 1,
            key: "amount".into(),
            animation: animation.into(),
        }],
    });
    layer.effects = vec![ImageEffect::AuthoredPass(Box::new(effect))];
    assert_eq!(scene.property_animation_count(), 1);
    assert!(scene.script_constant().is_none());

    let gpu = Gpu::new(Gpu::instance(), None).unwrap();
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let output = ImageTarget::new(&gpu, extent[0], extent[1], format).unwrap();
    let mut renderer = SceneRenderer::new(&gpu, &scene, format).unwrap();
    assert!(renderer.has_animated_images());
    assert!(!renderer.static_image_chain(0));
    let at_zero = capture_production(&mut renderer, &gpu, &output, Duration::ZERO, 2);
    assert_eq!(at_zero, [0, 0, 17, 255].repeat(8));
    let end = Duration::from_secs(1);
    let at_end = capture_production(&mut renderer, &gpu, &output, end, 1);
    assert_eq!(at_end, [255, 0, 17, 255].repeat(8));
    assert_eq!(renderer.capture(&gpu, extent, end, 0).unwrap(), at_end);
}

fn layer_output_scene(body: &str, uniform: Option<(&str, ValueType)>) -> Scene {
    let mut scene = scene();
    let producer = &mut scene.images[0];
    producer.effects.clear();
    let mut consumer = image();
    let mut pass = authored::tests::ready();
    pass.context = PassContext::Base;
    pass.output_extent = [4, 2];
    pass.textures.insert(
        1,
        PassTexture::LayerOutput(LayerOutputRead {
            image: 0,
            extent: producer.source.extent(),
            sampling: sampling(),
        }),
    );
    synthetic_draw(&mut pass, body, uniform);
    consumer.source = ImageSource::AuthoredBase(Box::new(pass));
    consumer.effects.clear();
    scene.images.push(consumer);
    scene
}

#[test]
fn a_visible_consumer_produces_its_hidden_transitive_sources_at_frame_time() {
    let mut scene = layer_output_scene("color = sample_at(uv);", None);
    let producer = &mut scene.images[0];
    producer.source = ImageSource::Raw(raw(true));
    producer.effects.push(tint([0., 0., 1.]));
    producer.initially_visible = false;
    scene.images[1].initially_visible = false;
    let mut last = layer_output_scene("color = sample_at(uv);", None)
        .images
        .pop()
        .unwrap();
    let ImageSource::AuthoredBase(pass) = &mut last.source else {
        unreachable!();
    };
    pass.textures.insert(
        1,
        PassTexture::LayerOutput(LayerOutputRead {
            image: 1,
            extent: [4, 2],
            sampling: sampling(),
        }),
    );
    last.initially_visible = false;
    scene.images.push(last);

    let gpu = Gpu::new(Gpu::instance(), None).unwrap();
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let output = ImageTarget::new(&gpu, 4, 2, format).unwrap();
    let mut renderer = SceneRenderer::new(&gpu, &scene, format).unwrap();
    capture_production(&mut renderer, &gpu, &output, Duration::ZERO, 0);
    renderer
        .set_image_layer(&gpu, 2, &visibility_state(&scene.images[2], true))
        .unwrap();
    let time = Duration::from_millis(150);
    let shown = capture_production(&mut renderer, &gpu, &output, time, 3);
    assert_eq!(renderer.work.needed, [true; 3]);

    for image in &mut scene.images {
        image.initially_visible = true;
    }
    let mut reference = SceneRenderer::new(&gpu, &scene, format).unwrap();
    let first = capture_production(&mut reference, &gpu, &output, Duration::ZERO, 3);
    assert_ne!(shown, first);
    assert_eq!(
        shown,
        capture_production(&mut reference, &gpu, &output, time, 3)
    );
}

#[test]
fn a_skipped_transparent_composite_still_produces_for_its_visible_reader() {
    let mut scene = layer_output_scene("color = vec4(sample_at(uv).rgb, 1.0);", None);
    let mut base = authored::tests::ready();
    base.context = PassContext::Base;
    base.output_extent = [4, 2];
    base.constant_zero_alpha = true;
    synthetic_draw(&mut base, "color = vec4(1.0, 0.0, 0.0, 0.0);", None);
    scene.images[0].source = ImageSource::AuthoredBase(Box::new(base));
    scene.images[0].blend_mode = BlendMode::Translucent;
    scene.images[1].initially_visible = false;
    let ImageSource::AuthoredBase(consumer) = &mut scene.images[1].source else {
        unreachable!();
    };
    let Some(PassTexture::LayerOutput(read)) = consumer.textures.get_mut(&1) else {
        unreachable!();
    };
    read.extent = [4, 2];

    let gpu = Gpu::new(Gpu::instance(), None).unwrap();
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let output = ImageTarget::new(&gpu, 4, 2, format).unwrap();
    for snapshot in [false, true] {
        if snapshot {
            // White Multiply preserves the pixels while selecting snapshot composition.
            scene.clear_color[3] = 1.;
            let mut multiply = image();
            multiply.source = ImageSource::Texture(DecodedImage {
                width: 1,
                height: 1,
                rgba: vec![255; 4],
            });
            multiply.effects.clear();
            multiply.color_blend_mode = Some(crate::COLOR_BLEND_MULTIPLY);
            scene.images.push(multiply);
        }
        let mut renderer = SceneRenderer::new(&gpu, &scene, format).unwrap();
        assert_eq!(renderer.snapshot.is_some(), snapshot);
        let clear = [0, 0, 0, if snapshot { 255 } else { 0 }];
        for (visible, passes, pixel) in [
            (false, 0, clear),
            (true, 2, [255, 0, 0, 255]),
            (false, 0, clear),
        ] {
            renderer
                .set_image_layer(&gpu, 1, &visibility_state(&scene.images[1], visible))
                .unwrap();
            assert_eq!(
                capture_production(&mut renderer, &gpu, &output, Duration::ZERO, passes),
                pixel.repeat(8),
                "snapshot={snapshot}, visible={visible}"
            );
            assert_eq!(
                renderer.production_statistics().unwrap().skipped_composites,
                1
            );
        }
    }
}

#[test]
fn layer_output_producers_require_an_active_texture_or_resolution_read() {
    let resolution = Some(("g_Texture1Resolution", ValueType::Vec4));
    for (body, uniform, active) in [
        ("color = vec4(0.0);", resolution, false),
        ("color = sample_at(uv);", None, true),
        ("color = params.g_Texture1Resolution;", resolution, true),
    ] {
        let scene = layer_output_scene(body, uniform);
        assert_eq!(scene.layer_output_producers(), [true, false]);
        assert_eq!(
            crate::layer_work::LayerWork::new(&scene.images, &[]).active_producers(),
            [active, false],
            "{body}"
        );
    }
}

#[test]
#[ignore = "Root GPU appointment only, Vulkan GPU and fresh WLR_EFFECT_CACHE_EVIDENCE; bounded GPU lifetime externally"]
fn inactive_layer_output_allows_resizing_the_source() {
    let root = evidence("inactive-layer-output");
    let gpu = Gpu::new(Gpu::instance(), None).unwrap();
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let output = ImageTarget::new(&gpu, 2, 1, format).unwrap();
    // The transparent consumer leaves the producer visible at native resolution.
    let mut scene = layer_output_scene("color = vec4(0.0);", None);
    [scene.width, scene.height] = [2, 1];
    scene.images[1].blend_mode = BlendMode::Translucent;
    for image in &mut scene.images {
        image.origin = [1., 0.5, 0.];
        image.size = [2., 1.];
    }
    let mut renderer = SceneRenderer::new(&gpu, &scene, format).unwrap();
    assert!(renderer.images[0].passes.is_empty());
    assert!(renderer.effect_cache.images[1].layer_reads.is_empty());
    assert_eq!(
        capture_production(&mut renderer, &gpu, &output, Duration::ZERO, 1),
        [128, 64, 32, 255].repeat(2)
    );
    let pixels = DecodedImage {
        width: 2,
        height: 1,
        rgba: vec![255, 32, 64, 255, 24, 192, 128, 255],
    };
    renderer.replace_image_texture(&gpu, 0, &pixels).unwrap();
    let changed = capture_production(&mut renderer, &gpu, &output, Duration::ZERO, 0);
    assert_eq!(changed, pixels.rgba);
    crate::scene_snapshot_tests::controls::write_new(&root.join("resized.rgba"), &changed).unwrap();
}

#[test]
#[ignore = "Root GPU appointment only, Vulkan GPU and fresh WLR_EFFECT_CACHE_EVIDENCE; bounded GPU lifetime externally"]
fn layer_output_refreshes_after_in_place_source_replacement() {
    let root = evidence("layer-output");
    let gpu = Gpu::new(Gpu::instance(), None).unwrap();
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let output = ImageTarget::new(&gpu, 4, 2, format).unwrap();
    let scene = layer_output_scene("color = sample_at(uv);", None);
    let mut renderer = SceneRenderer::new(&gpu, &scene, format).unwrap();
    assert!(renderer.images[0].passes.is_empty());
    let first = capture_production(&mut renderer, &gpu, &output, Duration::ZERO, 1);
    assert_eq!(
        first,
        capture_production(&mut renderer, &gpu, &output, Duration::ZERO, 0)
    );

    let resized = DecodedImage {
        width: 2,
        height: 1,
        rgba: vec![255; 8],
    };
    assert!(matches!(
        renderer.replace_image_texture(&gpu, 0, &resized),
        Err(crate::RenderError::Input(reason)) if reason.contains("differs from its effect chain source")
    ));
    assert_eq!(
        first,
        capture_production(&mut renderer, &gpu, &output, Duration::ZERO, 0)
    );

    let [width, height] = scene.images[0].source.extent();
    renderer
        .replace_image_texture(
            &gpu,
            0,
            &DecodedImage {
                width,
                height,
                rgba: [255, 32, 64, 255].repeat((width * height) as usize),
            },
        )
        .unwrap();
    let changed = capture_production(&mut renderer, &gpu, &output, Duration::ZERO, 1);
    assert_eq!(changed, [255, 32, 64, 255].repeat(8));
    assert_ne!(first, changed);
    assert_eq!(
        changed,
        capture_production(&mut renderer, &gpu, &output, Duration::ZERO, 0)
    );
    crate::scene_snapshot_tests::controls::write_new(&root.join("direct.rgba"), &changed).unwrap();
}
