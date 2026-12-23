//! Independent exact-pixel oracle: uploaded rows and channels must survive the GPU.
use std::time::Duration;
use wlr_content::{BlendMode, DecodedImage, Scene, SceneImage};

#[path = "offscreen/color_blending.rs"]
mod color_blending;

#[test]
#[ignore = "requires a Vulkan GPU; run explicitly as the image gate"]
fn asymmetric_rgba_pixels_survive_gpu() {
    let expected = vec![
        255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 17, 31, 57, 255, 255, 255, 0, 255, 255, 0,
        255, 255, 0, 255, 255, 255, 2, 128, 254, 255,
    ];
    let scene = Scene {
        draw_order: None,
        parallax: None,
        camera_zoom: wlr_content::CameraZoom::ONE,
        shake: None,
        width: 4,
        height: 2,
        clear_color: [0.; 4],
        images: vec![SceneImage {
            pivot: [0.; 2],
            initially_visible: true,
            parallax_depth: [0.; 2],
            perspective: false,
            source: wlr_content::ImageSource::Texture(DecodedImage {
                width: 4,
                height: 2,
                rgba: expected.clone(),
            }),
            origin: [2., 1., 0.],
            size: [4., 2.],
            scale: [1.; 3],
            angles: [0.; 3],
            color: [1.; 4],
            blend_mode: BlendMode::Opaque,
            color_blend_mode: None,
            effects: vec![],
            puppet: None,
            mesh: None,
        }],
        particles: vec![],
        particle_atlases: Vec::new(),
        sounds: vec![],
        property_animations: Vec::new(),
        property_modules: Vec::new(),
        bloom: None,
    };
    let gpu = wlr_render::Gpu::new(wlr_render::Gpu::instance(), None)
        .expect("Vulkan hardware required for explicit image gate");
    let mut renderer =
        wlr_render::SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm)
            .expect("valid oracle scene");
    let actual = renderer
        .capture(&gpu, [4, 2], Duration::ZERO, 0)
        .expect("GPU readback");
    assert_eq!(
        actual, expected,
        "orientation, channels and exact native-size sampling"
    );
}

#[test]
#[ignore = "requires a Vulkan GPU; run explicitly as the image gate"]
fn typed_tint_commits_preserve_rgb_across_epoch_changes() {
    use wlr_content::{ImageEffect, PropertyIdentity, PropertyModule, Tint, Vec3Target};
    let module = PropertyModule::tint_color(
        PropertyIdentity {
            object_index: 0,
            effect_index: 0,
            pass_index: 0,
        },
        Vec3Target::TintColor {
            image: 0,
            effect: 0,
        },
        "export function update(value) { return value; }".into(),
        [1.0, 0.0, 0.0],
    )
    .unwrap();
    let slot = module.slot;
    let mut scene = Scene {
        draw_order: None,
        parallax: None,
        camera_zoom: wlr_content::CameraZoom::ONE,
        shake: None,
        width: 1,
        height: 1,
        clear_color: [0.; 4],
        images: vec![SceneImage {
            pivot: [0.; 2],
            initially_visible: true,
            parallax_depth: [0.; 2],
            perspective: false,
            source: wlr_content::ImageSource::Texture(DecodedImage {
                width: 1,
                height: 1,
                rgba: vec![255; 4],
            }),
            origin: [0.5, 0.5, 0.],
            size: [1., 1.],
            scale: [1.; 3],
            angles: [0.; 3],
            color: [1.; 4],
            blend_mode: BlendMode::Opaque,
            color_blend_mode: None,
            effects: vec![ImageEffect::Tint(Tint {
                mask: None,
                alpha: 1.,
                color: [1.0, 0.0, 0.0],
                slot: Some(slot),
                enabled: true,
                blend_mode: 0,
            })],
            puppet: None,
            mesh: None,
        }],
        particles: vec![],
        particle_atlases: Vec::new(),
        sounds: vec![],
        property_animations: Vec::new(),
        property_modules: vec![module],
        bloom: None,
    };
    let gpu =
        wlr_render::Gpu::new(wlr_render::Gpu::instance(), None).expect("Vulkan hardware required");
    let mut renderer =
        wlr_render::SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm)
            .expect("valid tint scene");
    // These are explicit host commits, not a JavaScript or clock oracle.
    for (epoch, rgb, expected) in [
        (0, [1.0, 0.0, 0.0], [255, 0, 0, 255]),
        (2500, [0.5, 1.0, 0.0], [128, 255, 0, 255]),
        (5000, [0.0, 1.0, 1.0], [0, 255, 255, 255]),
        (7500, [0.5, 0.0, 1.0], [128, 0, 255, 255]),
    ] {
        renderer.set_vec3(slot, rgb).expect("typed host commit");
        assert!(renderer.set_vec3(slot, [f32::NAN, 0.0, 0.0]).is_err());
        let actual = renderer
            .capture(&gpu, [1, 1], Duration::ZERO, epoch)
            .expect("GPU tint readback");
        let later = renderer
            .capture(&gpu, [1, 1], Duration::ZERO, epoch + 10001)
            .expect("unchanged committed tint");
        assert_eq!(
            actual, later,
            "renderer must not derive tint from wall clock"
        );
        for (actual, expected) in actual.into_iter().zip(expected) {
            assert!(
                u8::abs_diff(actual, expected) <= 1,
                "epoch {epoch}: {actual} != {expected}"
            );
        }
    }
    // Disabled slots are known and accept commits without creating a tint pass.
    let ImageEffect::Tint(tint) = &mut scene.images[0].effects[0] else {
        unreachable!()
    };
    tint.enabled = false;
    let mut disabled =
        wlr_render::SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    disabled.set_vec3(slot, [0.0; 3]).unwrap();
    assert_eq!(
        disabled.capture(&gpu, [1, 1], Duration::ZERO, 0).unwrap(),
        vec![255; 4]
    );
    scene.images[0].effects.clear();
    scene.property_modules.clear();
    let mut without_slot =
        wlr_render::SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    assert!(without_slot.set_vec3(slot, [0.0; 3]).is_err());
    assert_eq!(
        without_slot
            .capture(&gpu, [1, 1], Duration::ZERO, 0)
            .unwrap(),
        vec![255; 4]
    );
}

#[test]
#[ignore = "requires a Vulkan GPU; verifies final scene fill on compositor resize"]
fn fill_crops_center_and_preserves_square_shape_in_both_aspects() {
    // A white 2x2 square in an 8x4 black scene, with a blue stripe at its far right.
    // Fill must crop the stripe in portrait output and keep the square physically square.
    let mut pixels = vec![0; 8 * 4 * 4];
    for y in 0..4 {
        for x in 0..8 {
            let p = &mut pixels[(y * 8 + x) * 4..(y * 8 + x) * 4 + 4];
            p[3] = 255;
            if (3..5).contains(&x) && (1..3).contains(&y) {
                p[..3].fill(255);
            }
            if x == 7 {
                p[2] = 255;
            }
        }
    }
    let scene = Scene {
        draw_order: None,
        parallax: None,
        camera_zoom: wlr_content::CameraZoom::ONE,
        shake: None,
        width: 8,
        height: 4,
        clear_color: [0., 0., 0., 1.],
        particles: vec![],
        particle_atlases: Vec::new(),
        sounds: vec![],
        property_animations: Vec::new(),
        property_modules: Vec::new(),
        bloom: None,
        images: vec![SceneImage {
            pivot: [0.; 2],
            initially_visible: true,
            parallax_depth: [0.; 2],
            perspective: false,
            source: wlr_content::ImageSource::Texture(DecodedImage {
                width: 8,
                height: 4,
                rgba: pixels,
            }),
            origin: [4., 2., 0.],
            size: [8., 4.],
            scale: [1.; 3],
            angles: [0.; 3],
            color: [1.; 4],
            blend_mode: BlendMode::Opaque,
            color_blend_mode: None,
            effects: vec![],
            puppet: None,
            mesh: None,
        }],
    };
    let gpu = wlr_render::Gpu::new(wlr_render::Gpu::instance(), None).expect("explicit GPU gate");
    let mut renderer =
        wlr_render::SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm)
            .expect("fill fixture");
    for size in [[4, 8], [16, 4]] {
        let rgba = renderer
            .capture(&gpu, size, Duration::ZERO, 0)
            .expect("fill capture");
        let mut white = Vec::new();
        let mut pure_blue = 0;
        for (index, pixel) in rgba.as_chunks::<4>().0.iter().enumerate() {
            if pixel[0] > 128 && pixel[1] > 128 && pixel[2] > 128 {
                white.push((index as u32 % size[0], index as u32 / size[0]));
            }
            if pixel[2] > 128 && pixel[0] < 10 {
                pure_blue += 1;
            }
        }
        let min_x = white
            .iter()
            .map(|p| p.0)
            .min()
            .expect("visible white square");
        let max_x = white
            .iter()
            .map(|p| p.0)
            .max()
            .expect("visible white square");
        let min_y = white
            .iter()
            .map(|p| p.1)
            .min()
            .expect("visible white square");
        let max_y = white
            .iter()
            .map(|p| p.1)
            .max()
            .expect("visible white square");
        assert_eq!(
            max_x - min_x,
            max_y - min_y,
            "white square distorted for {size:?}"
        );
        if size == [4, 8] {
            assert_eq!(pure_blue, 0, "portrait fill must crop the far right stripe");
        } else {
            assert!(pure_blue > 0, "landscape fill retains right edge");
        }
    }
}

#[test]
#[ignore = "requires Vulkan; independent nonwhite tint alpha blend oracle"]
fn tint_normal_blend_respects_nonwhite_source_and_opacity() {
    use wlr_content::{ImageEffect, Tint};
    let gpu =
        wlr_render::Gpu::new(wlr_render::Gpu::instance(), None).expect("explicit Vulkan gate");
    // Normal blend is a convex combination: source*(1-alpha)+red*alpha.
    // These constants are evaluated in byte space, independently of the shader.
    for (alpha, expected) in [
        (0., [64, 128, 192, 255]),
        (0.25, [112, 96, 144, 255]),
        (1., [255, 0, 0, 255]),
    ] {
        let scene = single_image_scene(
            1,
            1,
            vec![64, 128, 192, 255],
            vec![ImageEffect::Tint(Tint {
                mask: None,
                alpha,
                color: [1., 0., 0.],
                slot: None,
                enabled: true,
                blend_mode: 0,
            })],
        );
        let mut renderer =
            wlr_render::SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm)
                .expect("tint alpha fixture");
        let actual = renderer
            .capture(&gpu, [1, 1], Duration::ZERO, 0)
            .expect("tint readback");
        assert_eq!(actual.len(), 4);
        for (actual, expected) in actual.into_iter().zip(expected) {
            assert!(
                u8::abs_diff(actual, expected) <= 1,
                "alpha {alpha}: {actual} != {expected}"
            );
        }
    }
}

#[test]
#[ignore = "requires Vulkan; independent five-pass godrays composition oracle"]
fn constant_color_godrays_runs_threshold_cast_blur_and_screen_combine() {
    use wlr_content::{Godrays, ImageEffect};
    let gpu =
        wlr_render::Gpu::new(wlr_render::Gpu::instance(), None).expect("explicit Vulkan gate");
    // Input is constant opaque (64,128,192), noise mixing disabled.
    // With 30 or 50 samples, sum(i/(N-1))=N/2; intensity .5 gives
    // cast gain .75. Colored rays (.5,.25,1) therefore become (24,24,144),
    // alpha191 after UNORM storage. Gaussian kernels preserve constants.
    // Screen+opacity is B+(255-B)*R*191/255^2 => rounded (77,137,219).
    // Above luminance .549647 the threshold rejects every ray, leaving base.
    for samples in [30, 50] {
        for (threshold, expected) in [(0.1, [77, 137, 219, 255]), (0.7, [64, 128, 192, 255])] {
            let effect = ImageEffect::Godrays(Godrays {
                mask: None,
                direction: None,
                noise: DecodedImage {
                    width: 1,
                    height: 1,
                    rgba: vec![0, 0, 0, 255],
                }
                .into(),
                noise_amount: 0.,
                noise_scale: 1.,
                noise_smoothness: 0.1,
                noise_speed: 0.,
                threshold,
                center: [0.8, 1.2],
                color: [0.5, 0.25, 1.],
                intensity: 0.5,
                length: 0.7,
                blur_scale: [0.68; 2],
                samples,
                kernel: 0,
                blend_mode: 7,
            });
            let scene = single_image_scene(8, 8, [64, 128, 192, 255].repeat(64), vec![effect]);
            let mut renderer =
                wlr_render::SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm)
                    .expect("godrays constant fixture");
            let actual = renderer
                .capture(&gpu, [8, 8], Duration::from_secs(1), 0)
                .expect("five-pass readback");
            assert_eq!(actual.len(), 8 * 8 * 4);
            for (pixel_index, pixel) in actual.as_chunks::<4>().0.iter().enumerate() {
                for (actual, expected) in pixel.iter().zip(expected) {
                    assert!(
                        u8::abs_diff(*actual, expected) <= 1,
                        "samples {samples}, threshold {threshold}, pixel {pixel_index}: {pixel:?} != {expected}"
                    );
                }
            }
        }
    }
}

fn single_image_scene(
    width: u32,
    height: u32,
    rgba: Vec<u8>,
    effects: Vec<wlr_content::ImageEffect>,
) -> Scene {
    Scene {
        draw_order: None,
        parallax: None,
        camera_zoom: wlr_content::CameraZoom::ONE,
        shake: None,
        width,
        height,
        clear_color: [0., 0., 0., 1.],
        particles: vec![],
        particle_atlases: Vec::new(),
        sounds: vec![],
        property_animations: Vec::new(),
        property_modules: Vec::new(),
        bloom: None,
        images: vec![SceneImage {
            pivot: [0.; 2],
            initially_visible: true,
            parallax_depth: [0.; 2],
            perspective: false,
            source: wlr_content::ImageSource::Texture(DecodedImage {
                width,
                height,
                rgba,
            }),
            origin: [width as f32 / 2., height as f32 / 2., 0.],
            size: [width as f32, height as f32],
            scale: [1.; 3],
            angles: [0.; 3],
            color: [1.; 4],
            blend_mode: BlendMode::Opaque,
            color_blend_mode: None,
            effects,
            puppet: None,
            mesh: None,
        }],
    }
}

#[test]
#[ignore = "requires Vulkan; repository-owned files through production loader and renderer"]
fn synthetic_files_parse_and_render_exact_asymmetric_pixels() {
    use std::{
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
    };
    static NEXT: AtomicU64 = AtomicU64::new(0);
    struct Fixture(PathBuf);
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let fixture = Fixture(std::env::temp_dir().join(format!(
        "wlr-render-files-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )));
    std::fs::create_dir(&fixture.0).expect("unique fixture directory");
    for directory in ["models", "materials", "shaders"] {
        std::fs::create_dir(fixture.0.join(directory)).expect("fixture subdirectory");
    }
    let files = [
        ("project.json", r#"{"type":"scene","file":"scene.json"}"#),
        (
            "scene.json",
            r#"{"general":{"orthogonalprojection":{"width":2,"height":2}},"objects":[{"image":"models/corners.json","origin":"1 1 0","size":"2 2"}]}"#,
        ),
        (
            "models/corners.json",
            r#"{"material":"materials/corners.json"}"#,
        ),
        (
            "materials/corners.json",
            r#"{"passes":[{"shader":"genericimage2","blending":"normal","textures":["corners"]}]}"#,
        ),
    ];
    for (name, text) in files {
        std::fs::write(fixture.0.join(name), text).expect("owned JSON fixture");
    }
    // These are original tiny project fixtures, not proprietary Steam shader copies.
    let canonical = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../wlr-content/src/shader/reference");
    for name in ["genericimage2.vert", "genericimage2.frag"] {
        std::fs::copy(canonical.join(name), fixture.0.join("shaders").join(name))
            .expect("first-party canonical shader fixture");
    }
    let expected = [
        255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 17, 31, 57, 255,
    ];
    let mut tex = b"TEXV0005\0TEXI0001\0".to_vec();
    for n in [0_u32, 2, 2, 2, 2, 2, 0] {
        tex.extend_from_slice(&n.to_le_bytes());
    }
    tex.extend_from_slice(b"TEXB0001\0");
    for n in [1_u32, 1, 2, 2, 16] {
        tex.extend_from_slice(&n.to_le_bytes());
    }
    tex.extend_from_slice(&expected);
    std::fs::write(fixture.0.join("materials/corners.tex"), tex).expect("owned TEX fixture");
    let scene = wlr_content::load_scene(&fixture.0, None)
        .expect("production bounded loader accepts first-party files");
    let gpu =
        wlr_render::Gpu::new(wlr_render::Gpu::instance(), None).expect("explicit Vulkan gate");
    let mut renderer =
        wlr_render::SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm)
            .expect("parsed scene renderer");
    let actual = renderer
        .capture(&gpu, [2, 2], Duration::ZERO, 0)
        .expect("file-to-GPU readback");
    assert_eq!(
        actual, expected,
        "file-to-parser-to-GPU orientation/channels/native pixels"
    );
}

#[test]
#[ignore = "requires Vulkan; file-to-GPU anchors, ordering, alpha and rotation oracle"]
fn layered_anchor_fixture_matches_independent_pixel_map() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/scenes/layered-anchors");
    let scene = wlr_content::load_scene(&root, None).expect("first-party layered fixture");
    let gpu =
        wlr_render::Gpu::new(wlr_render::Gpu::instance(), None).expect("explicit Vulkan gate");
    let mut renderer =
        wlr_render::SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm)
            .expect("layered renderer");
    let actual = renderer
        .capture(&gpu, [8, 8], Duration::ZERO, 0)
        .expect("layered readback");
    // Rows are top-first. Rectangles are integer pixel bounds derived from the
    // authored geometry, independent of shader equations or renderer transforms.
    for y in 0..8 {
        for x in 0..8 {
            let expected = if y < 2 && x >= 6 {
                [255, 255, 255, 255]
            } else if y < 4 && (1..3).contains(&x) {
                [255, 255, 0, 255]
            } else if (4..6).contains(&y) && (3..5).contains(&x) {
                [0, 255, 255, 255]
            } else if (4..6).contains(&y) && (2..6).contains(&x) {
                [64, 0, 191, 255]
            } else {
                [0, 0, 255, 255]
            };
            let pixel = &actual[(y * 8 + x) * 4..(y * 8 + x + 1) * 4];
            for (got, want) in pixel.iter().zip(expected) {
                assert!(
                    u8::abs_diff(*got, want) <= 1,
                    "pixel ({x},{y}): {pixel:?} != {expected:?}"
                );
            }
        }
    }
}

#[test]
#[ignore = "requires Vulkan; authored masked sixteen-band audio pulse oracle"]
fn authored_audio_pulse_uses_channel_band_mask_and_clears_to_silence() {
    use wlr_content::{AudioPulse, ImageEffect};
    let scene = Scene {
        draw_order: None,
        parallax: None,
        camera_zoom: wlr_content::CameraZoom::ONE,
        shake: None,
        width: 2,
        height: 1,
        clear_color: [0.; 4],
        particles: vec![],
        particle_atlases: Vec::new(),
        sounds: vec![],
        property_animations: Vec::new(),
        property_modules: Vec::new(),
        bloom: None,
        images: vec![SceneImage {
            pivot: [0.; 2],
            initially_visible: true,
            parallax_depth: [0.; 2],
            perspective: false,
            source: wlr_content::ImageSource::Texture(DecodedImage {
                width: 2,
                height: 1,
                rgba: vec![64, 32, 16, 255, 64, 32, 16, 255],
            }),
            origin: [1., 0.5, 0.],
            size: [2., 1.],
            scale: [1.; 3],
            angles: [0.; 3],
            color: [1.; 4],
            blend_mode: BlendMode::Opaque,
            color_blend_mode: None,
            effects: vec![ImageEffect::AudioPulse(AudioPulse {
                mask_uv_scale: [1.; 2],
                mask: Some(
                    DecodedImage {
                        width: 2,
                        height: 1,
                        rgba: vec![255, 0, 0, 255, 0, 0, 0, 255],
                    }
                    .into(),
                ),
                channel: 1,
                frequencies: [0, 1],
                bounds: [0.5, 1.],
                exponent: 1.,
                amount: 1.,
                blend_mode: 31,
                tints: [[1.; 3]; 2],
                pulse_alpha: false,
                pulse_color: true,
            })],
            puppet: None,
            mesh: None,
        }],
    };
    let gpu = wlr_render::Gpu::new(wlr_render::Gpu::instance(), None)
        .expect("explicit Vulkan audio image gate");
    let mut renderer =
        wlr_render::SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    let baseline = renderer.capture(&gpu, [2, 1], Duration::ZERO, 0).unwrap();
    assert_eq!(baseline, [64, 32, 16, 255, 64, 32, 16, 255]);
    renderer
        .set_audio_spectrum(&wlr_content::AudioSpectrum::from_bands16(
            [0.; 16], [1.; 16],
        ))
        .unwrap();
    assert_eq!(
        renderer.capture(&gpu, [2, 1], Duration::ZERO, 0).unwrap(),
        baseline,
        "opposite channel must be inactive"
    );
    let mut left = [0.; 16];
    left[0] = 1.;
    left[1] = 1.;
    renderer
        .set_audio_spectrum(&wlr_content::AudioSpectrum::from_bands16(left, [0.; 16]))
        .unwrap();
    assert_eq!(
        renderer.capture(&gpu, [2, 1], Duration::ZERO, 0).unwrap(),
        [128, 64, 32, 255, 64, 32, 16, 255],
        "red mask gates authored gain"
    );
    assert!(
        renderer
            .set_audio_spectrum(&wlr_content::AudioSpectrum::from_bands16(
                [f32::NAN; 16],
                [0.; 16]
            ))
            .is_err()
    );
    renderer
        .set_audio_spectrum(&wlr_content::AudioSpectrum::from_bands16(
            [0.; 16], [0.; 16],
        ))
        .unwrap();
    assert_eq!(
        renderer.capture(&gpu, [2, 1], Duration::ZERO, 0).unwrap(),
        baseline,
        "expired monitor must clear response"
    );
}

#[test]
#[ignore = "requires Vulkan; authored masked ripple displacement oracle"]
fn water_ripple_displaces_only_authored_mask_region() {
    use wlr_content::{ImageEffect, WaterRipple};
    let source = vec![
        10, 20, 30, 255, 40, 50, 60, 255, 70, 80, 90, 255, 100, 110, 120, 255,
    ];
    let scene = Scene {
        draw_order: None,
        parallax: None,
        camera_zoom: wlr_content::CameraZoom::ONE,
        shake: None,
        width: 4,
        height: 1,
        clear_color: [0.; 4],
        particles: vec![],
        particle_atlases: Vec::new(),
        sounds: vec![],
        property_animations: Vec::new(),
        property_modules: Vec::new(),
        bloom: None,
        images: vec![SceneImage {
            pivot: [0.; 2],
            initially_visible: true,
            parallax_depth: [0.; 2],
            perspective: false,
            source: wlr_content::ImageSource::Texture(DecodedImage {
                width: 4,
                height: 1,
                rgba: source.clone(),
            }),
            origin: [2., 0.5, 0.],
            size: [4., 1.],
            scale: [1.; 3],
            angles: [0.; 3],
            color: [1.; 4],
            blend_mode: BlendMode::Opaque,
            color_blend_mode: None,
            effects: vec![ImageEffect::WaterRipple(WaterRipple {
                mask: DecodedImage {
                    width: 4,
                    height: 1,
                    rgba: vec![255, 0, 0, 255, 0, 0, 0, 255, 0, 0, 0, 255, 0, 0, 0, 255],
                }
                .into(),
                normal: DecodedImage {
                    width: 1,
                    height: 1,
                    rgba: vec![255, 128, 128, 255],
                }
                .into(),
                animation_speed: 0.15,
                scale: 1.,
                scroll_speed: 0.,
                direction: 0.,
                ratio: 1.,
                strength: 1.,
            })],
            puppet: None,
            mesh: None,
        }],
    };
    let gpu = wlr_render::Gpu::new(wlr_render::Gpu::instance(), None)
        .expect("explicit Vulkan ripple image gate");
    let mut renderer =
        wlr_render::SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    let actual = renderer.capture(&gpu, [4, 1], Duration::ZERO, 0).unwrap();
    let mut expected = source;
    expected[..4].copy_from_slice(&[100, 110, 120, 255]);
    assert_eq!(
        actual, expected,
        "constant positive-X normal displaces masked first pixel to clamped edge"
    );
}
