//! First-party public-renderer camera proof. The oracle never calls production
//! camera, projection, transform or sampling helpers. No OS pointer is involved.
use std::f64::consts::{FRAC_PI_2, LN_2};
use wlr_content::{BlendMode, BloomSettings, CameraParallax, DecodedImage, Scene, SceneImage};

#[derive(Clone, Copy)]
struct Quad {
    origin: [f64; 2],
    size: [f64; 2],
    angle: f64,
    depth: [f64; 2],
    color: [u8; 4],
}
#[derive(Clone, Copy)]
struct Profile {
    name: &'static str,
    extent: [u32; 2],
    output: [u32; 2],
    amount: f64,
    influence: f64,
    rate: f64,
    bloom: bool,
    moving: Quad,
    marker: Quad,
}
const MOVING: Quad = Quad {
    origin: [96.375, 47.125],
    size: [26.0, 14.0],
    angle: FRAC_PI_2,
    depth: [1.0, 2.0],
    color: [220, 72, 31, 255],
};
const MARKER: Quad = Quad {
    origin: [126.125, 30.125],
    size: [8.0, 12.0],
    angle: 0.0,
    depth: [0.0, 0.0],
    color: [29, 191, 113, 255],
};
const PROFILES: [Profile; 3] = [
    Profile {
        name: "cover-rotation-depth",
        extent: [200, 100],
        output: [100, 100],
        amount: 0.2,
        influence: 0.5,
        rate: LN_2,
        bloom: false,
        moving: MOVING,
        marker: MARKER,
    },
    Profile {
        name: "actual-rate-0p1",
        extent: [3840, 2160],
        output: [640, 360],
        amount: 0.5,
        influence: 0.15,
        rate: 0.1,
        bloom: false,
        moving: Quad {
            origin: [1920.75, 1080.75],
            size: [600.0, 300.0],
            angle: 0.0,
            depth: [1.0, 0.0],
            color: [217, 61, 39, 255],
        },
        marker: Quad {
            origin: [2450.75, 750.75],
            size: [120.0, 180.0],
            angle: 0.0,
            depth: [0.0, 0.0],
            color: [23, 183, 127, 255],
        },
    },
    Profile {
        name: "camera-before-global-bloom",
        extent: [200, 100],
        output: [100, 100],
        amount: 0.8,
        influence: 0.5,
        rate: LN_2,
        bloom: true,
        moving: MOVING,
        marker: MARKER,
    },
];

#[derive(Clone, Copy)]
enum Wrong {
    None,
    WrongY,
    RotatedDelta,
    ZeroDepthMarker,
    GlobalShift,
    NoDelay,
    DoubleCameraCover,
    DoubleOutputCover,
    NoAdvance,
    BloomOrder,
}
const WRONG_GEOMETRY: [(&str, Wrong); 8] = [
    ("wrong-y", Wrong::WrongY),
    ("rotated-translation", Wrong::RotatedDelta),
    ("depth-zero-marker", Wrong::ZeroDepthMarker),
    ("global-final-shift", Wrong::GlobalShift),
    ("no-delay", Wrong::NoDelay),
    ("double-camera-cover", Wrong::DoubleCameraCover),
    ("double-output-cover", Wrong::DoubleOutputCover),
    ("no-advance", Wrong::NoAdvance),
];
struct Bitmap {
    extent: [u32; 2],
    rgba: Vec<u8>,
}

// Independent formula: ideal authored scalars remain f64. Production uploads
// their f32 representations; every mask edge has a preregistered safety gap.
fn motion(profile: Profile, seconds: f64, wrong: Wrong) -> [f64; 2] {
    if matches!(wrong, Wrong::NoAdvance) {
        return [0.0; 2];
    }
    let output = profile.output.map(f64::from);
    let size = profile.extent.map(f64::from);
    let scale = (output[0] / size[0]).max(output[1] / size[1]);
    let cover = [size[0] * scale / output[0], size[1] * scale / output[1]];
    let mut scene_uv = [0.5 + (0.75 - 0.5) / cover[0], 0.5 + (0.25 - 0.5) / cover[1]];
    if matches!(wrong, Wrong::DoubleCameraCover) {
        scene_uv = [
            0.5 + (scene_uv[0] - 0.5) / cover[0],
            0.5 + (scene_uv[1] - 0.5) / cover[1],
        ];
    }
    let weight = if matches!(wrong, Wrong::NoDelay) {
        1.0
    } else {
        1.0 - (-profile.rate * seconds).exp()
    };
    let sign = if matches!(wrong, Wrong::WrongY) {
        -1.0
    } else {
        1.0
    };
    [
        profile.amount * profile.influence * (scene_uv[0] - 0.5) * weight,
        profile.amount * profile.influence * (0.5 - scene_uv[1]) * weight * sign,
    ]
}
fn quads(profile: Profile) -> [Quad; 3] {
    [
        Quad {
            origin: [
                f64::from(profile.extent[0]) / 2.0,
                f64::from(profile.extent[1]) / 2.0,
            ],
            size: profile.extent.map(f64::from),
            angle: 0.0,
            depth: [0.0; 2],
            color: [11, 23, 37, 255],
        },
        profile.moving,
        profile.marker,
    ]
}
fn mask(profile: Profile, output: [u32; 2], seconds: f64, wrong: Wrong) -> Bitmap {
    let offset = motion(profile, seconds, wrong);
    let dims = profile.extent.map(f64::from);
    let scale = (f64::from(output[0]) / dims[0]).max(f64::from(output[1]) / dims[1]);
    let cover = [
        dims[0] * scale / f64::from(output[0]),
        dims[1] * scale / f64::from(output[1]),
    ];
    let mut pixels = Vec::with_capacity((output[0] * output[1] * 4) as usize);
    for y in 0..output[1] {
        for x in 0..output[0] {
            let extra = if matches!(wrong, Wrong::DoubleOutputCover) {
                cover
            } else {
                [1.0; 2]
            };
            let point = [
                dims[0] / 2.0
                    + (f64::from(x) + 0.5 - f64::from(output[0]) / 2.0) / scale / extra[0],
                dims[1] / 2.0
                    - (f64::from(y) + 0.5 - f64::from(output[1]) / 2.0) / scale / extra[1],
            ];
            let mut color = [0, 0, 0, 255];
            for (index, quad) in quads(profile).into_iter().enumerate() {
                let depth = if matches!(wrong, Wrong::GlobalShift)
                    || (index == 2 && matches!(wrong, Wrong::ZeroDepthMarker))
                {
                    profile.moving.depth
                } else {
                    quad.depth
                };
                let mut delta = [
                    dims[0] * depth[0] * offset[0],
                    dims[0] * depth[1] * offset[1],
                ];
                if matches!(wrong, Wrong::RotatedDelta) {
                    let (sin, cos) = quad.angle.sin_cos();
                    delta = [
                        cos * delta[0] - sin * delta[1],
                        sin * delta[0] + cos * delta[1],
                    ];
                }
                let d = [
                    point[0] - quad.origin[0] - delta[0],
                    point[1] - quad.origin[1] - delta[1],
                ];
                let (sin, cos) = quad.angle.sin_cos();
                let local = [cos * d[0] + sin * d[1], -sin * d[0] + cos * d[1]];
                if local[0].abs() < quad.size[0] / 2.0 && local[1].abs() < quad.size[1] / 2.0 {
                    color = quad.color;
                }
            }
            pixels.extend_from_slice(&color);
        }
    }
    Bitmap {
        extent: output,
        rgba: pixels,
    }
}
fn scene(profile: Profile) -> Scene {
    let images = quads(profile)
        .map(|q| SceneImage {
            initially_visible: true,
            source: wlr_content::ImageSource::Texture(DecodedImage {
                width: 1,
                height: 1,
                rgba: q.color.to_vec(),
            }),
            origin: [q.origin[0] as f32, q.origin[1] as f32, 0.0],
            parallax_depth: q.depth.map(|v| v as f32),
            perspective: false,
            size: q.size.map(|v| v as f32),
            scale: [1.0; 3],
            angles: [0.0, 0.0, q.angle as f32],
            color: [1.0; 4],
            blend_mode: BlendMode::Opaque,
            color_blend_mode: None,
            effects: Vec::new(),
            puppet: None,
            mesh: None,
        })
        .into_iter()
        .collect();
    Scene {
        draw_order: None,
        width: profile.extent[0],
        height: profile.extent[1],
        clear_color: [0.0, 0.0, 0.0, 1.0],
        images,
        particles: Vec::new(),
        particle_atlases: Vec::new(),
        sounds: Vec::new(),
        property_animations: Vec::new(),
        property_modules: Vec::new(),
        bloom: profile.bloom.then_some(BloomSettings {
            strength: 5.0,
            threshold: 0.5,
        }),
        shake: None,
        parallax: Some(CameraParallax {
            amount: profile.amount as f32,
            delay: profile.rate as f32,
            mouse_influence: profile.influence as f32,
        }),
    }
}

// Independent Bloom reference: Gaussian taps from `bloom::blur_taps` (the
// formula, not the shader) and f64 weighted four-texel reads, distinct from
// native WGSL. Each stage clamps/quantizes back to RGBA8.
fn sample(image: &Bitmap, uv: [f64; 2]) -> [f64; 4] {
    let p = std::array::from_fn::<_, 2, _>(|i| {
        uv[i].clamp(0.0, 1.0) * f64::from(image.extent[i]) - 0.5
    });
    let base = p.map(|v| v.floor() as i64);
    let f = p.map(|v| v - v.floor());
    let mut result = [0.0; 4];
    for (dx, dy, w) in [
        (0, 0, (1.0 - f[0]) * (1.0 - f[1])),
        (1, 0, f[0] * (1.0 - f[1])),
        (0, 1, (1.0 - f[0]) * f[1]),
        (1, 1, f[0] * f[1]),
    ] {
        let x = (base[0] + dx).clamp(0, i64::from(image.extent[0]) - 1) as usize;
        let y = (base[1] + dy).clamp(0, i64::from(image.extent[1]) - 1) as usize;
        for (c, value) in result.iter_mut().enumerate() {
            *value += f64::from(image.rgba[(y * image.extent[0] as usize + x) * 4 + c]) / 255.0 * w;
        }
    }
    result
}
fn bitmap(extent: [u32; 2], mut pixel: impl FnMut([f64; 2]) -> [f64; 4]) -> Bitmap {
    let mut rgba = Vec::with_capacity((extent[0] * extent[1] * 4) as usize);
    for y in 0..extent[1] {
        for x in 0..extent[0] {
            rgba.extend(
                pixel([
                    (f64::from(x) + 0.5) / f64::from(extent[0]),
                    (f64::from(y) + 0.5) / f64::from(extent[1]),
                ])
                .map(|v| (v.clamp(0.0, 1.0) * 255.0).round() as u8),
            );
        }
    }
    Bitmap { extent, rgba }
}
fn glow(scene: &Bitmap) -> Bitmap {
    let reduced = scene.extent.map(|v| (v / 4).max(1));
    let quarter = bitmap(reduced, |uv| {
        let mut c = [0.0; 3];
        for [x, y] in [[-1.0, -1.0], [1.0, 1.0], [-1.0, 1.0], [1.0, -1.0]] {
            let t = sample(
                scene,
                [
                    uv[0] + x / f64::from(scene.extent[0]),
                    uv[1] + y / f64::from(scene.extent[1]),
                ],
            );
            for i in 0..3 {
                c[i] += t[i] * 0.25;
            }
        }
        let factor = (c.into_iter().fold(0.0, f64::max) - 0.5).clamp(0.0, 1.0);
        c = c.map(|v| v * factor);
        let gray = c[0] * 0.2989 + c[1] * 0.5870 + c[2] * 0.1140;
        [
            (2.0 * c[0] - gray).max(0.0) * 5.0,
            (2.0 * c[1] - gray).max(0.0) * 5.0,
            (2.0 * c[2] - gray).max(0.0) * 5.0,
            1.0,
        ]
    });
    let eighth = scene.extent.map(|v| (v / 8).max(1));
    let weights = crate::bloom::blur_taps();
    let convolution = |input: &Bitmap, axis: usize| {
        bitmap(eighth, |uv| {
            let mut color = [0.0; 4];
            for (index, weight) in weights.into_iter().enumerate() {
                let mut at = uv;
                at[axis] += (index as f64 - 6.0) * 8.0 / f64::from(scene.extent[axis]);
                let s = sample(input, at);
                for i in 0..3 {
                    color[i] += s[i] * weight;
                }
            }
            color[3] = 1.0;
            color
        })
    };
    let horizontal = convolution(&quarter, 0);
    convolution(&horizontal, 1)
}
fn expected(profile: Profile, seconds: f64, wrong: Wrong) -> Bitmap {
    if !profile.bloom {
        return mask(profile, profile.output, seconds, wrong);
    }
    let source = mask(profile, profile.extent, seconds, wrong);
    let light = if matches!(wrong, Wrong::BloomOrder) {
        glow(&mask(profile, profile.extent, 0.0, Wrong::None))
    } else {
        glow(&source)
    };
    let combined = bitmap(profile.extent, |uv| {
        let s = sample(&source, uv);
        let b = sample(&light, uv);
        [s[0] + b[0], s[1] + b[1], s[2] + b[2], 1.0]
    });
    let size = profile.extent.map(f64::from);
    let out = profile.output.map(f64::from);
    let scale = (out[0] / size[0]).max(out[1] / size[1]);
    let cover = [size[0] * scale / out[0], size[1] * scale / out[1]];
    bitmap(profile.output, |uv| {
        sample(
            &combined,
            [
                0.5 + (uv[0] - 0.5) / cover[0],
                0.5 + (uv[1] - 0.5) / cover[1],
            ],
        )
    })
}
fn maximum(a: &[u8], b: &[u8]) -> Result<[u8; 4], String> {
    if a.len() != b.len() || a.is_empty() || !a.len().is_multiple_of(4) {
        return Err("RGBA extent mismatch".into());
    }
    let mut diff = [0; 4];
    for (i, (&a, &b)) in a.iter().zip(b).enumerate() {
        diff[i % 4] = diff[i % 4].max(a.abs_diff(b));
    }
    Ok(diff)
}
fn pixel_predicate(actual: &[u8], expected: &[u8], tolerance: u8) -> Result<bool, String> {
    let difference = maximum(actual, expected)?;
    Ok(difference.iter().all(|&value| value <= tolerance)
        && actual
            .as_chunks::<4>()
            .0
            .iter()
            .all(|pixel| pixel[3] == 255))
}
fn sensitivity(a: &Bitmap, b: &Bitmap) -> Result<[u8; 4], String> {
    let diff = maximum(&a.rgba, &b.rgba)?;
    if diff[..3].iter().all(|&v| v < 8) {
        return Err(format!("vacuous preregistered negative: {diff:?}"));
    }
    Ok(diff)
}
#[test]
fn independent_numeric_anchors_and_fullmask_wrong_variants_are_nonvacuous() {
    let p = PROFILES[0];
    let m = motion(p, 1.0, Wrong::None);
    assert!((200.0 * m[0] - 1.25).abs() < 1e-12);
    assert!((400.0 * m[1] - 5.0).abs() < 1e-12);
    let actual = motion(PROFILES[1], 1.0, Wrong::None);
    assert!((3840.0 * actual[0] - 6.85170590).abs() < 1e-8);
    assert_eq!(PROFILES[1].moving.depth[1], 0.0);
    let correct = expected(p, 1.0, Wrong::None);
    for (name, wrong) in WRONG_GEOMETRY {
        sensitivity(&correct, &expected(p, 1.0, wrong)).unwrap_or_else(|e| panic!("{name}: {e}"));
    }
    sensitivity(&correct, &expected(p, 2.0, Wrong::None)).unwrap();
    let p = PROFILES[1];
    let correct = expected(p, 1.0, Wrong::None);
    for wrong in [Wrong::NoDelay, Wrong::NoAdvance] {
        sensitivity(&correct, &expected(p, 1.0, wrong)).unwrap();
    }
    let p = PROFILES[2];
    sensitivity(
        &expected(p, 1.0, Wrong::None),
        &expected(p, 1.0, Wrong::BloomOrder),
    )
    .unwrap();
}

#[test]
fn independent_bloom_reference_has_a_fixed_strength_five_literal() {
    let source = Bitmap {
        extent: [16, 8],
        rgba: [153, 102, 51, 37].repeat(16 * 8),
    };
    let light = glow(&source);
    assert!(
        light
            .rgba
            .as_chunks::<4>()
            .0
            .iter()
            .all(|pixel| *pixel == [97, 46, 0, 255])
    );
    // Independently pinned extraction97/46/0 plus the unchanged source RGB.
    assert_eq!(
        [
            153 + light.rgba[0],
            102 + light.rgba[1],
            51 + light.rgba[2],
            255
        ],
        [250, 148, 51, 255]
    );
}

#[cfg(target_os = "linux")]
mod offscreen {
    use super::*;
    use crate::{Gpu, SceneRenderer};
    use std::fs::{self, File};
    use std::io::Read;
    use std::path::Path;
    use std::time::Duration;

    fn data_file(path: &Path, expected: &[u8]) -> Result<Vec<u8>, String> {
        let mut bytes = Vec::new();
        File::open(path)
            .map_err(|e| format!("{}: {e}", path.display()))?
            .take(expected.len() as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| e.to_string())?;
        if bytes != expected {
            return Err(format!(
                "frozen bytes changed or disagree with source oracle: {}",
                path.display()
            ));
        }
        Ok(bytes)
    }
    fn frame_name(seconds: u32) -> String {
        format!("expected-{seconds}s.rgba")
    }
    fn freeze(root: &Path) -> Result<(), String> {
        for p in PROFILES {
            let folder = root.join(p.name);
            fs::create_dir_all(&folder).map_err(|e| e.to_string())?;
            for second in 0..=2 {
                let image = expected(p, f64::from(second), Wrong::None);
                fs::write(folder.join(frame_name(second)), &image.rgba)
                    .map_err(|e| e.to_string())?;
            }
            let correct = expected(p, 1.0, Wrong::None);
            let variants = if p.name == PROFILES[0].name {
                WRONG_GEOMETRY.to_vec()
            } else if p.bloom {
                vec![("bloom-before-camera", Wrong::BloomOrder)]
            } else {
                vec![
                    ("no-delay", Wrong::NoDelay),
                    ("no-advance", Wrong::NoAdvance),
                ]
            };
            // No-advance2s is separately observable from the correctly held1s.
            sensitivity(&correct, &expected(p, 2.0, Wrong::None))?;
            for (name, wrong) in variants {
                let image = expected(p, 1.0, wrong);
                let wrong_passes =
                    pixel_predicate(&image.rgba, &correct.rgba, if p.bloom { 2 } else { 0 })?;
                fs::write(folder.join(format!("wrong-{name}.rgba")), &image.rgba)
                    .map_err(|e| e.to_string())?;
                sensitivity(&correct, &image).map_err(|e| format!("{} / {name}: {e}", p.name))?;
                if wrong_passes {
                    return Err(format!(
                        "wrong variant passed the positive pixel predicate: {name}"
                    ));
                }
            }
        }
        Ok(())
    }
    struct Frozen {
        profile: Profile,
        frames: [Vec<u8>; 3],
    }
    fn load_frozen(root: &Path) -> Result<Vec<Frozen>, String> {
        let mut frozen = Vec::new();
        for p in PROFILES {
            let path = root.join(p.name);
            let frames = [0u32, 1, 2].map(|s| {
                data_file(
                    &path.join(frame_name(s)),
                    &expected(p, f64::from(s), Wrong::None).rgba,
                )
            });
            let [zero, one, two] = frames;
            let frames = [zero?, one?, two?];
            // Recheck the same source-independent predicates before device use.
            let variants = if p.name == PROFILES[0].name {
                WRONG_GEOMETRY.to_vec()
            } else if p.bloom {
                vec![("bloom-before-camera", Wrong::BloomOrder)]
            } else {
                vec![
                    ("no-delay", Wrong::NoDelay),
                    ("no-advance", Wrong::NoAdvance),
                ]
            };
            for (name, wrong) in variants {
                let image = expected(p, 1.0, wrong);
                let diff = maximum(&frames[1], &image.rgba)?;
                if diff[..3].iter().all(|&v| v < 8) {
                    return Err(format!("CPU nonvacuity failed: {} / {name}", p.name));
                }
                data_file(&path.join(format!("wrong-{name}.rgba")), &image.rgba)?;
            }
            frozen.push(Frozen { profile: p, frames });
        }
        Ok(frozen)
    }
    struct Step<'a> {
        label: &'a str,
        capture_time: Duration,
        expected: &'a [u8],
        repeat: Option<&'a [u8]>,
    }
    fn capture(
        gpu: &Gpu,
        renderer: &mut SceneRenderer,
        p: Profile,
        step: Step<'_>,
    ) -> Result<Vec<u8>, String> {
        let Step {
            label,
            capture_time,
            expected,
            repeat,
        } = step;
        let internal = gpu.device.push_error_scope(wgpu::ErrorFilter::Internal);
        let memory = gpu.device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
        let validation = gpu.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let result = renderer
            .capture(gpu, p.output, capture_time, 0)
            .map_err(|e| e.to_string());
        let validation = pollster::block_on(validation.pop());
        let memory = pollster::block_on(memory.pop());
        let internal = pollster::block_on(internal.pop());
        let actual = result.map_err(|error| format!("{label}: driver error: {error}"))?;
        if let Some(error) = validation.or(memory).or(internal) {
            return Err(format!("{label}: driver error: {error}"));
        }
        let same = repeat.map(|prior| prior == actual.as_slice());
        if !pixel_predicate(&actual, expected, if p.bloom { 2 } else { 0 })? || same == Some(false)
        {
            return Err(format!(
                "{} / {label}: frozen image admission failed: max diff={:?}, repeat exact={same:?}",
                p.name,
                maximum(&actual, expected)?
            ));
        }
        Ok(actual)
    }
    fn run(fixture_root: &Path) -> Result<(), String> {
        // Check the expected frames and negative controls before creating the GPU.
        let frozen = load_frozen(fixture_root)?;
        let gpu = Gpu::new(Gpu::instance(), None).map_err(|e| e.to_string())?;
        for fixture in frozen {
            let p = fixture.profile;
            let internal = gpu.device.push_error_scope(wgpu::ErrorFilter::Internal);
            let memory = gpu.device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
            let validation = gpu.device.push_error_scope(wgpu::ErrorFilter::Validation);
            let mut renderer = SceneRenderer::new(&gpu, &scene(p), wgpu::TextureFormat::Rgba8Unorm)
                .map_err(|e| e.to_string());
            let v = pollster::block_on(validation.pop());
            let m = pollster::block_on(memory.pop());
            let i = pollster::block_on(internal.pop());
            if let Some(error) = v.or(m).or(i) {
                renderer = Err(error.to_string());
            }
            let mut renderer = renderer?;
            renderer
                .advance_camera(Duration::ZERO)
                .map_err(|e| e.to_string())?;
            capture(
                &gpu,
                &mut renderer,
                p,
                Step {
                    label: "anchor0",
                    capture_time: Duration::ZERO,
                    expected: &fixture.frames[0],
                    repeat: None,
                },
            )?;
            renderer
                .set_camera_sample(Some([0.75, 0.25]), p.output)
                .map_err(|e| e.to_string())?;
            renderer
                .advance_camera(Duration::from_secs(1))
                .map_err(|e| e.to_string())?;
            let held = capture(
                &gpu,
                &mut renderer,
                p,
                Step {
                    label: "held1",
                    capture_time: Duration::from_secs(1),
                    expected: &fixture.frames[1],
                    repeat: None,
                },
            )?;
            // Changing render time without advance must not move camera state.
            capture(
                &gpu,
                &mut renderer,
                p,
                Step {
                    label: "repeat1-capturetime2",
                    capture_time: Duration::from_secs(2),
                    expected: &fixture.frames[1],
                    repeat: Some(&held),
                },
            )?;
            renderer
                .advance_camera(Duration::from_secs(2))
                .map_err(|e| e.to_string())?;
            let two = capture(
                &gpu,
                &mut renderer,
                p,
                Step {
                    label: "held2",
                    capture_time: Duration::from_secs(2),
                    expected: &fixture.frames[2],
                    repeat: None,
                },
            )?;
            if two == held {
                return Err("explicit2s advance did not produce distinct image".into());
            }
            if p.name == PROFILES[0].name {
                renderer.reanchor_camera(Duration::from_secs(50));
                renderer
                    .set_camera_sample(None, p.output)
                    .map_err(|e| e.to_string())?;
                capture(
                    &gpu,
                    &mut renderer,
                    p,
                    Step {
                        label: "reanchor50",
                        capture_time: Duration::from_secs(50),
                        expected: &fixture.frames[2],
                        repeat: Some(&two),
                    },
                )?;
                renderer.reset_camera(Duration::from_secs(51));
                capture(
                    &gpu,
                    &mut renderer,
                    p,
                    Step {
                        label: "reset51",
                        capture_time: Duration::from_secs(51),
                        expected: &fixture.frames[0],
                        repeat: None,
                    },
                )?;
            }
        }
        Ok(())
    }
    #[test]
    #[ignore = "Vulkan GPU"]
    fn public_camera_history_masks_actual_rate_and_bloom_order() -> Result<(), String> {
        let dir = tempfile::TempDir::new().map_err(|e| e.to_string())?;
        freeze(dir.path())?;
        run(dir.path())
    }
}
