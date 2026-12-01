//! Opt-in pixel baseline for refactors of the frame path.
//!
//! The first run against a revision records every `render()`/`capture()` frame
//! into `WLR_RENDER_PIXEL_BASELINE`; a later run against another revision compares
//! byte-for-byte with that recording. The recording stays outside git (`artifacts/`).
use std::{path::PathBuf, time::Duration};

use crate::{Gpu, ImageTarget, SceneRenderer, readback};
use wlr_content::{
    BlendMode, BloomSettings, CameraShake, DecodedImage, ImageEffect, ImageSource, Scene,
    SceneImage, Tint,
};

const TIMES_MS: [u64; 7] = [0, 250, 500, 1_000, 1_000, 1_500, 3_000];
const SIZES: [[u32; 2]; 3] = [[160, 90], [97, 131], [64, 64]];

fn image(color: [u8; 4], origin: [f32; 3], size: [f32; 2], blend_mode: BlendMode) -> SceneImage {
    SceneImage {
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

/// Tinted marker, translucent overlay and one moving particle system.
fn layered(bloom: bool, shake: bool) -> Scene {
    let mut marker = image(
        [255, 0, 0, 255],
        [120., 50., 0.],
        [20., 20.],
        BlendMode::Opaque,
    );
    marker.effects.push(ImageEffect::Tint(Tint {
        mask: None,
        alpha: 1.,
        color: [0., 1., 0.],
        slot: None,
        enabled: true,
        blend_mode: 0,
    }));
    let mut system = crate::particles::layer_test_system();
    system.perspective = false;
    system.max_count = 4;
    system.rate = 2.;
    system.lifetime = [100.; 2];
    system.velocity_min = [4., 2., 0.];
    system.velocity_max = [6., 3., 0.];
    system.size = [16.; 2];
    system.fade_in = 0.;
    Scene {
        draw_order: None,
        width: 200,
        height: 100,
        parallax: None,
        shake: shake.then_some(CameraShake {
            amplitude: 8.,
            roughness: 0.,
            speed: 1.,
        }),
        clear_color: [0.; 4],
        images: vec![
            image(
                [0, 0, 255, 255],
                [100., 50., 0.],
                [200., 100.],
                BlendMode::Opaque,
            ),
            marker,
            image(
                [255, 0, 0, 128],
                [100., 50., 0.],
                [200., 100.],
                BlendMode::Translucent,
            ),
        ],
        particles: vec![system],
        particle_atlases: vec![],
        sounds: vec![],
        property_animations: Vec::new(),
        property_modules: vec![],
        bloom: bloom.then_some(BloomSettings {
            strength: 0.35,
            threshold: 0.2,
        }),
    }
}

fn scenes() -> Vec<(String, Scene)> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures");
    let fonts = root.join("fonts/dejavu-sans");
    let mut scenes = vec![
        ("layered".to_owned(), layered(false, false)),
        ("layered-bloom".to_owned(), layered(true, false)),
        ("layered-shake".to_owned(), layered(false, true)),
    ];
    for name in [
        "layered-anchors",
        "text-proof/center",
        "text-proof/overlap",
        "text-proof/transform",
        "text-unicode",
    ] {
        let scene = wlr_content::load_scene(&root.join("scenes").join(name), Some(&fonts))
            .unwrap_or_else(|error| panic!("fixture {name}: {error}"));
        scenes.push((name.replace('/', "-"), scene));
    }
    scenes
}

fn frames(gpu: &Gpu, scene: &Scene) -> Vec<u8> {
    let mut renderer =
        SceneRenderer::new(gpu, scene, wgpu::TextureFormat::Rgba8Unorm).expect("baseline scene");
    let mut bytes = Vec::new();
    for (index, millis) in TIMES_MS.into_iter().enumerate() {
        let size = SIZES[index % SIZES.len()];
        let target = ImageTarget::new(gpu, size[0], size[1], wgpu::TextureFormat::Rgba8Unorm)
            .expect("bounded output");
        renderer
            .render(gpu, &target.texture, Duration::from_millis(millis), 0)
            .expect("render");
        bytes.extend(readback(gpu, &target, size).expect("readback"));
    }
    bytes.extend(
        renderer
            .capture(gpu, [120, 80], Duration::from_millis(3_500), 0)
            .expect("capture"),
    );
    bytes
}

#[test]
#[ignore = "requires Vulkan and WLR_RENDER_PIXEL_BASELINE; records on first run, then compares"]
fn render_matches_recorded_pixel_baseline() {
    let folder = PathBuf::from(
        std::env::var_os("WLR_RENDER_PIXEL_BASELINE").expect("WLR_RENDER_PIXEL_BASELINE folder"),
    );
    std::fs::create_dir_all(&folder).expect("baseline folder");
    let gpu = Gpu::new(Gpu::instance(), None).expect("Vulkan GPU required");
    let mut compared = 0;
    for (name, scene) in scenes() {
        let actual = frames(&gpu, &scene);
        let path = folder.join(format!("{name}.rgba"));
        match std::fs::read(&path) {
            Ok(expected) => {
                assert_eq!(actual.len(), expected.len(), "{name}: byte count");
                let differing = actual.iter().zip(&expected).filter(|(a, b)| a != b).count();
                assert_eq!(differing, 0, "{name}: {differing} differing bytes");
                compared += 1;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                std::fs::write(&path, &actual).expect("record baseline");
            }
            Err(error) => panic!("{name}: {error}"),
        }
        // A blank frame set would make the comparison vacuous.
        assert!(actual.iter().any(|&byte| byte != 0), "{name}: blank frames");
    }
    eprintln!(
        "pixel baseline: compared {compared} scenes in {}",
        folder.display()
    );
}
