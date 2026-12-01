//! Independent numeric/pixel oracle for screen audio pulse with final saturation.
use std::time::Duration;
use wlr_content::{
    AudioPulse, BlendMode, DecodedImage, ImageEffect, ImageSource, Scene, SceneImage,
};

const SOURCE: [[u8; 4]; 4] = [
    [128, 51, 204, 128],
    [210, 150, 65, 240],
    [70, 220, 150, 190],
    [230, 110, 180, 210],
];
const MASK: [u8; 4] = [0, 64, 192, 255];
const LOW: [f64; 3] = [1., 0.9176470588235294, 0.9176470588235294];
const HIGH: [f64; 3] = [0.6901960784313725, 0., 0.];

#[derive(Clone, Copy)]
enum Wrong {
    None,
    Normal,
    Add,
    ClampPulse,
    ClampBeforeMask,
}
fn expected(response: f64, wrong: Wrong) -> Vec<u8> {
    let response = if matches!(wrong, Wrong::ClampPulse) {
        response.min(1.)
    } else {
        response
    };
    SOURCE
        .into_iter()
        .zip(MASK)
        .flat_map(|(pixel, mask)| {
            let source = pixel.map(|v| f64::from(v) / 255.);
            let mask = f64::from(mask) / 255.;
            std::array::from_fn::<_, 4, _>(|axis| {
                let changed = if axis == 3 {
                    source[3] * response
                } else {
                    let a = source[axis] * LOW[axis];
                    let b = source[axis] * HIGH[axis];
                    let target = match wrong {
                        Wrong::Normal => b,
                        Wrong::Add => (a + b).min(1.),
                        _ => 1. - (1. - a) * (1. - b),
                    };
                    a + (target - a) * response
                };
                let changed = if matches!(wrong, Wrong::ClampBeforeMask) {
                    changed.clamp(0., 1.)
                } else {
                    changed
                };
                ((source[axis] + (changed - source[axis]) * mask).clamp(0., 1.) * 255.).round()
                    as u8
            })
        })
        .collect()
}
#[test]
fn screen_audio_response_and_differential_controls() {
    let mut left = [0.; 16];
    left[0] = 1.5;
    let response = crate::pulse_response(&[left, [0.; 16]], [3., 0., 0., 0.5], [0.5, 1.5, 2., 7.]);
    assert!((f64::from(response) - 0.7905694150420949).abs() < 1e-6);
    for wrong in [
        Wrong::Normal,
        Wrong::Add,
        Wrong::ClampPulse,
        Wrong::ClampBeforeMask,
    ] {
        assert!(
            [0.7905694150420949, 2.].into_iter().any(|pulse| {
                expected(pulse, Wrong::None)
                    .into_iter()
                    .zip(expected(pulse, wrong))
                    .any(|(a, b)| a.abs_diff(b) >= 8)
            }),
            "differential must reject a distinct wrong formula"
        );
    }
}
fn scene() -> Scene {
    Scene {
        width: 2,
        height: 2,
        clear_color: [0.; 4],
        draw_order: None,
        parallax: None,
        shake: None,
        bloom: None,
        particles: vec![],
        particle_atlases: vec![],
        sounds: vec![],
        property_animations: Vec::new(),
        property_modules: vec![],
        images: vec![SceneImage {
            initially_visible: true,
            source: ImageSource::Texture(DecodedImage {
                width: 2,
                height: 2,
                rgba: SOURCE.into_iter().flatten().collect(),
            }),
            origin: [1., 1., 0.],
            size: [2., 2.],
            scale: [1.; 3],
            angles: [0.; 3],
            color: [1.; 4],
            parallax_depth: [0.; 2],
            perspective: false,
            blend_mode: BlendMode::Opaque,
            color_blend_mode: None,
            effects: vec![ImageEffect::AudioPulse(AudioPulse {
                mask_uv_scale: [0.5, 1.],
                mask: Some(
                    DecodedImage {
                        width: 4,
                        height: 2,
                        rgba: [0, 64, 255, 255, 192, 255, 0, 0]
                            .into_iter()
                            .flat_map(|r| [r, r, r, 255])
                            .collect(),
                    }
                    .into(),
                ),
                channel: 3,
                frequencies: [0, 0],
                bounds: [0.5, 1.5],
                exponent: 0.5,
                amount: 2.,
                blend_mode: 7,
                tints: [LOW.map(|v| v as f32), HIGH.map(|v| v as f32)],
                pulse_alpha: true,
                pulse_color: true,
            })],
            puppet: None,
            mesh: None,
        }],
    }
}
#[test]
#[ignore = "explicit central Vulkan pulse differential gate"]
fn legacy_screen_pulse_mask_saturation_gpu() {
    let folder = std::path::PathBuf::from(
        std::env::var_os("WLR_CAM03_PULSE_OUTPUT").expect("private evidence folder"),
    );
    std::fs::create_dir_all(&folder).unwrap();
    let gpu = crate::Gpu::new(crate::Gpu::instance(), None).unwrap();
    let mut renderer =
        crate::SceneRenderer::new(&gpu, &scene(), wgpu::TextureFormat::Rgba8Unorm).unwrap();
    for (label, left0, response) in [
        ("fractional", 1.5, 0.7905694150420949),
        ("overshoot", 3., 2.),
    ] {
        let mut left = [0.; 16];
        left[0] = left0;
        renderer
            .set_audio_spectrum(&wlr_content::AudioSpectrum::from_bands16(left, [0.; 16]))
            .unwrap();
        let actual = renderer.capture(&gpu, [2, 2], Duration::ZERO, 0).unwrap();
        let oracle = expected(response, Wrong::None);
        std::fs::write(folder.join(format!("{label}-actual.rgba")), &actual).unwrap();
        std::fs::write(folder.join(format!("{label}-oracle.rgba")), &oracle).unwrap();
        assert!(
            actual.iter().zip(&oracle).all(|(a, b)| a.abs_diff(*b) <= 1),
            "{label}: {actual:?} vs {oracle:?}"
        );
        assert_eq!(
            actual,
            renderer.capture(&gpu, [2, 2], Duration::ZERO, 0).unwrap()
        );
    }
}
