//! Placement on the output: contain, stretch, cover position and visible crop.
use std::time::Duration;

use super::*;
use wlr_content::{
    AlphaMode, BlendMode, BloomSettings, CameraParallax, CpuFrameView, DecodedImage, PixelFormat,
    Scene,
};

fn target(gpu: &Gpu, size: [u32; 2]) -> ImageTarget {
    ImageTarget::new(gpu, size[0], size[1], wgpu::TextureFormat::Rgba8Unorm).expect("output")
}

fn rendered(gpu: &Gpu, renderer: &mut SceneRenderer, size: [u32; 2], time: Duration) -> Vec<u8> {
    let output = target(gpu, size);
    renderer
        .render(gpu, &output.texture, time, 0)
        .expect("render");
    readback(gpu, &output, size).expect("readback")
}

fn differing(expected: &[u8], actual: &[u8]) -> usize {
    expected
        .as_chunks::<4>()
        .0
        .iter()
        .zip(actual.as_chunks::<4>().0.iter())
        .filter(|(a, b)| a != b)
        .count()
        + expected.len().abs_diff(actual.len())
}

/// Scene 320x200 (16:10): a gray middle framed by 24-unit strips, left red,
/// right blue, top green, bottom yellow (left/right take the corners).
fn edge_scene() -> Scene {
    let (width, height) = (320u32, 200u32);
    let mut rgba = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height {
        for x in 0..width {
            rgba.extend(match () {
                () if x < 24 => RED,
                () if x >= width - 24 => BLUE,
                () if y < 24 => GREEN,
                () if y >= height - 24 => YELLOW,
                () => GRAY,
            });
        }
    }
    let (_, mut scene) = super::visible_crop_gpu_tests::scenes().swap_remove(0);
    scene.width = width;
    scene.height = height;
    scene.clear_color = [0.1, 0.2, 0.3, 1.];
    let mut image = scene.images.swap_remove(0);
    image.source = wlr_content::ImageSource::Texture(DecodedImage {
        width,
        height,
        rgba,
    });
    image.effects.clear();
    image.blend_mode = BlendMode::Opaque;
    image.origin = [160., 100., 0.];
    image.size = [320., 200.];
    scene.images = vec![image];
    scene
}

const RED: [u8; 4] = [255, 0, 0, 255];
const BLUE: [u8; 4] = [0, 0, 255, 255];
const GREEN: [u8; 4] = [0, 255, 0, 255];
const YELLOW: [u8; 4] = [255, 255, 0, 255];
const GRAY: [u8; 4] = [128, 128, 128, 255];
const BLACK: [u8; 4] = [0, 0, 0, 255];

const WIDE: [u32; 2] = [420, 180];
const NARROW: [u32; 2] = [144, 256];
const SAME: [u32; 2] = [160, 100];

fn pixel(frame: &[u8], size: [u32; 2], x: u32, y: u32) -> [u8; 4] {
    let at = ((y * size[0] + x) * 4) as usize;
    frame[at..at + 4].try_into().expect("pixel")
}

fn placed(gpu: &Gpu, scene: &Scene, placement: Placement, size: [u32; 2]) -> Vec<u8> {
    let mut renderer =
        SceneRenderer::new(gpu, scene, wgpu::TextureFormat::Rgba8Unorm).expect("scene");
    renderer.set_placement(placement);
    rendered(gpu, &mut renderer, size, Duration::ZERO)
}

fn fit(fit: Fit) -> Placement {
    Placement::new(fit, Placement::CENTER).expect("placement")
}

/// Every pixel of `rect` (`[x0, y0, x1, y1]`) has `color`.
fn assert_fill(frame: &[u8], size: [u32; 2], rect: [u32; 4], color: [u8; 4], case: &str) {
    for y in rect[1]..rect[3] {
        for x in rect[0]..rect[2] {
            assert_eq!(pixel(frame, size, x, y), color, "{case} at ({x}, {y})");
        }
    }
}

/// The content of a contain frame equals the cover frame of the content's
/// own size (same aspect as the scene) within filtering rounding.
fn assert_content_matches(gpu: &Gpu, scene: &Scene, frame: &[u8], size: [u32; 2], rect: [u32; 4]) {
    let inner = [rect[2] - rect[0], rect[3] - rect[1]];
    let reference = placed(gpu, scene, Placement::default(), inner);
    let mut worst = 0u8;
    for y in 0..inner[1] {
        for x in 0..inner[0] {
            let a = pixel(frame, size, rect[0] + x, rect[1] + y);
            let b = pixel(&reference, inner, x, y);
            for channel in 0..4 {
                worst = worst.max(a[channel].abs_diff(b[channel]));
            }
        }
    }
    assert!(worst <= 2, "contain content {size:?} differs by {worst}");
}

#[test]
fn contain_shows_the_whole_scene_between_black_margins() {
    let gpu = Gpu::new(Gpu::instance(), None).expect("Vulkan GPU required");
    for scene in [edge_scene(), {
        let mut bloom = edge_scene();
        bloom.bloom = Some(BloomSettings {
            strength: 0.,
            threshold: 1.,
        });
        bloom
    }] {
        let bloom = scene.bloom.is_some();
        // 21:9: 288x180 content, 66 px bars left and right.
        let frame = placed(&gpu, &scene, fit(Fit::Contain), WIDE);
        assert_fill(&frame, WIDE, [0, 0, 66, 180], BLACK, "21:9 left bar");
        assert_fill(&frame, WIDE, [354, 0, 420, 180], BLACK, "21:9 right bar");
        assert_eq!(pixel(&frame, WIDE, 67, 90), RED, "21:9 scene left edge");
        assert_eq!(pixel(&frame, WIDE, 352, 90), BLUE, "21:9 scene right edge");
        assert_eq!(pixel(&frame, WIDE, 210, 1), GREEN, "21:9 scene top");
        assert_eq!(pixel(&frame, WIDE, 210, 178), YELLOW, "21:9 scene bottom");
        if !bloom {
            assert_content_matches(&gpu, &scene, &frame, WIDE, [66, 0, 354, 180]);
        }
        // 9:16: 144x90 content, 83 px bars top and bottom.
        let frame = placed(&gpu, &scene, fit(Fit::Contain), NARROW);
        assert_fill(&frame, NARROW, [0, 0, 144, 83], BLACK, "9:16 top bar");
        assert_fill(&frame, NARROW, [0, 173, 144, 256], BLACK, "9:16 bottom bar");
        assert_eq!(pixel(&frame, NARROW, 1, 128), RED, "9:16 scene left edge");
        assert_eq!(
            pixel(&frame, NARROW, 142, 128),
            BLUE,
            "9:16 scene right edge"
        );
        assert_eq!(pixel(&frame, NARROW, 72, 84), GREEN, "9:16 scene top");
        assert_eq!(pixel(&frame, NARROW, 72, 171), YELLOW, "9:16 scene bottom");
        if !bloom {
            assert_content_matches(&gpu, &scene, &frame, NARROW, [0, 83, 144, 173]);
        }
        // 16:10 is the scene's aspect: contain is cover, byte for byte.
        assert_eq!(
            placed(&gpu, &scene, fit(Fit::Contain), SAME),
            placed(&gpu, &scene, Placement::default(), SAME),
            "16:10 contain"
        );
    }
}

/// Layers past the scene edge spill into the output under cover; contain
/// paints the margins over them.
#[test]
fn contain_margins_cover_layers_past_the_scene_edge() {
    let gpu = Gpu::new(Gpu::instance(), None).expect("Vulkan GPU required");
    let mut scene = edge_scene();
    scene.images[0].size = [640., 400.];
    let frame = placed(&gpu, &scene, fit(Fit::Contain), WIDE);
    assert_fill(&frame, WIDE, [0, 0, 66, 180], BLACK, "spill left");
    assert_fill(&frame, WIDE, [354, 0, 420, 180], BLACK, "spill right");
}

#[test]
fn stretch_fills_every_aspect_with_the_whole_scene() {
    let gpu = Gpu::new(Gpu::instance(), None).expect("Vulkan GPU required");
    for size in [SAME, WIDE, NARROW] {
        let frame = placed(&gpu, &edge_scene(), fit(Fit::Stretch), size);
        let [w, h] = size;
        assert_eq!(pixel(&frame, size, 0, h / 2), RED, "{size:?} left");
        assert_eq!(pixel(&frame, size, w - 1, h / 2), BLUE, "{size:?} right");
        assert_eq!(pixel(&frame, size, w / 2, 0), GREEN, "{size:?} top");
        assert_eq!(pixel(&frame, size, w / 2, h - 1), YELLOW, "{size:?} bottom");
        assert_eq!(pixel(&frame, size, w / 2, h / 2), GRAY, "{size:?} middle");
    }
    let gpu_same = placed(&gpu, &edge_scene(), fit(Fit::Stretch), SAME);
    assert_eq!(
        gpu_same,
        placed(&gpu, &edge_scene(), Placement::default(), SAME),
        "16:10 stretch is cover"
    );
}

/// Position 0, 0.5 and 1 on each cropped axis: the crop window moves to the
/// scene's edge (9:16 crops X, 21:9 crops Y).
#[test]
fn cover_position_moves_the_crop_window() {
    let gpu = Gpu::new(Gpu::instance(), None).expect("Vulkan GPU required");
    let scene = edge_scene();
    let at = |position| Placement::new(Fit::Cover, position).expect("position");
    let [w, h] = NARROW;
    let left = placed(&gpu, &scene, at([0., 0.5]), NARROW);
    assert_eq!(
        pixel(&left, NARROW, 0, h / 2),
        RED,
        "x=0 shows the left edge"
    );
    assert_eq!(
        pixel(&left, NARROW, w - 1, h / 2),
        GRAY,
        "x=0 hides the right edge"
    );
    let center = placed(&gpu, &scene, at([0.5, 0.5]), NARROW);
    assert_eq!(
        pixel(&center, NARROW, 0, h / 2),
        GRAY,
        "x=.5 hides the left edge"
    );
    assert_eq!(
        pixel(&center, NARROW, w - 1, h / 2),
        GRAY,
        "x=.5 hides the right edge"
    );
    let right = placed(&gpu, &scene, at([1., 0.5]), NARROW);
    assert_eq!(
        pixel(&right, NARROW, w - 1, h / 2),
        BLUE,
        "x=1 shows the right edge"
    );
    assert_eq!(
        pixel(&right, NARROW, 0, h / 2),
        GRAY,
        "x=1 hides the left edge"
    );
    let [w, h] = WIDE;
    let top = placed(&gpu, &scene, at([0.5, 0.]), WIDE);
    assert_eq!(pixel(&top, WIDE, w / 2, 0), GREEN, "y=0 shows the top");
    assert_eq!(
        pixel(&top, WIDE, w / 2, h - 1),
        GRAY,
        "y=0 hides the bottom"
    );
    let middle = placed(&gpu, &scene, at([0.5, 0.5]), WIDE);
    assert_eq!(pixel(&middle, WIDE, w / 2, 0), GRAY, "y=.5 hides the top");
    assert_eq!(
        pixel(&middle, WIDE, w / 2, h - 1),
        GRAY,
        "y=.5 hides the bottom"
    );
    let bottom = placed(&gpu, &scene, at([0.5, 1.]), WIDE);
    assert_eq!(
        pixel(&bottom, WIDE, w / 2, h - 1),
        YELLOW,
        "y=1 shows the bottom"
    );
    assert_eq!(pixel(&bottom, WIDE, w / 2, 0), GRAY, "y=1 hides the top");
    // The uncropped axis ignores the position; the center is the default.
    assert_eq!(center, placed(&gpu, &scene, Placement::default(), NARROW));
    assert_eq!(
        placed(&gpu, &scene, at([0., 0.5]), WIDE),
        placed(&gpu, &scene, Placement::default(), WIDE),
        "21:9 does not crop X"
    );
}

/// The same scenes as the crop identity: poison against off, byte for byte,
/// under contain, stretch and an edge cover position.
#[test]
fn visible_crop_is_exact_under_contain_stretch_and_position() {
    let gpu = Gpu::new(Gpu::instance(), None).expect("Vulkan GPU required");
    let times = [Duration::ZERO, Duration::from_millis(7_700)];
    let sizes = [[160, 100], [252, 108], [90, 160]];
    let placements = [
        fit(Fit::Contain),
        fit(Fit::Stretch),
        Placement::new(Fit::Cover, [0., 1.]).expect("position"),
        Placement::new(Fit::Cover, [1., 0.]).expect("position"),
    ];
    for (name, scene) in super::visible_crop_gpu_tests::scenes() {
        for placement in placements {
            let mut whole =
                SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm).expect("scene");
            whole.set_visible_crop(VisibleCrop::Off);
            whole.set_placement(placement);
            let mut cropped =
                SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm).expect("scene");
            cropped.set_visible_crop(VisibleCrop::Poison);
            cropped.set_placement(placement);
            for time in times {
                for size in sizes {
                    cropped.set_visible_outputs(&[size]).expect("size");
                    let actual = rendered(&gpu, &mut cropped, size, time);
                    let expected = rendered(&gpu, &mut whole, size, time);
                    let count = differing(&expected, &actual);
                    assert_eq!(count, 0, "{name} {placement:?} {size:?} at {time:?}");
                }
            }
        }
    }
}

/// Mouse under contain: a pointer in a margin is no event (the held sample,
/// the pointer and the parallax stay); on the scene it maps to its scene point.
#[test]
fn contain_pointer_in_a_margin_is_no_event_for_parallax() {
    let gpu = Gpu::new(Gpu::instance(), None).expect("Vulkan GPU required");
    let mut scene = edge_scene();
    scene.parallax = Some(CameraParallax {
        amount: 0.5,
        delay: 0.,
        mouse_influence: 1.,
    });
    let mut renderer =
        SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm).expect("scene");
    renderer.set_placement(fit(Fit::Contain));
    renderer.advance_camera(Duration::ZERO).expect("camera");
    let still = renderer.camera_offset();
    // Column 30 of 420 is in the left bar.
    renderer
        .set_camera_sample(Some([30. / 420., 0.5]), WIDE)
        .expect("margin sample");
    assert_eq!(renderer.camera_sample, None, "margin is not on the scene");
    assert_eq!(renderer.pointer_position, None, "no pointer observed yet");
    renderer
        .advance_camera(Duration::from_millis(500))
        .expect("camera");
    assert_eq!(
        renderer.camera_offset(),
        still,
        "parallax does not react to a margin"
    );
    // Pixel (66 + 72, 45): a quarter across and down the scene.
    renderer
        .set_camera_sample(Some([138. / 420., 45. / 180.]), WIDE)
        .expect("scene sample");
    let sample = renderer.camera_sample.expect("on the scene").components();
    assert!(
        (sample[0] - 0.25).abs() < 1e-6 && (sample[1] - 0.25).abs() < 1e-6,
        "{sample:?}"
    );
    renderer
        .advance_camera(Duration::from_millis(1_000))
        .expect("camera");
    let moved = renderer.camera_offset();
    assert_ne!(moved, still, "parallax follows the scene point");
    // Back into a margin: the held sample stays, nothing jumps.
    renderer
        .set_camera_sample(Some([400. / 420., 0.9]), WIDE)
        .expect("margin sample");
    assert_eq!(
        renderer.camera_sample.map(SceneUv::components),
        Some(sample),
        "a margin keeps the held sample"
    );
}

/// Video frames follow the same placement: contain bars are black, stretch
/// shows every edge, cover position moves the window.
#[test]
fn video_frames_follow_the_placement() {
    let gpu = Gpu::new(Gpu::instance(), None).expect("Vulkan GPU required");
    let scene = edge_scene();
    let wlr_content::ImageSource::Texture(image) = &scene.images[0].source else {
        unreachable!("edge scene has a texture")
    };
    let mut video = FrameRenderer::new(&gpu, wgpu::TextureFormat::Rgba8Unorm).expect("video");
    video
        .upload(
            &gpu,
            CpuFrameView {
                pixels: &image.rgba,
                width: image.width,
                height: image.height,
                stride: image.width as usize * 4,
                timestamp: Duration::ZERO,
                format: PixelFormat::Rgba8,
                alpha: AlphaMode::Opaque,
                color: wlr_content::ColorSpace::Srgb,
            },
        )
        .expect("upload");
    video.set_placement(fit(Fit::Contain));
    let frame = video.capture(&gpu, WIDE).expect("capture");
    assert_fill(&frame, WIDE, [0, 0, 66, 180], BLACK, "video 21:9 left bar");
    assert_fill(
        &frame,
        WIDE,
        [354, 0, 420, 180],
        BLACK,
        "video 21:9 right bar",
    );
    assert_eq!(pixel(&frame, WIDE, 67, 90), RED);
    assert_eq!(pixel(&frame, WIDE, 352, 90), BLUE);
    let frame = video.capture(&gpu, NARROW).expect("capture");
    assert_fill(&frame, NARROW, [0, 0, 144, 83], BLACK, "video 9:16 top bar");
    assert_fill(
        &frame,
        NARROW,
        [0, 173, 144, 256],
        BLACK,
        "video 9:16 bottom bar",
    );
    assert_eq!(pixel(&frame, NARROW, 72, 84), GREEN);
    assert_eq!(pixel(&frame, NARROW, 72, 171), YELLOW);
    let contain_same = video.capture(&gpu, SAME).expect("capture");
    video.set_placement(Placement::default());
    assert_eq!(contain_same, video.capture(&gpu, SAME).expect("capture"));
    video.set_placement(fit(Fit::Stretch));
    for size in [SAME, WIDE, NARROW] {
        let frame = video.capture(&gpu, size).expect("capture");
        let [w, h] = size;
        assert_eq!(pixel(&frame, size, 0, h / 2), RED, "video {size:?} left");
        assert_eq!(
            pixel(&frame, size, w - 1, h / 2),
            BLUE,
            "video {size:?} right"
        );
        assert_eq!(pixel(&frame, size, w / 2, 0), GREEN, "video {size:?} top");
        assert_eq!(
            pixel(&frame, size, w / 2, h - 1),
            YELLOW,
            "video {size:?} bottom"
        );
    }
    video.set_placement(Placement::new(Fit::Cover, [0., 1.]).expect("position"));
    let frame = video.capture(&gpu, NARROW).expect("capture");
    assert_eq!(pixel(&frame, NARROW, 0, 128), RED, "video x=0");
    video.set_placement(Placement::new(Fit::Cover, [0.5, 1.]).expect("position"));
    let frame = video.capture(&gpu, WIDE).expect("capture");
    assert_eq!(pixel(&frame, WIDE, 210, 179), YELLOW, "video y=1");
    assert_eq!(pixel(&frame, WIDE, 210, 0), GRAY, "video y=1 hides the top");
}
