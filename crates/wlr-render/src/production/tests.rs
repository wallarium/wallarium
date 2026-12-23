//! First-party native-resolution mask oracle plus differential bloom reuse controls.
use std::time::Duration;

use super::*;
use crate::{CameraConfig, CameraState, ImageTarget, SceneUv, shared_scene::Publication};
use wlr_content::{
    BlendMode, BloomSettings, DecodedImage, ImageEffect, ImageSource, Scene, SceneImage, Tint,
};

fn image(color: [u8; 4], origin: [f32; 3], size: [f32; 2], blend_mode: BlendMode) -> SceneImage {
    SceneImage {
        pivot: [0.; 2],
        initially_visible: true,
        source: ImageSource::Texture(DecodedImage {
            width: 1,
            height: 1,
            rgba: color.to_vec(),
        }),
        origin,
        size,
        blend_mode,
        color_blend_mode: None,
        parallax_depth: [0.; 2],
        perspective: false,
        scale: [1.; 3],
        angles: [0.; 3],
        color: [1.; 4],
        effects: vec![],
        puppet: None,
        mesh: None,
    }
}

fn scene(with_particles: bool) -> Scene {
    let background = image(
        [0, 0, 255, 255],
        [100., 50., 0.],
        [200., 100.],
        BlendMode::Opaque,
    );
    let mut marker = image(
        [255, 0, 0, 255],
        [120., 50., 0.],
        [20., 20.],
        BlendMode::Opaque,
    );
    marker.parallax_depth = [1., 1.];
    // At the scene centre: only the pointer moves the layer.
    marker.pivot = [100., 50.];
    marker.effects.push(ImageEffect::Tint(Tint {
        mask: None,
        alpha: 1.,
        color: [0., 1., 0.],
        slot: None,
        enabled: true,
        blend_mode: 0,
    }));
    let overlay = image(
        [255, 0, 0, 128],
        [100., 50., 0.],
        [200., 100.],
        BlendMode::Translucent,
    );
    let particles = if with_particles {
        let mut system = crate::particles::layer_test_system();
        system.perspective = false;
        system.max_count = 1;
        system.rate = 1.;
        system.lifetime = [100.; 2];
        system.velocity_min = [0.; 3];
        system.velocity_max = [0.; 3];
        // The pinned initializer stores authored size /2, and sprite corners
        // span [-.5,.5] of that stored width: authored16 gives an eight-unit quad.
        system.size = [16.; 2];
        system.fade_in = 0.;
        vec![system]
    } else {
        vec![]
    };
    Scene {
        draw_order: None,
        width: 200,
        height: 100,
        parallax: None,
        camera_zoom: wlr_content::CameraZoom::ONE,
        shake: None,
        clear_color: [0.; 4],
        images: vec![background, marker, overlay],
        particles,
        particle_atlases: vec![],
        sounds: vec![],
        property_animations: Vec::new(),
        property_modules: vec![],
        bloom: None,
    }
}

fn offset(amount: f64, influence: f64) -> CameraOffset {
    let config = CameraConfig::new(amount, 0., influence).expect("finite camera");
    let sample = Some(SceneUv::new([1., 0.5]).expect("scene-space sample"));
    let anchored = CameraState::new(config)
        .advanced(Duration::ZERO, sample)
        .expect("anchor");
    anchored
        .advanced(Duration::from_secs(1), sample)
        .expect("immediate positive interval")
        .offset()
}

fn target(gpu: &Gpu, size: [u32; 2]) -> ImageTarget {
    ImageTarget::new(gpu, size[0], size[1], wgpu::TextureFormat::Rgba8Unorm)
        .expect("bounded output")
}

#[test]
fn output_composition_batches_images_until_particles() {
    use wlr_content::SceneDraw;

    let gpu = Gpu::new(Gpu::instance(), None).expect("Vulkan GPU required");
    for (with_particles, passes_per_output) in [(false, 1), (true, 2)] {
        let mut source = scene(with_particles);
        if with_particles {
            source.draw_order = Some(vec![
                SceneDraw::Image(0),
                SceneDraw::Particles { start: 0, len: 1 },
                SceneDraw::Image(1),
                SceneDraw::Image(2),
            ]);
        }
        let output = target(&gpu, [source.width, source.height]);
        let mut renderer =
            SceneRenderer::new(&gpu, &source, wgpu::TextureFormat::Rgba8Unorm).unwrap();
        assert!(renderer.snapshot.is_none());
        let publication = renderer.produce(&gpu, Duration::from_secs(1)).unwrap();
        let camera = renderer.camera_offset();
        for outputs in 1..=2 {
            renderer
                .compose_current(&gpu, &output.texture, camera, publication)
                .unwrap();
            let stats = renderer.production_statistics().unwrap();
            assert_eq!(
                stats.composite_passes,
                passes_per_output * outputs,
                "with_particles={with_particles}, outputs={outputs}"
            );
            assert_eq!(stats.skipped_composites, 0);
            assert_eq!(stats.outputs, outputs);
        }
    }
}

// Independent scene-space mask. This does not call renderer cover, camera,
// geometry, sampling or blending helpers. Every edge lies between pixel centers.
fn expected_control_mask(size: [u32; 2], camera_x: f64, particles: bool) -> Vec<u8> {
    let pixel_scale = (f64::from(size[0]) / 200.).max(f64::from(size[1]) / 100.);
    let mut pixels = Vec::with_capacity((size[0] * size[1] * 4) as usize);
    for y in 0..size[1] {
        for x in 0..size[0] {
            let world_x = (f64::from(x) + 0.5 - f64::from(size[0]) * 0.5) / pixel_scale + 100.;
            let world_y = (f64::from(size[1]) * 0.5 - f64::from(y) - 0.5) / pixel_scale + 50.;
            // One opaque green tint pass, then straight-alpha red128 source OVER.
            let marker = (world_x - 120. - camera_x).abs() < 10. && (world_y - 50.).abs() < 10.;
            let mut color = if marker {
                [128, 127, 0, 255]
            } else {
                [128, 0, 127, 255]
            };
            // Particles draw after all image layers, with no image-camera displacement.
            if particles && (world_x - 100.).abs() < 4. && (world_y - 50.).abs() < 4. {
                color = [255; 4];
            }
            pixels.extend_from_slice(&color);
        }
    }
    pixels
}

#[test]
fn control_particle_snapshot_satisfies_the_unchanged_eight_pixel_mask() {
    let source = scene(true);
    let system = &source.particles[0];
    let actual = crate::particles::layer_test_snapshot(system, Duration::from_secs(1))
        .expect("fixture first birth snapshot");
    assert_eq!(
        actual.len(),
        1,
        "one admitted birth at t=1, not a missing particle"
    );
    assert_eq!(
        actual[0],
        ([0., 0., 0., 8.], [1.; 4]),
        "stationary white particle with stored quad width8"
    );

    // Independent literal orthographic projection: the centered 200x100 scene
    // maps one world unit to one wide-output pixel; corners use +/-storedWidth/2.
    let pixel_edges = [
        100. - f64::from(actual[0].0[3]) / 2.,
        100. + f64::from(actual[0].0[3]) / 2.,
    ];
    assert_eq!(pixel_edges, [96., 104.]);
    let covered = (0..200)
        .filter(|x| {
            let center = f64::from(*x) + 0.5;
            pixel_edges[0] < center && center < pixel_edges[1]
        })
        .count();
    assert_eq!(
        covered, 8,
        "unchanged oracle rectangle covers eight pixel centers"
    );

    let mut old_fixture = scene(true).particles.pop().expect("particle fixture");
    old_fixture.size = [8.; 2];
    let old = crate::particles::layer_test_snapshot(&old_fixture, Duration::from_secs(1))
        .expect("old fixture remains valid content");
    assert_eq!(old[0].0, [0., 0., 0., 4.]);
    assert_ne!(
        old[0].0[3], 8.,
        "old authored8 fails the existing eight-pixel fixture precondition"
    );
}

#[test]
fn independent_oracle_distinguishes_camera_crop_effect_and_alpha_order_controls() {
    let cropped = expected_control_mask([100, 100], 20., true);
    assert_ne!(
        cropped,
        expected_control_mask([100, 100], 0., true),
        "camera control must move marker"
    );
    assert_ne!(
        cropped,
        expected_control_mask([100, 100], 20., false),
        "particle control must affect center"
    );
    let marker = &cropped[(50 * 100 + 90) * 4..(50 * 100 + 90) * 4 + 4];
    assert_eq!(
        marker,
        [128, 127, 0, 255],
        "crop maps this pixel into shifted marker"
    );
    assert_ne!(
        marker,
        [0, 255, 0, 255],
        "swapped alpha layer order must fail"
    );
    assert_ne!(
        marker,
        [255, 0, 0, 255],
        "bypassing tint production must fail"
    );
    let background = &cropped[(50 * 100 + 60) * 4..(50 * 100 + 60) * 4 + 4];
    assert_eq!(
        background,
        [128, 0, 127, 255],
        "square output crops rather than stretches"
    );
}

// This oracle uses direct world-space rectangles and pixel-center coordinates.
// It does not call production cover, geometry, camera, blend or sampling helpers.
fn expected(size: [u32; 2], marker_delta: f64, with_particles: bool) -> Vec<u8> {
    let scale = (f64::from(size[0]) / 200.).max(f64::from(size[1]) / 100.);
    let mut result = Vec::with_capacity((size[0] * size[1] * 4) as usize);
    for y in 0..size[1] {
        for x in 0..size[0] {
            let world_x = (f64::from(x) + 0.5 - f64::from(size[0]) * 0.5) / scale + 100.;
            let world_y = (f64::from(size[1]) * 0.5 - f64::from(y) - 0.5) / scale + 50.;
            let marker =
                (world_x - (120. + marker_delta)).abs() < 10. && (world_y - 50.).abs() < 10.;
            let particle =
                with_particles && (world_x - 100.).abs() < 4. && (world_y - 50.).abs() < 4.;
            // A green tint pass precedes the red alpha128 overlay; white particle
            // sprites are drawn last with additive blending over an opaque base.
            result.extend_from_slice(if particle {
                &[255, 255, 255, 255]
            } else if marker {
                &[128, 127, 0, 255]
            } else {
                &[128, 0, 127, 255]
            });
        }
    }
    result
}

fn assert_pixels(actual: &[u8], expected: &[u8], context: &str) {
    assert_eq!(actual.len(), expected.len(), "{context}: pixel count");
    for (index, (&actual, &expected)) in actual.iter().zip(expected).enumerate() {
        assert!(
            actual.abs_diff(expected) <= 1,
            "{context}: channel {index}: got {actual}, expected {expected}"
        );
    }
}

#[test]
#[ignore = "requires Vulkan; defer execution until the complete grouped desktop chain"]
fn shared_layers_preserve_native_resolution_camera_alpha_order_and_single_particle_tick() {
    let gpu = Gpu::new(Gpu::instance(), None).expect("explicit Vulkan gate");
    let source = scene(true);
    let mut renderer = SceneRenderer::new(&gpu, &source, wgpu::TextureFormat::Rgba8Unorm)
        .expect("fixture renderer");
    let wide = target(&gpu, [200, 100]);
    let square = target(&gpu, [100, 100]);
    let held_camera = renderer.camera.offset();
    {
        let publication = renderer
            .produce(&gpu, Duration::from_secs(1))
            .expect("one source preparation");
        let produced = renderer
            .production_statistics()
            .expect("current production");
        assert_eq!(produced.effect_passes, 1, "real tint pass produced once");
        assert_eq!(
            produced.particle_snapshots, 1,
            "pool snapshot produced once"
        );
        renderer
            .compose_current(&gpu, &wide.texture, held_camera, publication)
            .expect("wide neutral output");
        renderer
            .compose_current(&gpu, &square.texture, offset(0.2, 1.), publication)
            .expect("cropped output with own camera");
        renderer
            .compose_current(&gpu, &wide.texture, held_camera, publication)
            .expect("later wide output keeps own camera");
        let stats = renderer.production_statistics().expect("still current");
        assert_eq!(
            (
                stats.productions,
                stats.effect_passes,
                stats.particle_snapshots
            ),
            (1, 1, 1)
        );
        assert_eq!(
            (stats.compositions, stats.bloom_processings, stats.outputs),
            (3, 0, 3)
        );
    }
    assert_eq!(
        renderer.camera.offset(),
        held_camera,
        "output-local camera never changes producer state"
    );
    assert_pixels(
        &crate::readback(&gpu, &wide, [200, 100]).expect("wide readback"),
        &expected([200, 100], 0., true),
        "wide",
    );
    assert_pixels(
        &crate::readback(&gpu, &square, [100, 100]).expect("square readback"),
        &expected([100, 100], 20., true),
        "square",
    );

    // The existing renderer is a consumer of the same preparation path. Independent
    // captures retain the same exact mask instead of rendering to a shared max size.
    let single = renderer
        .capture(&gpu, [100, 100], Duration::from_secs(1), 1_000)
        .expect("legacy capture consumer");
    assert_pixels(&single, &expected([100, 100], 0., true), "single output");
}

#[test]
#[ignore = "requires Vulkan; defer execution until the complete grouped desktop chain"]
fn bloom_reuses_only_identical_authored_size_composition() {
    let gpu = Gpu::new(Gpu::instance(), None).expect("explicit Vulkan gate");
    let mut source = scene(false);
    source.bloom = Some(BloomSettings {
        strength: 0.35,
        threshold: 0.2,
    });
    let mut shared = SceneRenderer::new(&gpu, &source, wgpu::TextureFormat::Rgba8Unorm)
        .expect("shared bloom renderer");
    let mut reference = SceneRenderer::new(&gpu, &source, wgpu::TextureFormat::Rgba8Unorm)
        .expect("independent bloom renderer");
    let wide = target(&gpu, [200, 100]);
    let square = target(&gpu, [100, 100]);
    let shifted = offset(0.2, 1.);
    {
        let neutral = shared.camera_offset();
        let publication = shared
            .produce(&gpu, Duration::ZERO)
            .expect("shared production");
        shared
            .compose_current(&gpu, &wide.texture, neutral, publication)
            .expect("first composition");
        shared
            .compose_current(&gpu, &square.texture, neutral, publication)
            .expect("same composition different output extent");
        let stats = shared.production_statistics().expect("current");
        assert_eq!((stats.compositions, stats.bloom_processings), (1, 1));
        let expected_neutral = reference
            .capture(&gpu, [100, 100], Duration::ZERO, 0)
            .expect("independent neutral output");
        assert_eq!(
            crate::readback(&gpu, &square, [100, 100]).expect("shared neutral readback"),
            expected_neutral
        );
        shared
            .compose_current(&gpu, &square.texture, shifted, publication)
            .expect("different camera recomposes");
        shared
            .compose_current(&gpu, &wide.texture, shifted, publication)
            .expect("reuse shifted composition");
        let stats = shared.production_statistics().expect("current");
        assert_eq!(
            (
                stats.effect_passes,
                stats.compositions,
                stats.bloom_processings,
                stats.outputs
            ),
            (1, 2, 2, 4)
        );
    }
    reference.camera = CameraState::new(CameraConfig::new(0.2, 0., 1.).expect("camera"));
    reference
        .set_camera_sample(Some([1., 0.5]), [200, 100])
        .expect("held sample");
    reference
        .advance_camera(Duration::ZERO)
        .expect("anchor camera");
    reference
        .advance_camera(Duration::from_secs(1))
        .expect("shift camera");
    let expected_shifted = reference
        .capture(&gpu, [200, 100], Duration::ZERO, 0)
        .expect("independent shifted output");
    assert_eq!(
        crate::readback(&gpu, &wide, [200, 100]).expect("shared shifted readback"),
        expected_shifted
    );
}

#[test]
#[ignore = "requires Vulkan; defer execution until the complete grouped desktop chain"]
fn rejected_output_or_camera_never_consumes_composition_or_changes_output_pixels() {
    let gpu = Gpu::new(Gpu::instance(), None).expect("explicit Vulkan gate");
    let mut source = scene(false);
    source.images[1].origin[0] = 1.0e8;
    source.images[1].parallax_depth = [64., 0.];
    source.images[1].pivot = [100., 50.];
    let mut renderer = SceneRenderer::new(&gpu, &source, wgpu::TextureFormat::Rgba8Unorm)
        .expect("valid neutral origins");
    let output = target(&gpu, [200, 100]);
    let bad_format = ImageTarget::new(&gpu, 200, 100, wgpu::TextureFormat::Bgra8Unorm)
        .expect("mismatched format texture");
    {
        let neutral = renderer.camera_offset();
        let publication = renderer
            .produce(&gpu, Duration::ZERO)
            .expect("valid source production");
        let before = renderer.production_statistics();
        assert!(
            renderer
                .compose_current(&gpu, &bad_format.texture, neutral, publication)
                .is_err(),
            "format mismatch rejected before encoding"
        );
        assert!(
            renderer
                .compose_current(&gpu, &output.texture, offset(64., 64.), publication)
                .is_err(),
            "all origins checked before first background draw"
        );
        assert_eq!(
            renderer.production_statistics(),
            before,
            "failures do not consume output work"
        );
        assert_eq!(
            crate::readback(&gpu, &output, [200, 100]).expect("untouched output"),
            vec![0; 200 * 100 * 4]
        );
        renderer
            .compose_current(&gpu, &output.texture, neutral, publication)
            .expect("failed sibling cannot poison valid camera");
    }
    assert!(
        SceneRenderer::new(&gpu, &scene(false), wgpu::TextureFormat::Rgba8UnormSrgb).is_err(),
        "scene admission rejects implicit sRGB encoding"
    );
    // Keep the shared entry guard even if an internal caller changes the format.
    renderer.output_format = wgpu::TextureFormat::Rgba8UnormSrgb;
    assert!(
        renderer.produce(&gpu, Duration::ZERO).is_err(),
        "public production rejects sRGB"
    );
    assert_eq!(
        renderer.current_publication(),
        None,
        "a refused production retires the previous one"
    );
}

#[test]
#[ignore = "requires Vulkan; particle per-output parallax and atomic camera refusal"]
fn particle_camera_is_output_local_without_resimulation_and_invalid_output_keeps_pixels() {
    let gpu = Gpu::new(Gpu::instance(), None).expect("explicit particle-camera Vulkan gate");
    let mut source = scene(true);
    source.width = 1000;
    source.height = 16;
    source.images.clear();
    source.clear_color = [0., 0., 0., 1.];
    source.particles[0].placement.parallax_depth = [64., 0.];
    source.particles[0].placement.pivot = [500., 8.];
    let mut renderer = SceneRenderer::new(&gpu, &source, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    let neutral = renderer.camera.offset();
    let first = target(&gpu, [64, 16]);
    let second = target(&gpu, [64, 16]);
    let shifted = offset(0.0003125, 1.); // width1000 * depth64 * displacement.00015625 =10.
    let publication = renderer.produce(&gpu, Duration::from_secs(1)).unwrap();
    for (output, camera) in [(&first, neutral), (&second, shifted), (&first, neutral)] {
        renderer
            .compose_current(&gpu, &output.texture, camera, publication)
            .unwrap();
    }
    let expected = |center: i32| {
        let mut rgba = Vec::with_capacity(64 * 16 * 4);
        for y in 0..16 {
            for x in 0..64 {
                rgba.extend_from_slice(
                    if (center - 4..center + 4).contains(&x) && (4..12).contains(&y) {
                        &[255, 255, 255, 255]
                    } else {
                        &[0, 0, 0, 255]
                    },
                );
            }
        }
        rgba
    };
    let a = crate::readback(&gpu, &first, [64, 16]).unwrap();
    let b = crate::readback(&gpu, &second, [64, 16]).unwrap();
    assert_eq!(a, expected(32));
    assert_eq!(b, expected(42));
    assert_ne!(a, b, "camera shift must affect actual particle pixels");
    let stats = renderer.production_statistics().unwrap();
    assert_eq!(
        (
            stats.productions,
            stats.effect_passes,
            stats.particle_snapshots,
            stats.outputs
        ),
        (1, 0, 1, 3)
    );
    assert!(
        renderer
            .compose_current(&gpu, &second.texture, offset(64., 64.), publication)
            .is_err()
    );
    assert_eq!(
        renderer.production_statistics(),
        Some(stats),
        "failed preflight commits no output counters"
    );
    assert_eq!(
        crate::readback(&gpu, &second, [64, 16]).unwrap(),
        b,
        "failure occurs before target clear/write"
    );
    assert_eq!(
        renderer.camera.offset(),
        neutral,
        "output camera does not alter runtime camera"
    );
}

fn fixture(name: &str) -> Scene {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures");
    wlr_content::load_scene(
        &root.join("scenes").join(name),
        Some(&root.join("fonts/dejavu-sans")),
    )
    .unwrap_or_else(|error| panic!("fixture {name}: {error}"))
}

fn rendered(gpu: &Gpu, renderer: &mut SceneRenderer, size: [u32; 2], time: Duration) -> Vec<u8> {
    let output = target(gpu, size);
    renderer
        .render(gpu, &output.texture, time, 0)
        .expect("independent render");
    crate::readback(gpu, &output, size).expect("independent readback")
}

fn transparent_composite_scene(snapshot: bool) -> Scene {
    let mut source = scene(false);
    source.images.truncate(1);
    source.images[0].color[3] = 0.5;
    if snapshot {
        source.clear_color[3] = 1.;
        // A white Multiply layer selects the snapshot compositor.
        let mut multiply = image([255; 4], [100., 50., 0.], [200., 100.], BlendMode::Opaque);
        multiply.color_blend_mode = Some(crate::COLOR_BLEND_MULTIPLY);
        source.images.push(multiply);
    }
    source
}

#[test]
#[ignore = "requires Vulkan; live alpha recovery after transparent layer skipping"]
fn transparent_layer_is_skipped_and_draws_again_with_live_params() {
    let gpu = Gpu::new(Gpu::instance(), None).expect("explicit Vulkan gate");
    let format = wgpu::TextureFormat::Rgba8Unorm;
    for snapshot in [false, true] {
        let mut source = transparent_composite_scene(snapshot);
        let size = [source.width, source.height];
        let mut background = SceneRenderer::new(&gpu, &source, format).unwrap();
        let expected = rendered(&gpu, &mut background, size, Duration::ZERO);
        assert_eq!(
            background
                .production_statistics()
                .unwrap()
                .skipped_composites,
            0
        );

        let index = source.images.len();
        for blend in [BlendMode::Translucent, BlendMode::Additive] {
            let mut overlay = image([255, 0, 0, 255], [80., 50., 0.], [20., 20.], blend);
            overlay.color[3] = 0.;
            source.images.push(overlay);
            let mut renderer = SceneRenderer::new(&gpu, &source, format).unwrap();
            let actual = rendered(&gpu, &mut renderer, size, Duration::ZERO);
            assert_eq!(actual, expected, "{blend:?}, snapshot={snapshot}");
            assert_eq!(
                renderer.production_statistics().unwrap().skipped_composites,
                1,
                "{blend:?}, snapshot={snapshot}"
            );

            let overlay = &mut source.images[index];
            overlay.origin[0] = 120.;
            overlay.color[3] = 1.;
            let state = wlr_content::ImageLayerState {
                pivot: overlay.pivot,
                origin: overlay.origin,
                size: overlay.size,
                scale: overlay.scale,
                angles: overlay.angles,
                color: overlay.color,
                visible: true,
            };
            renderer.set_image_layer(&gpu, index, &state).unwrap();
            let time = Duration::from_millis(33);
            let visible = rendered(&gpu, &mut renderer, size, time);
            assert_ne!(visible, expected, "{blend:?}, snapshot={snapshot}");
            assert_eq!(
                renderer.production_statistics().unwrap().skipped_composites,
                0
            );
            let mut fresh = SceneRenderer::new(&gpu, &source, format).unwrap();
            assert_eq!(
                visible,
                rendered(&gpu, &mut fresh, size, time),
                "{blend:?}, snapshot={snapshot}: live color and placement"
            );
            source.images.truncate(index);
        }
    }
}

#[test]
#[ignore = "requires Vulkan; bitwise comparison of drawn and skipped transparent composites"]
fn skipping_zero_alpha_composites_preserves_every_rgba_byte() {
    let gpu = Gpu::new(Gpu::instance(), None).expect("explicit Vulkan gate");
    for snapshot in [false, true] {
        for blend in [BlendMode::Translucent, BlendMode::Additive] {
            let mut source = transparent_composite_scene(snapshot);
            let size = [source.width, source.height];
            let mut overlay = image([255, 0, 0, 255], [80., 50., 0.], [20., 20.], blend);
            overlay.color = [1., 0.5, 0.25, 0.];
            source.images.push(overlay);

            for format in [
                wgpu::TextureFormat::Rgba8Unorm,
                wgpu::TextureFormat::Bgra8Unorm,
            ] {
                let case = format!("{format:?}, {blend:?}, snapshot={snapshot}");
                let [drawn, skipped] =
                    [(true, 0), (false, 1)].map(|(force_draw, expected_skips)| {
                        let mut renderer = SceneRenderer::new(&gpu, &source, format).unwrap();
                        assert_eq!(renderer.snapshot.is_some(), snapshot, "{case}");
                        renderer.draw_identity_composites = force_draw;
                        let rgba = renderer.capture(&gpu, size, Duration::ZERO, 0).unwrap();
                        assert_eq!(
                            renderer.production_statistics().unwrap().skipped_composites,
                            expected_skips,
                            "{case}, force_draw={force_draw}"
                        );
                        rgba
                    });
                assert_eq!(skipped, drawn, "{case}");
            }
        }
    }
}

#[test]
#[ignore = "requires Vulkan; Shared fan-out of one production against independent renders"]
fn one_production_composes_into_two_sizes_like_independent_renders() {
    let gpu = Gpu::new(Gpu::instance(), None).expect("explicit Vulkan gate");
    let mut bloom = scene(true);
    bloom.bloom = Some(BloomSettings {
        strength: 0.35,
        threshold: 0.2,
    });
    let scenes = [
        ("particles", scene(true)),
        ("bloom", bloom),
        ("layered-anchors", fixture("layered-anchors")),
        ("text-proof/center", fixture("text-proof/center")),
    ];
    let sizes = [[200, 100], [97, 131]];
    for (name, source) in scenes {
        let new = |gpu: &Gpu| {
            SceneRenderer::new(gpu, &source, wgpu::TextureFormat::Rgba8Unorm).expect("renderer")
        };
        let mut shared = new(&gpu);
        let mut references = [new(&gpu), new(&gpu)];
        let outputs = sizes.map(|size| target(&gpu, size));
        for millis in [0, 500, 1_000, 2_500] {
            let time = Duration::from_millis(millis);
            let publication = shared.produce(&gpu, time).expect("shared production");
            let produced = shared.production_statistics().expect("current production");
            let camera = shared.camera_offset();
            for output in &outputs {
                shared
                    .compose_current(&gpu, &output.texture, camera, publication)
                    .expect("composition of the current production");
            }
            let stats = shared.production_statistics().expect("still current");
            assert_eq!(
                (
                    stats.productions,
                    stats.effect_passes,
                    stats.particle_snapshots,
                    stats.outputs
                ),
                (1, produced.effect_passes, produced.particle_snapshots, 2),
                "{name}: the second view repeats no source work"
            );
            for ((output, size), reference) in outputs.iter().zip(sizes).zip(&mut references) {
                assert_eq!(
                    crate::readback(&gpu, output, size).expect("shared readback"),
                    rendered(&gpu, reference, size, time),
                    "{name} at {millis} ms, {size:?}"
                );
            }
        }
    }
}

fn rejection(result: Result<(), RenderError>) -> (Publication, Option<Publication>) {
    match result {
        Err(RenderError::StalePublication { requested, current }) => (requested, current),
        other => panic!("expected a stale publication rejection, got {other:?}"),
    }
}

#[test]
#[ignore = "requires Vulkan; owned production staleness"]
fn stale_or_foreign_publication_is_rejected_without_side_effects() {
    let gpu = Gpu::new(Gpu::instance(), None).expect("explicit Vulkan gate");
    let source = scene(true);
    let mut renderer = SceneRenderer::new(&gpu, &source, wgpu::TextureFormat::Rgba8Unorm)
        .expect("fixture renderer");
    let mut other = SceneRenderer::new(&gpu, &source, wgpu::TextureFormat::Rgba8Unorm)
        .expect("second renderer");
    let output = target(&gpu, [200, 100]);
    let camera = renderer.camera_offset();

    let stale = renderer
        .produce(&gpu, Duration::ZERO)
        .expect("first production");
    assert_eq!(
        rejection(other.compose_current(&gpu, &output.texture, camera, stale)),
        (stale, None),
        "a renderer without production rejects any publication"
    );
    renderer
        .compose_current(&gpu, &output.texture, camera, stale)
        .expect("current production composes");
    let current = renderer
        .produce(&gpu, Duration::from_secs(1))
        .expect("second production");
    assert_ne!(stale, current);
    let foreign = other
        .produce(&gpu, Duration::from_secs(1))
        .expect("foreign production");
    let before = crate::readback(&gpu, &output, [200, 100]).expect("readback");
    for rejected in [stale, foreign] {
        assert_eq!(
            rejection(renderer.compose_current(&gpu, &output.texture, camera, rejected)),
            (rejected, Some(current)),
        );
    }
    assert_eq!(
        renderer.production_statistics().map(|stats| stats.outputs),
        Some(0),
        "rejections consume no output work"
    );
    assert_eq!(
        crate::readback(&gpu, &output, [200, 100]).expect("readback"),
        before,
        "rejections write nothing"
    );
    renderer
        .compose_current(&gpu, &output.texture, camera, current)
        .expect("current production still composes");
    assert_eq!(
        crate::readback(&gpu, &output, [200, 100]).expect("readback"),
        expected([200, 100], 0., true),
    );

    // A refused production retires the previous one instead of leaving it current.
    renderer.output_format = wgpu::TextureFormat::Rgba8UnormSrgb;
    assert!(renderer.produce(&gpu, Duration::from_secs(2)).is_err());
    renderer.output_format = wgpu::TextureFormat::Rgba8Unorm;
    assert_eq!(renderer.current_publication(), None);
    assert_eq!(
        rejection(renderer.compose_current(&gpu, &output.texture, camera, current)),
        (current, None)
    );
}

#[test]
fn property_animation_alpha_changes_render_and_capture_over_live_base() {
    use wlr_content::{
        ImageAnimations, ImageLayerState, ImageProperty, ImagePropertyAnimation,
        ImagePropertyAnimations, PropertyAnimation, SceneDraw,
    };

    let gpu = Gpu::new(Gpu::instance(), None).expect("Vulkan GPU required");
    let mut source = scene(false);
    source.images.truncate(1);
    let mut overlay = image(
        [255; 4],
        [100., 50., 0.],
        [20., 20.],
        BlendMode::Translucent,
    );
    overlay.color[3] = 0.;
    let mut live = ImageLayerState {
        pivot: overlay.pivot,
        origin: overlay.origin,
        size: overlay.size,
        scale: overlay.scale,
        angles: overlay.angles,
        color: overlay.color,
        visible: true,
    };
    source.images.push(overlay);
    let timeline = serde_json::json!({
        "c0": [{"frame": 0, "value": 0}, {"frame": 1, "value": 1}],
        "options": {"fps": 1, "length": 2, "mode": "loop"}
    });
    let bind = |property: ImageProperty, base: &[f32]| {
        let curve =
            PropertyAnimation::from_json(&timeline, base, "marker", property.name()).unwrap();
        ImagePropertyAnimation::new(property, curve).unwrap()
    };
    source.property_animations.push(ImageAnimations {
        image: 1,
        animations: ImagePropertyAnimations {
            asset: "marker".into(),
            anchor: [0.0; 2],
            properties: vec![
                bind(ImageProperty::Alpha, &[0.0]),
                // The same curve on the X angle exceeds supported 2D placement.
                bind(ImageProperty::Angles, &[0.0; 3]),
            ],
        },
    });
    assert!(source.draw_order.is_none());
    let size = [source.width, source.height];
    let center = (50 * 200 + 100) * 4;
    for blend in [BlendMode::Translucent, BlendMode::Opaque] {
        source.images[1].blend_mode = blend;
        let mut renderer =
            SceneRenderer::new(&gpu, &source, wgpu::TextureFormat::Rgba8Unorm).unwrap();
        assert!(renderer.has_animated_images());
        let at_zero = rendered(&gpu, &mut renderer, size, Duration::ZERO);
        assert_eq!(&at_zero[center..center + 4], &[0, 0, 255, 255], "{blend:?}");
        let at_one = rendered(&gpu, &mut renderer, size, Duration::from_secs(1));
        assert_eq!(&at_one[center..center + 4], &[255; 4], "{blend:?}");
        let animations = &renderer.animated_layers[0].animations;
        assert_eq!(animations.properties.len(), 1);
        assert_eq!(animations.properties[0].property(), ImageProperty::Alpha);
        assert_eq!(source.property_animation_count(), 2);
        assert_eq!(
            renderer.draw_order.as_slice(),
            &[SceneDraw::Image(0), SceneDraw::Image(1)]
        );

        live.color = [0.0, 1.0, 0.0, 0.0];
        renderer.set_image_layer(&gpu, 1, &live).unwrap();
        let at_one = renderer
            .capture(&gpu, size, Duration::from_secs(1), 0)
            .unwrap();
        assert_eq!(&at_one[center..center + 4], &[0, 255, 0, 255], "{blend:?}");
        live.color = [1.0, 1.0, 1.0, 0.0];
        renderer
            .set_image_texture_and_layer(
                &gpu,
                1,
                &DecodedImage {
                    width: 1,
                    height: 1,
                    rgba: vec![255, 0, 0, 255],
                },
                &live,
            )
            .unwrap();
        let at_one = renderer
            .capture(&gpu, size, Duration::from_secs(1), 0)
            .unwrap();
        assert_eq!(&at_one[center..center + 4], &[255, 0, 0, 255], "{blend:?}");
        let wrapped = renderer
            .capture(&gpu, size, Duration::from_secs(2), 0)
            .unwrap();
        assert_eq!(wrapped, at_zero, "{blend:?}");
    }
}
