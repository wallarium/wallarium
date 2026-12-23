//! Visible-crop identity (decision `render/visible-crop-native-chains`): a renderer in poison mode (cropped
//! targets cleared to opaque magenta) must give byte-identical outputs to an
//! uncropped renderer, for several output aspects, times, a two-output
//! production and an output wider than the production's crop.
use std::{path::PathBuf, time::Duration};

use super::*;
use wlr_content::{
    AudioPulse, BlendMode, CameraParallax, CameraShake, DecodedImage, Godrays, ImageEffect,
    ImageSource, Scene, SceneImage, Tint, WaterRipple,
};

/// 16:10, 16:9, 21:9 and 9:16 outputs, and 4:1 — wider than the 2.39:1
/// scene, so the crop cuts the Y axis.
const SIZES: [[u32; 2]; 5] = [[160, 100], [192, 108], [252, 108], [90, 160], [400, 100]];
const TIMES: [Duration; 3] = [
    Duration::ZERO,
    Duration::from_millis(1_300),
    Duration::from_millis(7_700),
];

fn pattern(width: u32, height: u32, seed: u32) -> DecodedImage {
    let mut rgba = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height {
        for x in 0..width {
            let h = (x.wrapping_mul(73) ^ y.wrapping_mul(151) ^ seed.wrapping_mul(29)) & 0xff;
            rgba.extend([
                (x * 255 / width.max(1)) as u8,
                (y * 255 / height.max(1)) as u8,
                h as u8,
                if (x / 7 + y / 5) % 3 == 0 { 160 } else { 255 },
            ]);
        }
    }
    DecodedImage {
        width,
        height,
        rgba,
    }
}

fn godrays(center: [f32; 2], length: f32, direction: Option<[f32; 2]>, kernel: u32) -> Godrays {
    Godrays {
        mask: (kernel == 1).then(|| pattern(31, 17, 5).into()),
        direction,
        noise: pattern(16, 16, 9).into(),
        noise_amount: 0.6,
        noise_scale: 1.5,
        noise_smoothness: 0.3,
        noise_speed: 0.4,
        threshold: 0.2,
        center,
        color: [1., 0.9, 0.7],
        intensity: 1.2,
        length,
        blur_scale: [1.3, 0.9],
        samples: if kernel == 2 { 50 } else { 30 },
        kernel,
        blend_mode: if kernel == 2 { 9 } else { 7 },
    }
}

fn tint(blend_mode: u32) -> ImageEffect {
    ImageEffect::Tint(Tint {
        mask: None,
        alpha: 0.6,
        color: [0.2, 0.5, 0.9],
        slot: None,
        enabled: true,
        blend_mode,
    })
}

fn layer(size: [u32; 2], effects: Vec<ImageEffect>) -> SceneImage {
    SceneImage {
        pivot: [size[0] as f32 / 2., size[1] as f32 / 2.],
        initially_visible: true,
        source: ImageSource::Texture(pattern(size[0], size[1], 1)),
        origin: [size[0] as f32 / 2., size[1] as f32 / 2., 0.],
        parallax_depth: [1.; 2],
        perspective: false,
        size: size.map(|side| side as f32),
        scale: [1.; 3],
        angles: [0.; 3],
        color: [1.; 4],
        blend_mode: BlendMode::Translucent,
        color_blend_mode: None,
        effects,
        puppet: None,
        mesh: None,
    }
}

fn scene(images: Vec<SceneImage>) -> Scene {
    Scene {
        draw_order: None,
        width: 344,
        height: 144,
        parallax: None,
        camera_zoom: wlr_content::CameraZoom::ONE,
        shake: None,
        clear_color: [0.1, 0.2, 0.3, 1.],
        images,
        particles: vec![],
        particle_atlases: vec![],
        sounds: vec![],
        property_animations: Vec::new(),
        property_modules: vec![],
        bloom: None,
    }
}

/// Native chains of every kind and placement the crop plans for.
pub(super) fn scenes() -> Vec<(&'static str, Scene)> {
    let size = [344, 144];
    let user_like = layer(
        size,
        vec![
            ImageEffect::Godrays(godrays([0.8, 1.2], 0.3, None, 0)),
            tint(0),
        ],
    );
    let mut rotated = layer(
        [220, 120],
        vec![
            ImageEffect::Godrays(godrays([-0.5, 0.4], 0.9, None, 1)),
            tint(7),
        ],
    );
    rotated.origin = [120., 60., 0.];
    rotated.angles = [0., 0., 0.4];
    rotated.scale = [-1.3, 0.8, 1.];
    let pulse = ImageEffect::AudioPulse(AudioPulse {
        mask_uv_scale: [1., 0.5],
        mask: Some(pattern(23, 11, 3).into()),
        channel: 3,
        frequencies: [0, 3],
        bounds: [0., 1.],
        exponent: 1.,
        amount: 1.,
        blend_mode: 7,
        tints: [[1., 0.5, 0.25], [0.25, 1., 0.5]],
        pulse_alpha: true,
        pulse_color: true,
    });
    let ripple = ImageEffect::WaterRipple(WaterRipple {
        mask: pattern(19, 13, 7).into(),
        normal: pattern(32, 32, 11).into(),
        animation_speed: 0.3,
        scale: 2.,
        scroll_speed: 0.2,
        direction: 0.7,
        ratio: 1.,
        strength: 0.4,
    });
    let chains = layer(
        size,
        vec![
            ripple,
            ImageEffect::Godrays(godrays([0.0, 0.0], 0.5, Some([0.3, -0.2]), 2)),
            pulse,
        ],
    );
    let mut shaken = scene(vec![layer(
        size,
        vec![ImageEffect::Godrays(godrays([0.5, -0.3], 0.6, None, 0))],
    )]);
    shaken.shake = Some(CameraShake {
        amplitude: 30.,
        roughness: 0.3,
        speed: 0.7,
    });
    let mut parallax = scene(vec![layer(
        size,
        vec![ImageEffect::Godrays(godrays([0.2, 0.5], 0.4, None, 0))],
    )]);
    parallax.parallax = Some(CameraParallax {
        amount: 0.5,
        delay: 0.,
        mouse_influence: 1.,
    });
    vec![
        ("user-like", scene(vec![user_like])),
        (
            "rotated-flipped",
            scene(vec![layer(size, vec![tint(2)]), rotated]),
        ),
        ("ripple-directional-pulse", scene(vec![chains])),
        ("shake", shaken),
        ("parallax-excluded", parallax),
    ]
}

fn target(gpu: &Gpu, size: [u32; 2]) -> ImageTarget {
    ImageTarget::new(gpu, size[0], size[1], wgpu::TextureFormat::Rgba8Unorm).expect("output")
}

fn reference(gpu: &Gpu, scene: &Scene) -> SceneRenderer {
    let mut renderer =
        SceneRenderer::new(gpu, scene, wgpu::TextureFormat::Rgba8Unorm).expect("scene");
    renderer.set_visible_crop(VisibleCrop::Off);
    renderer
}

fn poisoned(gpu: &Gpu, scene: &Scene) -> SceneRenderer {
    let mut renderer =
        SceneRenderer::new(gpu, scene, wgpu::TextureFormat::Rgba8Unorm).expect("scene");
    renderer.set_visible_crop(VisibleCrop::Poison);
    renderer
}

fn rendered(gpu: &Gpu, renderer: &mut SceneRenderer, size: [u32; 2], time: Duration) -> Vec<u8> {
    let output = target(gpu, size);
    renderer
        .render(gpu, &output.texture, time, 0)
        .expect("render");
    readback(gpu, &output, size).expect("readback")
}

fn assert_same(name: &str, case: &str, expected: &[u8], actual: &[u8]) {
    let differing = expected
        .as_chunks::<4>()
        .0
        .iter()
        .zip(actual.as_chunks::<4>().0.iter())
        .filter(|(a, b)| a != b)
        .count();
    assert_eq!(differing, 0, "{name} {case}: {differing} differing pixels");
}

#[test]
fn cropped_chains_match_whole_chains_for_every_aspect_and_time() {
    let gpu = Gpu::new(Gpu::instance(), None).expect("Vulkan GPU required");
    for (name, scene) in scenes() {
        let mut whole = reference(&gpu, &scene);
        let mut cropped = poisoned(&gpu, &scene);
        let mut any_cropped = false;
        for time in TIMES {
            for size in SIZES {
                cropped.set_visible_outputs(&[size]).expect("size");
                let actual = rendered(&gpu, &mut cropped, size, time);
                any_cropped |= cropped.visible_crop_engaged();
                let expected = rendered(&gpu, &mut whole, size, time);
                assert_same(name, &format!("{size:?} at {time:?}"), &expected, &actual);
            }
        }
        assert_eq!(
            any_cropped,
            name != "parallax-excluded",
            "{name}: crop engagement"
        );
    }
}

#[test]
fn one_production_composes_two_outputs_like_two_whole_renders() {
    let gpu = Gpu::new(Gpu::instance(), None).expect("Vulkan GPU required");
    for (name, scene) in scenes() {
        let mut whole = reference(&gpu, &scene);
        let mut cropped = poisoned(&gpu, &scene);
        for (a, b) in [(SIZES[0], SIZES[2]), (SIZES[1], SIZES[3])] {
            let time = TIMES[1];
            cropped.set_visible_outputs(&[a, b]).expect("sizes");
            let publication = cropped.produce(&gpu, time).expect("produce");
            for size in [a, b] {
                let output = target(&gpu, size);
                let camera = cropped.camera_offset();
                cropped
                    .compose_current(&gpu, &output.texture, camera, publication)
                    .expect("compose");
                let actual = readback(&gpu, &output, size).expect("readback");
                let expected = rendered(&gpu, &mut whole, size, time);
                assert_same(
                    name,
                    &format!("shared {a:?}+{b:?} -> {size:?}"),
                    &expected,
                    &actual,
                );
            }
        }
    }
}

#[test]
fn an_output_wider_than_the_crop_is_redrawn_before_composing() {
    let gpu = Gpu::new(Gpu::instance(), None).expect("Vulkan GPU required");
    let (name, scene) = scenes().swap_remove(0);
    let mut whole = reference(&gpu, &scene);
    let mut cropped = poisoned(&gpu, &scene);
    let (narrow, wide) = (SIZES[3], SIZES[2]);
    cropped.set_visible_outputs(&[narrow]).expect("size");
    let publication = cropped.produce(&gpu, TIMES[2]).expect("produce");
    assert!(
        cropped.visible_crop_engaged(),
        "{name}: narrow crop engaged"
    );
    let output = target(&gpu, wide);
    let camera = cropped.camera_offset();
    cropped
        .compose_current(&gpu, &output.texture, camera, publication)
        .expect("compose");
    let actual = readback(&gpu, &output, wide).expect("readback");
    let expected = rendered(&gpu, &mut whole, wide, TIMES[2]);
    assert_same(name, "hotplug", &expected, &actual);
    // The wider size is remembered: the next production covers both.
    let next = cropped.produce(&gpu, TIMES[2]).expect("produce");
    let again = target(&gpu, wide);
    cropped
        .compose_current(&gpu, &again.texture, camera, next)
        .expect("compose");
    assert_same(
        name,
        "after hotplug",
        &expected,
        &readback(&gpu, &again, wide).expect("readback"),
    );
}

/// Negative control: without the redraw, the poison of a narrow crop reaches
/// a wide output. This proves the identity tests above can fail.
#[test]
fn poison_shows_when_a_crop_is_too_narrow() {
    let gpu = Gpu::new(Gpu::instance(), None).expect("Vulkan GPU required");
    let (_, scene) = scenes().swap_remove(0);
    let mut whole = reference(&gpu, &scene);
    let mut cropped = poisoned(&gpu, &scene);
    let (narrow, wide) = (SIZES[3], SIZES[2]);
    cropped.set_visible_outputs(&[narrow]).expect("size");
    let publication = cropped.produce(&gpu, TIMES[0]).expect("produce");
    cropped.forget_crop();
    let output = target(&gpu, wide);
    let camera = cropped.camera_offset();
    cropped
        .compose_current(&gpu, &output.texture, camera, publication)
        .expect("compose");
    let actual = readback(&gpu, &output, wide).expect("readback");
    let expected = rendered(&gpu, &mut whole, wide, TIMES[0]);
    let differing = expected
        .as_chunks::<4>()
        .0
        .iter()
        .zip(actual.as_chunks::<4>().0.iter())
        .filter(|(a, b)| a != b)
        .count();
    assert!(
        differing > (wide[1] * 4) as usize,
        "a too-narrow crop must show: {differing} differing pixels"
    );
}

/// Fixture scenes: no native chain is cropped wrongly (most have none).
#[test]
fn fixture_scenes_are_identical_with_the_crop() {
    let gpu = Gpu::new(Gpu::instance(), None).expect("Vulkan GPU required");
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures");
    let fonts = root.join("fonts/dejavu-sans");
    for name in [
        "layered-anchors",
        "text-proof/center",
        "text-proof/overlap",
        "text-proof/transform",
        "text-unicode",
    ] {
        let scene = wlr_content::load_scene(&root.join("scenes").join(name), Some(&fonts))
            .unwrap_or_else(|error| panic!("fixture {name}: {error}"));
        let mut whole = reference(&gpu, &scene);
        let mut cropped = poisoned(&gpu, &scene);
        for time in [TIMES[0], TIMES[2]] {
            for size in SIZES {
                cropped.set_visible_outputs(&[size]).expect("size");
                let actual = rendered(&gpu, &mut cropped, size, time);
                let expected = rendered(&gpu, &mut whole, size, time);
                assert_same(name, &format!("{size:?} at {time:?}"), &expected, &actual);
            }
        }
    }
}

/// Negative control of the footprints: with the blur footprint narrowed to
/// the fragment's own texel, poison reaches the visible output.
#[test]
fn a_narrowed_blur_footprint_shows_in_the_output() {
    let gpu = Gpu::new(Gpu::instance(), None).expect("Vulkan GPU required");
    // A wide blur: its reach (6 taps × 6/172 UV) dwarfs the per-pass texel
    // margins, which would otherwise absorb a narrow kernel's error.
    let mut rays = godrays([0.8, 1.2], 0.3, None, 0);
    rays.blur_scale = [6., 6.];
    let scene = scene(vec![layer([344, 144], vec![ImageEffect::Godrays(rays)])]);
    let mut whole = reference(&gpu, &scene);
    let mut cropped = poisoned(&gpu, &scene);
    let mut differing = |narrow: bool| {
        crate::visible_crop::tests::NARROW_BLUR.set(narrow);
        let mut count = 0;
        for size in SIZES {
            cropped.set_visible_outputs(&[size]).expect("size");
            let actual = rendered(&gpu, &mut cropped, size, TIMES[1]);
            let expected = rendered(&gpu, &mut whole, size, TIMES[1]);
            count += expected
                .as_chunks::<4>()
                .0
                .iter()
                .zip(actual.as_chunks::<4>().0.iter())
                .filter(|(a, b)| a != b)
                .count();
        }
        crate::visible_crop::tests::NARROW_BLUR.set(false);
        count
    };
    assert_eq!(differing(false), 0, "the true footprint is exact");
    assert!(
        differing(true) > 0,
        "a too-narrow footprint must show in the output"
    );
}

/// A planned layer whose quad lies outside every visible output is not
/// drawn at all (decision `render/visible-crop-skips-hidden-layers`); a later wider output redraws it.
#[test]
fn a_layer_outside_the_visible_outputs_is_skipped_until_shown() {
    let gpu = Gpu::new(Gpu::instance(), None).expect("Vulkan GPU required");
    let mut side = layer(
        [40, 40],
        vec![ImageEffect::Godrays(godrays([0.5, 0.5], 0.4, None, 0))],
    );
    side.origin = [30., 72., 0.];
    let mut background = layer([344, 144], vec![]);
    background.blend_mode = BlendMode::Opaque;
    let scene = scene(vec![background, side]);
    let mut whole = reference(&gpu, &scene);
    let mut cropped = poisoned(&gpu, &scene);
    // 9:16 shows scene x 131.5..212.5; the layer spans 10..50.
    let (narrow, wide) = (SIZES[3], SIZES[2]);
    cropped.set_visible_outputs(&[narrow]).expect("size");
    let actual = rendered(&gpu, &mut cropped, narrow, TIMES[1]);
    let statistics = cropped.production_statistics().expect("current production");
    assert_eq!(statistics.effect_passes, 0, "the hidden chain is not drawn");
    assert!(cropped.visible_crop_engaged());
    let expected = rendered(&gpu, &mut whole, narrow, TIMES[1]);
    assert_same("skipped", "narrow", &expected, &actual);
    // The same production composed wider shows the layer: redrawn first.
    let publication = cropped.current_publication().expect("current production");
    let output = target(&gpu, wide);
    let camera = cropped.camera_offset();
    cropped
        .compose_current(&gpu, &output.texture, camera, publication)
        .expect("compose");
    let statistics = cropped.production_statistics().expect("current production");
    assert_eq!(statistics.redrawn_passes, 5, "the godrays chain is redrawn");
    let actual = readback(&gpu, &output, wide).expect("readback");
    let expected = rendered(&gpu, &mut whole, wide, TIMES[1]);
    assert_same("skipped", "wide", &expected, &actual);
}
