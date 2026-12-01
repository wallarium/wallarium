//! Integrated Scene text against frozen independent native masks; no output fitting.

use std::{fs, path::PathBuf, time::Duration};
use wlr_content::{BlendMode, ImageSource, Limits, Scene, load_scene, rasterize_text};

const WIDTH: usize = 512;
const HEIGHT: usize = 256;
const RGB_L1_LIMIT: f64 = 0.06;
const SUPPORT_IOU_MIN: f64 = 0.90;
const SUPPORT: u8 = 16;

struct Reference {
    mask: &'static [u8],
    // Native size_px from fixtures/scenes/text-proof/reference/provenance.json.
    size_px: f32,
    advance: f64,
    // Native geometric ink minX,minY,maxX,maxY relative to baseline.
    ink: [f64; 4],
}
const REFERENCES: [Reference; 3] = [
    Reference {
        mask: include_bytes!("../../../fixtures/scenes/text-proof/reference/latin-32.alpha"),
        size_px: 32.0,
        advance: 111.46875,
        ink: [0.25, -23.328125, 109.71875, 6.65625],
    },
    Reference {
        mask: include_bytes!("../../../fixtures/scenes/text-proof/reference/arabic-32.alpha"),
        size_px: 32.0,
        advance: 135.78125,
        ink: [2.1875, -24.3125, 133.125, 7.6875],
    },
    Reference {
        mask: include_bytes!("../../../fixtures/scenes/text-proof/reference/arabic-marks-64.alpha"),
        size_px: 64.0,
        advance: 271.5625,
        ink: [4.375, -59.375, 266.25, 15.375],
    },
];

#[derive(Clone, Copy)]
struct Layer {
    reference: usize,
    center: [f64; 2],
    scale: [f64; 2],
    rotation: f64,
    color: [f64; 3],
    alpha: f64,
}
const CENTER: [Layer; 1] = [Layer {
    reference: 0,
    center: [170.0, 128.0],
    scale: [1.0; 2],
    rotation: 0.0,
    color: [1.0; 3],
    alpha: 1.0,
}];
const TRANSFORM: [Layer; 1] = [Layer {
    reference: 1,
    center: [250.0, 128.0],
    scale: [1.25, 0.75],
    rotation: 0.3,
    color: [1.0; 3],
    alpha: 1.0,
}];
const OVERLAP: [Layer; 2] = [
    Layer {
        reference: 2,
        center: [250.0, 128.0],
        scale: [1.0; 2],
        rotation: 0.0,
        color: [1.0, 0.1, 0.05],
        alpha: 0.6,
    },
    Layer {
        reference: 2,
        center: [250.0, 128.0],
        scale: [1.0; 2],
        rotation: 0.0,
        color: [0.05, 0.7, 1.0],
        alpha: 0.7,
    },
];
const CASES: [(&str, &[Layer]); 3] = [
    ("center", &CENTER),
    ("transform", &TRANSFORM),
    ("overlap", &OVERLAP),
];

fn fixtures() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures")
}
fn scene_fixture(name: &str) -> PathBuf {
    fixtures().join("scenes/text-proof").join(name)
}
fn load(name: &str) -> Scene {
    load_scene(
        &scene_fixture(name),
        Some(&fixtures().join("fonts/dejavu-sans")),
    )
    .expect("first-party text Scene must load through explicit licensed shared font")
}

// Coordinates are original canvas pixel coordinates: integer+0.5 is a texel center.
fn native_alpha(reference: &Reference, x: f64, y: f64) -> f64 {
    let (x, y) = (x - 0.5, y - 0.5);
    let (left, top) = (x.floor() as i32, y.floor() as i32);
    let (fx, fy) = (x - x.floor(), y - y.floor());
    let fetch = |x: i32, y: i32| {
        if !(0..1024).contains(&x) || !(0..256).contains(&y) {
            0.0
        } else {
            f64::from(reference.mask[y as usize * 1024 + x as usize]) / 255.0
        }
    };
    (fetch(left, top) * (1.0 - fx) + fetch(left + 1, top) * fx) * (1.0 - fy)
        + (fetch(left, top + 1) * (1.0 - fx) + fetch(left + 1, top + 1) * fx) * fy
}

#[derive(Clone, Copy)]
enum Control {
    Original,
    Mirror,
    UpTwoPixels,
    ReverseOrder,
}

// This oracle never receives the loaded Scene/candidate geometry or mask bytes.
fn expected(layers: &[Layer], control: Control) -> Vec<u8> {
    let mut rgba = vec![0; WIDTH * HEIGHT * 4];
    let layers: Vec<_> = if matches!(control, Control::ReverseOrder) {
        layers.iter().rev().collect()
    } else {
        layers.iter().collect()
    };
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            let mut color = [0.0f64; 3];
            for layer in &layers {
                let reference = &REFERENCES[layer.reference];
                let (sin, cos) = layer.rotation.sin_cos();
                let dx = x as f64 + 0.5 - layer.center[0];
                let dy = HEIGHT as f64
                    - y as f64
                    - 0.5
                    - layer.center[1]
                    - if matches!(control, Control::UpTwoPixels) {
                        2.0
                    } else {
                        0.0
                    };
                let mut local_x = (cos * dx + sin * dy) / layer.scale[0];
                let local_y = (-sin * dx + cos * dy) / layer.scale[1];
                if matches!(control, Control::Mirror) {
                    local_x = -local_x;
                }
                let native_ink_center_y =
                    (reference.ink[1].floor() + reference.ink[3].ceil()) * 0.5;
                let alpha = native_alpha(
                    reference,
                    64.0 + local_x + reference.advance * 0.5,
                    128.0 + native_ink_center_y - local_y,
                ) * layer.alpha;
                for (channel, source) in color.iter_mut().zip(layer.color) {
                    *channel = source * alpha + *channel * (1.0 - alpha);
                }
            }
            let pixel = &mut rgba[(y * WIDTH + x) * 4..][..4];
            for (target, value) in pixel[..3].iter_mut().zip(color) {
                *target = (value * 255.0).round() as u8;
            }
            pixel[3] = 255;
        }
    }
    rgba
}

#[derive(Debug)]
struct Comparison {
    normalized_l1: f64,
    support_iou: f64,
    alpha_opaque: bool,
}
impl Comparison {
    fn passes(&self) -> bool {
        self.normalized_l1 <= RGB_L1_LIMIT
            && self.support_iou >= SUPPORT_IOU_MIN
            && self.alpha_opaque
    }
}
fn compare(actual: &[u8], reference: &[u8]) -> Comparison {
    assert_eq!(actual.len(), WIDTH * HEIGHT * 4);
    assert_eq!(reference.len(), actual.len());
    let (mut difference, mut energy, mut intersection, mut union) = (0u64, 0u64, 0usize, 0usize);
    let mut opaque = true;
    for (actual, reference) in actual
        .as_chunks::<4>()
        .0
        .iter()
        .zip(reference.as_chunks::<4>().0)
    {
        for (actual, reference) in actual[..3].iter().zip(&reference[..3]) {
            difference += u64::from(actual.abs_diff(*reference));
            energy += u64::from((*actual).max(*reference));
        }
        let a = actual[..3].iter().copied().max().unwrap() >= SUPPORT;
        let b = reference[..3].iter().copied().max().unwrap() >= SUPPORT;
        intersection += usize::from(a && b);
        union += usize::from(a || b);
        opaque &= actual[3] == 255;
    }
    assert!(energy > 0 && union > 0, "a blank oracle must never pass");
    Comparison {
        normalized_l1: difference as f64 / energy as f64,
        support_iou: intersection as f64 / union as f64,
        alpha_opaque: opaque,
    }
}

#[test]
fn scene_text_sizes_match_the_native_reference_pixels_per_em() {
    let font = include_bytes!("../../../fixtures/fonts/dejavu-sans/DejaVuSans.ttf");
    for (name, layers) in CASES {
        let scene = load(name);
        let json = fs::read(scene_fixture(name).join("scene.json")).expect("text-proof scene JSON");
        let authored: serde_json::Value = serde_json::from_slice(&json).expect("valid scene JSON");
        let objects = authored["objects"].as_array().expect("authored objects");
        assert_eq!(objects.len(), layers.len(), "{name}: authored layer count");
        assert_eq!(
            scene.images.len(),
            layers.len(),
            "{name}: loaded layer count"
        );

        for (index, ((object, image), layer)) in
            objects.iter().zip(&scene.images).zip(layers).enumerate()
        {
            let size_px = REFERENCES[layer.reference].size_px;
            let pointsize = object["pointsize"].as_f64().expect("numeric pointsize") as f32;
            assert_eq!(
                pointsize * 300.0 / 72.0,
                size_px,
                "{name} layer {index}: px/em"
            );

            // Static text retains only the raster. Compare it with a direct render at the reference size.
            let text = object["text"].as_str().expect("authored text");
            let expected = rasterize_text(text, font, size_px, Limits::default())
                .expect("raster at native reference size");
            let ImageSource::Texture(actual) = &image.source else {
                panic!("{name} layer {index}: expected a text texture");
            };
            assert!(
                actual == &expected.image,
                "{name} layer {index}: loaded texture differs from the raster at {size_px} px/em"
            );
        }
    }
}

#[test]
fn scene_geometry_uses_authored_centers_transforms_and_independent_native_bounds() {
    for (name, layers) in CASES {
        let scene = load(name);
        assert_eq!([scene.width, scene.height], [WIDTH as u32, HEIGHT as u32]);
        assert_eq!(scene.clear_color, [0.0, 0.0, 0.0, 1.0]);
        assert_eq!(
            scene.images.len(),
            layers.len(),
            "{name}: authored ordered layers"
        );
        for (image, layer) in scene.images.iter().zip(layers) {
            let reference = &REFERENCES[layer.reference];
            assert_eq!(reference.mask.len(), 1024 * 256);
            let crop_center =
                (reference.ink[0].floor() + reference.ink[2].ceil() - reference.advance) * 0.5;
            let (sin, cos) = layer.rotation.sin_cos();
            let center = [
                layer.center[0] + cos * crop_center * layer.scale[0],
                layer.center[1] + sin * crop_center * layer.scale[0],
            ];
            let tolerance = layer.scale[0].abs() + 0.001; // one native pixel edge allowance
            for (axis, expected_center) in center.iter().enumerate() {
                assert!(
                    (f64::from(image.origin[axis]) - expected_center).abs() <= tolerance,
                    "{name}: axis {axis}, native-only expected center {center:?}, actual {:?}",
                    image.origin
                );
                assert!((f64::from(image.scale[axis]) - layer.scale[axis]).abs() < 0.00001);
            }
            assert!((f64::from(image.angles[2]) - layer.rotation).abs() < 0.00001);
            assert_eq!(image.angles[..2], [0.0, 0.0]);
            let extents = [
                reference.ink[2].ceil() - reference.ink[0].floor(),
                reference.ink[3].ceil() - reference.ink[1].floor(),
            ];
            for (actual, expected) in image.size.iter().zip(extents) {
                assert!(
                    (f64::from(*actual) - expected).abs() <= 2.0,
                    "{name}: native ink edge allowance"
                );
            }
            for (actual, expected) in image
                .color
                .iter()
                .map(|value| f64::from(*value))
                .zip(layer.color.into_iter().chain([layer.alpha]))
            {
                assert!(
                    (actual - expected).abs() < 0.00001,
                    "{name}: color/alpha order"
                );
            }
            assert!(matches!(image.blend_mode, BlendMode::Translucent));
        }
    }
}

#[test]
fn frozen_reference_controls_detect_mirror_translation_and_overlap_order_without_gpu() {
    for (name, layers) in CASES {
        let reference = expected(layers, Control::Original);
        assert!(compare(&reference, &reference).passes());
        for control in [Control::Mirror, Control::UpTwoPixels] {
            let metrics = compare(&expected(layers, control), &reference);
            eprintln!("{name} negative control: {metrics:?}");
            assert!(
                !metrics.passes(),
                "{name}: insufficient negative-control sensitivity {metrics:?}"
            );
        }
        if name == "overlap" {
            let metrics = compare(&expected(layers, Control::ReverseOrder), &reference);
            eprintln!("{name} reverse order: {metrics:?}");
            assert!(
                !metrics.passes(),
                "reverse-order control insufficient: {metrics:?}"
            );
        }
    }
}

fn save_evidence(
    directory: &std::path::Path,
    name: &str,
    actual: &[u8],
    reference: &[u8],
    metrics: &Comparison,
) {
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    assert_eq!(actual.len(), WIDTH * HEIGHT * 4);
    assert_eq!(reference.len(), WIDTH * HEIGHT * 4);
    let json = format!(
        "{{\"case_id\":\"{name}\",\"width\":{WIDTH},\"height\":{HEIGHT},\"normalized_rgb_l1\":{},\"support_iou\":{},\"alpha_opaque\":{},\"passed\":{},\"rgb_l1_limit\":{RGB_L1_LIMIT},\"support_threshold\":{SUPPORT},\"support_iou_min\":{SUPPORT_IOU_MIN}}}\n",
        metrics.normalized_l1,
        metrics.support_iou,
        metrics.alpha_opaque,
        metrics.passes(),
    );
    assert!(json.len() <= 4096);
    for (suffix, bytes) in [
        ("actual.rgba", actual),
        ("expected.rgba", reference),
        ("metrics.json", json.as_bytes()),
    ] {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(directory.join(format!("{name}-{suffix}")))
            .expect("private create-new evidence file; existing output must not be overwritten");
        file.write_all(bytes)
            .expect("retain complete case evidence before comparison assertion");
    }
}

#[test]
#[ignore = "requires Vulkan GPU; bounded integrated Scene text proof, ENV only"]
fn integrated_scene_text_matches_native_masks_in_all_three_cases() {
    let output = PathBuf::from(
        std::env::var_os("WLR_TEXT_PROOF_OUTPUT_DIR")
            .expect("explicit existing absolute WLR_TEXT_PROOF_OUTPUT_DIR required"),
    );
    assert!(
        output.is_absolute() && output.is_dir(),
        "WLR_TEXT_PROOF_OUTPUT_DIR must be an existing absolute directory"
    );
    let gpu = wlr_render::Gpu::new(wlr_render::Gpu::instance(), None)
        .expect("explicit text Scene GPU gate");
    for (name, layers) in CASES {
        let scene = load(name);
        let mut renderer =
            wlr_render::SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm)
                .expect("prepared text Scene renderer");
        let actual = renderer
            .capture(&gpu, [WIDTH as u32, HEIGHT as u32], Duration::ZERO, 0)
            .expect("capture failure stops all remaining cases");
        let reference = expected(layers, Control::Original);
        let metrics = compare(&actual, &reference);
        save_evidence(&output, name, &actual, &reference, &metrics);
        eprintln!("{name} GPU comparison: {metrics:?}");
        assert!(
            metrics.passes(),
            "{name}: frozen integrated text thresholds {metrics:?}"
        );
    }
}
