//! Independent first-party CPU reference and ignored production offscreen proof.
//! The reference uses f64, four explicit bilinear weights and per-pass RGBA8
//! encoding. It does not call any production sampling/kernel implementation.
use super::*;

#[derive(Clone)]
struct Image {
    extent: [u32; 2],
    rgba: Vec<u8>,
}
impl Image {
    fn solid(extent: [u32; 2], color: [u8; 4]) -> Self {
        Self {
            extent,
            rgba: color.repeat((extent[0] * extent[1]) as usize),
        }
    }
    fn sample(&self, uv: [f64; 2]) -> [f64; 4] {
        let p = std::array::from_fn::<_, 2, _>(|axis| {
            uv[axis].clamp(0.0, 1.0) * f64::from(self.extent[axis]) - 0.5
        });
        let base = p.map(|v| v.floor() as i64);
        let f = p.map(|v| v - v.floor());
        let mut result = [0.0; 4];
        for (dx, dy, weight) in [
            (0, 0, (1.0 - f[0]) * (1.0 - f[1])),
            (1, 0, f[0] * (1.0 - f[1])),
            (0, 1, (1.0 - f[0]) * f[1]),
            (1, 1, f[0] * f[1]),
        ] {
            let x = (base[0] + dx).clamp(0, i64::from(self.extent[0]) - 1) as usize;
            let y = (base[1] + dy).clamp(0, i64::from(self.extent[1]) - 1) as usize;
            for (channel, out) in result.iter_mut().enumerate() {
                *out += f64::from(self.rgba[(y * self.extent[0] as usize + x) * 4 + channel])
                    / 255.0
                    * weight;
            }
        }
        result
    }
}
fn encode(value: f64) -> u8 {
    (value.clamp(0.0, 1.0) * 255.0).round() as u8
}
fn image_from(extent: [u32; 2], mut sample: impl FnMut([f64; 2]) -> [f64; 4]) -> Image {
    let mut rgba = Vec::with_capacity((extent[0] * extent[1] * 4) as usize);
    for y in 0..extent[1] {
        for x in 0..extent[0] {
            rgba.extend(
                sample([
                    (f64::from(x) + 0.5) / f64::from(extent[0]),
                    (f64::from(y) + 0.5) / f64::from(extent[1]),
                ])
                .map(encode),
            );
        }
    }
    Image { extent, rgba }
}
fn extract_reference(scene: &Image, settings: BloomSettings) -> Image {
    let size = scene.extent.map(|side| (side / 4).max(1));
    image_from(size, |uv| {
        let mut color = [0.0; 3];
        for [x, y] in [[-1.0, -1.0], [1.0, 1.0], [-1.0, 1.0], [1.0, -1.0]] {
            let tap = scene.sample([
                uv[0] + x / f64::from(scene.extent[0]),
                uv[1] + y / f64::from(scene.extent[1]),
            ]);
            for c in 0..3 {
                color[c] += tap[c] * 0.25;
            }
        }
        let threshold =
            (color.into_iter().fold(0.0, f64::max) - f64::from(settings.threshold)).clamp(0.0, 1.0);
        color = color.map(|v| v * threshold);
        let gray = 0.2989 * color[0] + 0.5870 * color[1] + 0.1140 * color[2];
        [
            ((2.0 * color[0] - gray) * f64::from(settings.strength)).max(0.0),
            ((2.0 * color[1] - gray) * f64::from(settings.strength)).max(0.0),
            ((2.0 * color[2] - gray) * f64::from(settings.strength)).max(0.0),
            1.0,
        ]
    })
}
fn convolution_reference(input: &Image, output: [u32; 2], scene: [u32; 2], axis: usize) -> Image {
    let taps = blur_taps();
    image_from(output, |uv| {
        let mut color = [0.0; 4];
        for (index, weight) in taps.into_iter().enumerate() {
            let mut coordinate = uv;
            coordinate[axis] += (index as f64 - 6.0) * 8.0 / f64::from(scene[axis]);
            let texel = input.sample(coordinate);
            for c in 0..3 {
                color[c] += texel[c] * weight;
            }
        }
        color[3] = 1.0;
        color
    })
}
fn combine_reference(scene: &Image, glow: &Image) -> Image {
    image_from(scene.extent, |uv| {
        let source = scene.sample(uv);
        let glow = glow.sample(uv);
        [
            source[0] + glow[0],
            source[1] + glow[1],
            source[2] + glow[2],
            1.0,
        ]
    })
}
struct Reference {
    quarter: Image,
    horizontal: Image,
    vertical: Image,
    combined: Image,
}
fn reference(scene: &Image, settings: BloomSettings) -> Reference {
    let quarter = extract_reference(scene, settings);
    let eighth = scene.extent.map(|side| (side / 8).max(1));
    let horizontal = convolution_reference(&quarter, eighth, scene.extent, 0);
    let vertical = convolution_reference(&horizontal, eighth, scene.extent, 1);
    let combined = combine_reference(scene, &vertical);
    Reference {
        quarter,
        horizontal,
        vertical,
        combined,
    }
}
fn present_reference(combined: &Image, output: [u32; 2]) -> Image {
    let scale = (f64::from(output[0]) / f64::from(combined.extent[0]))
        .max(f64::from(output[1]) / f64::from(combined.extent[1]));
    let cover = std::array::from_fn::<_, 2, _>(|axis| {
        f64::from(combined.extent[axis]) * scale / f64::from(output[axis])
    });
    image_from(output, |uv| {
        combined.sample([
            0.5 + (uv[0] - 0.5) / cover[0],
            0.5 + (uv[1] - 0.5) / cover[1],
        ])
    })
}
fn max_difference(a: &Image, b: &Image) -> [u8; 4] {
    assert_eq!(a.extent, b.extent);
    assert_eq!(a.rgba.len(), b.rgba.len());
    let mut difference = [0; 4];
    for (i, (&a, &b)) in a.rgba.iter().zip(&b.rgba).enumerate() {
        difference[i % 4] = difference[i % 4].max(a.abs_diff(b));
    }
    difference
}
fn paint(image: &mut Image, x: std::ops::Range<u32>, y: std::ops::Range<u32>, color: [u8; 4]) {
    for y in y {
        for x in x.clone() {
            let start = ((y * image.extent[0] + x) * 4) as usize;
            image.rgba[start..start + 4].copy_from_slice(&color);
        }
    }
}
fn spatial_input(marker: bool) -> Image {
    let mut image = Image::solid([64, 48], [20, 12, 8, 255]);
    paint(&mut image, 12..36, 12..36, [230, 180, 90, 255]);
    if marker {
        // The additive offscreen::marker() adds [180, 120, 40] to the [20, 12, 8] background.
        paint(&mut image, 40..56, 24..40, [200, 132, 48, 255]);
    }
    image
}
fn spatial_settings() -> BloomSettings {
    BloomSettings {
        strength: 2.0,
        threshold: 0.5,
    }
}

#[test]
fn shader_blur_weights_are_the_rounded_gaussian_kernel() {
    const OPEN: &str = "array<f32, 13>(";
    let source = include_str!("bloom.wgsl");
    let start = source
        .find(OPEN)
        .expect("bloom.wgsl declares the blur weights")
        + OPEN.len();
    let end = start
        + source[start..]
            .find(')')
            .expect("weights literal is closed");
    let literal: Vec<f64> = source[start..end]
        .split(',')
        .map(|weight| weight.trim().parse().expect("numeric weight"))
        .collect();
    let taps = blur_taps();
    assert_eq!(literal, taps);
    assert!((taps.iter().sum::<f64>() - 0.999998).abs() < 1e-12);
    assert!(
        taps.iter()
            .take(6)
            .zip(taps.iter().rev())
            .all(|(a, b)| a == b)
    );
}

#[test]
fn literal_max_channel_saturation_alpha_and_actual_strength_five() {
    let input = Image::solid([16, 8], [153, 102, 51, 37]);
    // These byte literals are independently evaluated, not read from WGSL or
    // computed by another compiler branch. Luminance cutoff would miss them.
    for (strength, threshold, expected) in [
        (1.0, 0.5, [172, 111, 51, 255]),
        (1.0, 0.6, [153, 102, 51, 255]),
        (1.0, 0.7, [153, 102, 51, 255]),
        (0.0, 0.5, [153, 102, 51, 255]),
        (5.0, 0.5, [250, 148, 51, 255]),
        (2.0, 0.5, [192, 121, 51, 255]),
    ] {
        let result = reference(
            &input,
            BloomSettings {
                strength,
                threshold,
            },
        );
        assert!(
            result
                .combined
                .rgba
                .as_chunks::<4>()
                .0
                .iter()
                .all(|pixel| *pixel == expected)
        );
        if strength == 1.0 && threshold == 0.5 {
            assert!(
                result
                    .quarter
                    .rgba
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .all(|pixel| *pixel == [19, 9, 0, 255])
            );
            assert!(
                result
                    .vertical
                    .rgba
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .all(|pixel| *pixel == [19, 9, 0, 255])
            );
        }
    }
}

#[test]
fn independent_spatial_controls_detect_bypass_gain_skipped_repeated_and_missing_marker() {
    let input = spatial_input(true);
    let settings = spatial_settings();
    let expected = reference(&input, settings);
    let bypass = max_difference(&expected.combined, &input);
    let gain = reference(
        &input,
        BloomSettings {
            strength: settings.strength * 2.0,
            ..settings
        },
    );
    let skip_x =
        convolution_reference(&expected.quarter, expected.vertical.extent, input.extent, 1);
    let repeated = convolution_reference(
        &expected.vertical,
        expected.vertical.extent,
        input.extent,
        1,
    );
    let no_marker = reference(&spatial_input(false), settings);
    // Keep the marker's original pixels while intentionally omitting its bloom
    // contribution, so this negative detects GLOBAL postprocess placement.
    let missing_marker = combine_reference(&input, &no_marker.vertical);
    for difference in [
        bypass,
        max_difference(&expected.combined, &gain.combined),
        max_difference(&expected.combined, &combine_reference(&input, &skip_x)),
        max_difference(&expected.combined, &combine_reference(&input, &repeated)),
        max_difference(&expected.combined, &missing_marker),
    ] {
        assert!(
            difference[..3].iter().any(|&value| value >= 8),
            "non-vacuous frozen negative: {difference:?}"
        );
    }
    assert!(
        expected
            .combined
            .rgba
            .as_chunks::<4>()
            .0
            .iter()
            .all(|pixel| pixel[3] == 255)
    );
    // The output reference samples the already quantized full-scene combine.
    let resized = present_reference(&expected.combined, [40, 32]);
    assert_eq!(resized.rgba.len(), 40 * 32 * 4);
}

#[test]
fn independent_crop_control_detects_cover_applied_before_bloom_and_again_after() {
    let source = spatial_input(true);
    let settings = spatial_settings();
    let expected = present_reference(&reference(&source, settings).combined, [40, 32]);
    let prematurely_cropped = image_from(source.extent, |uv| {
        source.sample([0.5 + (uv[0] - 0.5) / (16.0 / 15.0), uv[1]])
    });
    let wrong = present_reference(
        &reference(&prematurely_cropped, settings).combined,
        [40, 32],
    );
    let difference = max_difference(&expected, &wrong);
    assert!(
        difference[..3].iter().any(|&value| value >= 8),
        "double cover must be observable: {difference:?}"
    );
}

#[test]
fn tiny_odd_finite_bounds_and_exact_resource_accounting() {
    let settings = spatial_settings();
    assert_eq!(
        extents([1, 3], settings).unwrap(),
        Extents {
            scene: [1, 3],
            quarter: [1, 1],
            eighth: [1, 1]
        }
    );
    assert_eq!(
        extents([19, 27], settings).unwrap(),
        Extents {
            scene: [19, 27],
            quarter: [4, 6],
            eighth: [2, 3]
        }
    );
    assert_eq!(Bloom::reservation([16, 8], settings, false).unwrap(), 1104);
    assert_eq!(Bloom::reservation([16, 8], settings, true).unwrap(), 592);
    for scene in [[0, 1], [1, 0], [8193, 1], [8192, 8192]] {
        assert!(Bloom::reservation(scene, settings, false).is_err());
    }
    for strength in [f32::NAN, f32::INFINITY, -0.1, 64.1] {
        assert!(
            Bloom::reservation(
                [16, 8],
                BloomSettings {
                    strength,
                    ..settings
                },
                false,
            )
            .is_err()
        );
    }
    for threshold in [f32::NAN, f32::INFINITY, -0.1, 1.1] {
        assert!(
            Bloom::reservation(
                [16, 8],
                BloomSettings {
                    threshold,
                    ..settings
                },
                false,
            )
            .is_err()
        );
    }
    assert!(
        Bloom::reservation(
            [1, 1],
            BloomSettings {
                strength: 64.0,
                threshold: 1.0
            },
            false,
        )
        .is_ok()
    );
}

#[test]
fn scoped_failure_returns_error_and_drops_earlier_resources_without_unwind() {
    struct Owned<'a>(&'a std::cell::Cell<bool>);
    impl Drop for Owned<'_> {
        fn drop(&mut self) {
            self.0.set(true);
        }
    }
    let dropped = std::cell::Cell::new(false);
    let result = finish_scopes(
        Ok(Owned(&dropped)),
        Some("injected target allocation failure".into()),
    );
    assert!(result.is_err());
    assert!(dropped.get());
}

#[cfg(target_os = "linux")]
mod offscreen {
    use super::*;
    use std::fs::{DirBuilder, OpenOptions};
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};
    use wlr_content::{
        BlendMode, DecodedImage, ParticleEmitterShape, ParticlePlacement, ParticleSystem, Scene,
        SceneImage,
    };

    struct Case {
        name: &'static str,
        scene: Scene,
        source: Image,
        stages: Option<Reference>,
        expected: Image,
        max_lsb: u8,
    }
    fn layer(extent: [u32; 2], color: [u8; 4], origin: [f32; 3], size: [f32; 2]) -> SceneImage {
        SceneImage {
            initially_visible: true,
            parallax_depth: [0.; 2],
            perspective: false,
            source: wlr_content::ImageSource::Texture(DecodedImage {
                width: extent[0],
                height: extent[1],
                rgba: color.repeat((extent[0] * extent[1]) as usize),
            }),
            origin,
            size,
            scale: [1.0; 3],
            angles: [0.0; 3],
            color: [1.0; 4],
            blend_mode: BlendMode::Opaque,
            color_blend_mode: None,
            effects: Vec::new(),
            puppet: None,
            mesh: None,
        }
    }
    fn scene(extent: [u32; 2], color: [u8; 4], settings: Option<BloomSettings>) -> Scene {
        Scene {
            draw_order: None,
            parallax: None,
            shake: None,
            width: extent[0],
            height: extent[1],
            clear_color: [0.0; 4],
            images: vec![layer(
                extent,
                color,
                [extent[0] as f32 / 2.0, extent[1] as f32 / 2.0, 0.0],
                extent.map(|n| n as f32),
            )],
            particles: Vec::new(),
            particle_atlases: Vec::new(),
            sounds: Vec::new(),
            property_animations: Vec::new(),
            property_modules: Vec::new(),
            bloom: settings,
        }
    }
    fn marker() -> ParticleSystem {
        ParticleSystem {
            blend: wlr_content::ParticleBlend::Additive,
            refraction: None,
            trail: None,
            rope: None,
            orientation: wlr_content::ParticleOrientation::Screen,
            angular_motion: None,
            perspective: false,
            rotation_min: [0.0; 3],
            rotation_max: [0.0; 3],
            texture: wlr_content::ParticleTexture::Static(DecodedImage {
                width: 1,
                height: 1,
                rgba: vec![180, 120, 40, 255],
            }),
            placement: ParticlePlacement {
                worldspace: false,
                parallax_depth: [0.; 2],
                model: [
                    [1.0, 0.0, 0.0, 0.0],
                    [0.0, 1.0, 0.0, 0.0],
                    [0.0, 0.0, 1.0, 0.0],
                    // Like the scene loader, use centered raster coordinates with +Y down.
                    // (16, 8) places the marker at (48, 32), covering 40..56 by 24..40 in spatial_input.
                    [16.0, 8.0, 0.0, 1.0],
                ],
            },
            perspective_fov: 50.0f32.to_radians(),
            near_z: 0.1,
            far_z: 10000.0,
            max_count: 4,
            rate: 1.0,
            emission_burst: None,
            audio_emission: None,
            event_children: Vec::new(),
            sequence_multiplier: 1.0,
            frame_blend: true,
            random_frame: false,
            start_time: 0.0,
            speed: 1.0,
            size_multiplier: 1.0,
            color_multiplier: [1.0; 3],
            emitter_origin: [0.0; 3],
            emitter_shape: ParticleEmitterShape::Sphere { distance: [0.0; 2] },
            emitter_speed: [0.; 2],
            control_points: Default::default(),
            sequence: None,
            alpha: None,
            alpha_oscillation: None,
            alpha_change: None,
            alpha_composition: wlr_content::ParticleAlphaComposition::FadeThenOscillation,
            size_oscillation: None,
            color_change: None,
            turbulence: None,
            turbulent_velocity: None,
            alpha_multiplier: 1.0,
            directions: [1.0; 3],
            sign: [0.0; 3],
            lifetime: [2.0; 2],
            lifetime_exponent: 1.0,
            // Renderer stores radius, so authored32 gives a16x16 sprite.
            size: [32.0; 2],
            size_exponent: 1.0,
            size_changes: Vec::new(),
            velocity_min: [0.0; 3],
            velocity_max: [0.0; 3],
            color_min: [1.0; 3],
            color_max: [1.0; 3],
            gravity: [0.0; 3],
            linear_drag: 0.,
            oscillation_frequency: [0.0; 2],
            oscillation_phase: [0.0; 2],
            oscillation_scale: [0.0; 2],
            oscillation_mask: [0.0; 3],
            fade_in: 0.0,
            fade_out: 1.0,
        }
    }
    fn spatial_scene() -> Scene {
        let mut scene = scene([64, 48], [20, 12, 8, 255], Some(spatial_settings()));
        scene.images.push(layer(
            [1, 1],
            [230, 180, 90, 255],
            [24.0, 24.0, 0.0],
            [24.0, 24.0],
        ));
        scene.particles.push(marker());
        scene
    }
    fn cases() -> Vec<Case> {
        let mut result = Vec::new();
        for (name, strength, threshold, expected) in [
            ("literal-max-channel", 1.0, 0.5, [172, 111, 51, 255]),
            ("literal-at-threshold", 1.0, 0.6, [153, 102, 51, 255]),
            ("literal-above-threshold", 1.0, 0.7, [153, 102, 51, 255]),
            ("literal-strength-zero", 0.0, 0.5, [153, 102, 51, 255]),
            (
                "literal-actual-strength-five",
                5.0,
                0.5,
                [250, 148, 51, 255],
            ),
        ] {
            let settings = BloomSettings {
                strength,
                threshold,
            };
            let source = Image::solid([16, 8], [153, 102, 51, 37]);
            result.push(Case {
                name,
                scene: scene([16, 8], [153, 102, 51, 37], Some(settings)),
                stages: Some(reference(&source, settings)),
                source,
                expected: Image::solid([16, 8], expected),
                max_lsb: 0,
            });
        }
        let source = Image::solid([16, 8], [153, 102, 51, 37]);
        // Deliberate expected-data copy: disabled path has no bloom intermediates
        // and must preserve the original nonopaque alpha, unlike enabled bloom.
        result.push(Case {
            name: "disabled",
            scene: scene([16, 8], [153, 102, 51, 37], None),
            expected: source.clone(),
            source,
            stages: None,
            max_lsb: 0,
        });
        for (name, output) in [
            ("global-two-layers-particle", [64, 48]),
            ("combine-before-cover-resize", [40, 32]),
        ] {
            let source = spatial_input(true);
            let stages = reference(&source, spatial_settings());
            let expected = present_reference(&stages.combined, output);
            result.push(Case {
                name,
                scene: spatial_scene(),
                source,
                stages: Some(stages),
                expected,
                max_lsb: 2,
            });
        }
        result
    }
    fn write(path: &Path, bytes: &[u8]) -> Result<(), String> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .map_err(|error| format!("{}: {error}", path.display()))?;
        file.write_all(bytes)
            .and_then(|()| file.sync_all())
            .map_err(|error| error.to_string())
    }
    fn directory(path: &Path) -> Result<(), String> {
        DirBuilder::new()
            .mode(0o700)
            .create(path)
            .map_err(|error| format!("{}: {error}", path.display()))
    }
    fn compare(actual: &[u8], expected: &Image) -> Result<[u8; 4], String> {
        if actual.len() != expected.rgba.len() {
            return Err("capture extent mismatch".into());
        }
        let mut maximum = [0; 4];
        for (i, (&a, &b)) in actual.iter().zip(&expected.rgba).enumerate() {
            maximum[i % 4] = maximum[i % 4].max(a.abs_diff(b));
        }
        Ok(maximum)
    }
    fn read(gpu: &Gpu, target: &Target, extent: [u32; 2]) -> Result<Vec<u8>, String> {
        // Only transient wgpu handle references are cloned to adapt the existing
        // readback helper. No texture storage or pixel buffer is duplicated here.
        crate::readback(
            gpu,
            &crate::ImageTarget {
                texture: target._texture.clone(),
                view: target.view.clone(),
                // This readback-only handle adapter submits no source upload.
                source_uploads: crate::SourceUploadCounter::default(),
            },
            extent,
        )
        .map_err(|error| error.to_string())
    }
    fn freeze(root: &Path, cases: &[Case]) -> Result<(), String> {
        for case in cases {
            let path = root.join(case.name);
            directory(&path)?;
            write(&path.join("source.rgba"), &case.source.rgba)?;
            write(&path.join("expected-final.rgba"), &case.expected.rgba)?;
            write(&path.join("admission.txt"),format!(
                "scene={:?}\noutput={:?}\nsettings={:?}\nmax_lsb_all_rgba={}\nfinal_alpha={}\nCPU_reference=f64 independent bilinear + exact13literal weights + eachpassUNORM\n",
                case.source.extent,case.expected.extent,case.scene.bloom,case.max_lsb,
                if case.scene.bloom.is_some(){255}else{37}).as_bytes())?;
            if let Some(stages) = &case.stages {
                for (name, image) in [
                    ("quarter", &stages.quarter),
                    ("horizontal", &stages.horizontal),
                    ("vertical", &stages.vertical),
                    ("combined", &stages.combined),
                ] {
                    write(&path.join(format!("expected-{name}.rgba")), &image.rgba)?;
                }
            }
        }
        // Fix independent wrong-formula sensitivity BEFORE device creation.
        let source = spatial_input(true);
        let settings = spatial_settings();
        let original = reference(&source, settings);
        let gain = reference(
            &source,
            BloomSettings {
                strength: settings.strength * 2.0,
                ..settings
            },
        );
        let skipped = convolution_reference(
            &original.quarter,
            original.vertical.extent,
            source.extent,
            1,
        );
        let repeated = convolution_reference(
            &original.vertical,
            original.vertical.extent,
            source.extent,
            1,
        );
        let missing_marker = reference(&spatial_input(false), settings);
        for (name, wrong) in [
            ("bypass", source.clone()),
            ("gain2", gain.combined),
            ("skipped-blurX", combine_reference(&source, &skipped)),
            ("repeated-blurY", combine_reference(&source, &repeated)),
            (
                "missing-particle-bloom",
                combine_reference(&source, &missing_marker.vertical),
            ),
        ] {
            let difference = max_difference(&original.combined, &wrong);
            write(&root.join(format!("wrong-{name}.rgba")), &wrong.rgba)?;
            write(
                &root.join(format!("negative-{name}.txt")),
                format!("max_rgba={difference:?}\nrequired_rgb_separation=8\n").as_bytes(),
            )?;
            if difference[..3].iter().all(|&value| value < 8) {
                return Err(format!("vacuous pre-GPU negative: {name}"));
            }
        }
        Ok(())
    }
    fn capture_case(root: &Path, gpu: &Gpu, case: &Case) -> Result<(), String> {
        let path = root.join(case.name);
        let internal = gpu.device.push_error_scope(wgpu::ErrorFilter::Internal);
        let memory = gpu.device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
        let validation = gpu.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let mut final_pixels = Vec::new();
        let mut stages = Vec::new();
        let mut disabled_resources = false;
        let result = (|| {
            let mut renderer = crate::SceneRenderer::new(gpu, &case.scene, FORMAT)
                .map_err(|error| error.to_string())?;
            disabled_resources = renderer.bloom.is_none();
            final_pixels = renderer
                .capture(gpu, case.expected.extent, Duration::from_millis(1250), 0)
                .map_err(|error| error.to_string())?;
            if let Some(bloom) = &renderer.bloom {
                for (name, target, extent) in [
                    ("scene", &bloom.scene, case.source.extent),
                    (
                        "quarter",
                        &bloom.quarter,
                        case.stages
                            .as_ref()
                            .ok_or("missing expected stages")?
                            .quarter
                            .extent,
                    ),
                    (
                        "horizontal",
                        &bloom.eighth,
                        case.stages
                            .as_ref()
                            .ok_or("missing expected stages")?
                            .horizontal
                            .extent,
                    ),
                    (
                        "vertical",
                        &bloom.blurred,
                        case.stages
                            .as_ref()
                            .ok_or("missing expected stages")?
                            .vertical
                            .extent,
                    ),
                    ("combined", &bloom.combined, case.source.extent),
                ] {
                    stages.push((name, read(gpu, target, extent)?));
                }
            }
            Ok::<_, String>(())
        })();
        let v = pollster::block_on(validation.pop());
        let m = pollster::block_on(memory.pop());
        let i = pollster::block_on(internal.pop());
        let error = result
            .err()
            .or_else(|| v.or(m).or(i).map(|error| error.to_string()));
        write(&path.join("actual-final.rgba"), &final_pixels)?;
        for (name, bytes) in &stages {
            write(&path.join(format!("actual-{name}.rgba")), bytes)?;
        }
        let final_diff = compare(&final_pixels, &case.expected);
        let mut metrics = format!(
            "driver_error={error:?}\nfinal_max={final_diff:?}\ndisabled_resources={disabled_resources}\n"
        );
        let mut failed = error.is_some() || disabled_resources != case.scene.bloom.is_none();
        for (name, bytes) in &stages {
            let expected = match *name {
                "scene" => &case.source,
                "quarter" => &case.stages.as_ref().ok_or("missing stages")?.quarter,
                "horizontal" => &case.stages.as_ref().ok_or("missing stages")?.horizontal,
                "vertical" => &case.stages.as_ref().ok_or("missing stages")?.vertical,
                _ => &case.stages.as_ref().ok_or("missing stages")?.combined,
            };
            let difference = compare(bytes, expected);
            metrics.push_str(&format!("{name}_max={difference:?}\n"));
            failed |= !difference
                .as_ref()
                .is_ok_and(|d| d.iter().all(|&value| value <= case.max_lsb));
        }
        failed |= !final_diff
            .as_ref()
            .is_ok_and(|d| d.iter().all(|&value| value <= case.max_lsb));
        let alpha = if case.scene.bloom.is_some() { 255 } else { 37 };
        failed |= final_pixels
            .as_chunks::<4>()
            .0
            .iter()
            .any(|pixel| pixel[3] != alpha);
        write(&path.join("metrics.txt"), metrics.as_bytes())?;
        if failed {
            Err(format!(
                "{}: driver or frozen pixel admission failure",
                case.name
            ))
        } else {
            Ok(())
        }
    }
    fn run(root: &Path) -> Result<(), String> {
        let cases = cases();
        freeze(root, &cases)?;
        write(&root.join("contract.txt"),b"All expected bytes and wrong-formula sensitivity freeze before GPU.\nLiteral0LSB; spatial/crop2LSB allRGBA; enabledfinalalpha255; disabledalpha37.\nOne final cover after scene-sizedRGBA8combine.\nRoot appointment and external fresh ELF/timeout/RSS guard required.\n")?;
        let gpu = Gpu::new(Gpu::instance(), None).map_err(|error| error.to_string())?;
        write(
            &root.join("adapter.txt"),
            format!("{:?}\n", gpu.adapter.get_info()).as_bytes(),
        )?;
        let deadline = Instant::now() + Duration::from_secs(90);
        for case in &cases {
            if Instant::now() >= deadline {
                return Err("90s between-case guard (not driver interrupt)".into());
            }
            capture_case(root, &gpu, case)?;
        }
        Ok(())
    }
    #[test]
    #[ignore = "requires Root GPU appointment, fresh test ELF and external timeout/RSS guard"]
    fn global_bloom_literals_spatial_particle_and_single_cover() -> Result<(), String> {
        let root = std::env::var_os("WLR_BLOOM_EVIDENCE")
            .map(PathBuf::from)
            .ok_or("WLR_BLOOM_EVIDENCE required; no skip-success")?;
        if !root.is_absolute() {
            return Err("absolute fresh evidence path required".into());
        }
        directory(&root)?;
        let result = run(&root);
        write(&root.join("result.txt"), format!("{result:?}\n").as_bytes())?;
        result
    }
}
