use super::camera_shake::{Shake, translated};
use std::time::Duration;
use wlr_content::CameraShake;

fn shake(amplitude: f32, roughness: f32, speed: f32) -> Shake {
    Shake::new(CameraShake {
        amplitude,
        roughness,
        speed,
    })
    .unwrap()
}

#[test]
fn analytic_values_rate_roughness_and_exact_noop() {
    let smooth = shake(2., 0., 1.);
    let quarter = smooth.delta(Duration::from_secs_f64(0.25));
    assert!((quarter[0] - 2.).abs() < 1e-12);
    assert!((quarter[1] - 1.8477590650225735).abs() < 1e-12);
    assert!((shake(2., 1., 1.).delta(Duration::from_secs_f64(0.25))[0] + 2.).abs() < 1e-12);
    assert_eq!(
        smooth.delta(Duration::from_secs_f64(0.25)),
        shake(2., 0., 2.).delta(Duration::from_secs_f64(0.125))
    );
    for config in [shake(0., 1., 64.), shake(64., 1., 0.)] {
        assert_eq!(config.delta(Duration::MAX), [0.; 2]);
        let origin = [-0.0, 1.25];
        assert_eq!(
            translated(origin, config.delta(Duration::MAX), false)
                .unwrap()
                .map(f32::to_bits),
            origin.map(f32::to_bits)
        );
    }
}

#[test]
fn cadence_seek_bounds_continuity_and_long_clock() {
    let config = shake(0.5, 0.1, 1.);
    let target = Duration::from_secs_f64(0.37);
    let expected = config.delta(target);
    for n in (0..2000).rev() {
        let value = config.delta(Duration::from_secs_f64(f64::from(n) / 131.));
        assert!(value.into_iter().all(|v| v.abs() <= 0.5));
    }
    assert_eq!(expected, config.delta(target));
    let nearby = config.delta(target + Duration::from_nanos(1));
    assert!(
        expected
            .into_iter()
            .zip(nearby)
            .all(|(a, b)| (a - b).abs() < 1e-8)
    );
    assert_eq!(
        shake(2., 0., 1.).delta(Duration::new(u64::MAX - 3, 250_000_000)),
        shake(2., 0., 1.).delta(Duration::from_secs_f64(0.25))
    );
    assert!(translated([1e8, 0.], [0.5, 0.], false).is_err());
}

#[test]
fn camera_shake_moves_only_the_orthographic_image_origin() {
    let mut scene = static_scene();
    let image = &mut scene.images[0];
    let origin = [image.origin[0], image.origin[1]];
    let delta = [2., -3.];
    assert_eq!(
        translated(origin, delta, image.perspective).unwrap(),
        [26., 21.]
    );

    image.perspective = true;
    assert_eq!(
        translated(origin, delta, image.perspective).unwrap(),
        origin
    );
}

#[test]
fn manual_dto_cannot_bypass_parameter_bounds() {
    for value in [
        CameraShake {
            amplitude: f32::NAN,
            roughness: 0.,
            speed: 1.,
        },
        CameraShake {
            amplitude: 1.,
            roughness: 1.01,
            speed: 1.,
        },
        CameraShake {
            amplitude: 1.,
            roughness: 0.,
            speed: 65.,
        },
    ] {
        assert!(Shake::new(value).is_err());
    }
}

fn static_scene() -> wlr_content::Scene {
    use wlr_content::{BlendMode, DecodedImage, ImageSource, Scene, SceneImage};
    Scene {
        width: 64,
        height: 64,
        clear_color: [0., 0., 0., 1.],
        images: vec![SceneImage {
            initially_visible: true,
            source: ImageSource::Texture(DecodedImage {
                width: 1,
                height: 1,
                rgba: vec![255, 0, 0, 255],
            }),
            origin: [24., 24., 0.],
            size: [8., 8.],
            scale: [1.; 3],
            angles: [0.; 3],
            color: [1.; 4],
            blend_mode: BlendMode::Opaque,
            color_blend_mode: None,
            effects: vec![],
            parallax_depth: [0.; 2],
            perspective: false,
            puppet: None,
            mesh: None,
        }],
        draw_order: None,
        particles: vec![],
        particle_atlases: vec![],
        sounds: vec![],
        property_animations: Vec::new(),
        property_modules: vec![],
        bloom: None,
        parallax: None,
        shake: Some(CameraShake {
            amplitude: 16.,
            roughness: 0.,
            speed: 1.,
        }),
    }
}

#[test]
#[ignore = "explicit Vulkan offscreen gate; run through central runner"]
fn camera_shake_independent_geometry_gpu() {
    let gpu = crate::Gpu::new(crate::Gpu::instance(), None).unwrap();
    let mut renderer =
        crate::SceneRenderer::new(&gpu, &static_scene(), wgpu::TextureFormat::Rgba8Unorm).unwrap();
    let time = Duration::from_secs_f64(0.25);
    let actual = renderer.capture(&gpu, [64, 64], time, 0).unwrap();
    let repeat = renderer.capture(&gpu, [64, 64], time, 0).unwrap();
    assert_eq!(actual, repeat);
    let folder = std::path::PathBuf::from(
        std::env::var_os("WLR_CAM03_OUTPUT").expect("private evidence folder"),
    );
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("geometry-quarter.rgba"), &actual).unwrap();
    // Independent analytic literal: 16*sin(3*pi/8), not the production evaluator.
    let center = [40.0, 38.78207252018059];
    let mut red = 0;
    for row in 0..64 {
        for col in 0..64 {
            let x = f64::from(col) + 0.5;
            let y = 64. - f64::from(row) - 0.5;
            let inside = (x - center[0]).abs() < 4. && (y - center[1]).abs() < 4.;
            let expected = if inside {
                red += 1;
                [255, 0, 0, 255]
            } else {
                [0, 0, 0, 255]
            };
            let start = ((row * 64 + col) * 4) as usize;
            assert_eq!(&actual[start..start + 4], &expected, "pixel {col},{row}");
        }
    }
    assert_eq!(red, 64);
    assert_ne!(
        actual,
        renderer.capture(&gpu, [64, 64], Duration::ZERO, 0).unwrap()
    );
    assert_eq!(
        actual,
        renderer.capture(&gpu, [64, 64], time, 0).unwrap(),
        "backward seek replay"
    );
}

// The frozen full-project fingerprint binds every project byte, including its
// packaged scene.json (retained entry SHA256 937ec11092a411afd4f5a4254246104b6ec48f44bc236786512646e96a71bb70).
// The existing bounded inventory is reused without scanning a corpus or changing assets.
pub(crate) fn assert_actual_fixture(root: &std::path::Path) {
    let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let output = std::process::Command::new("/usr/bin/python3")
        .arg("-c").arg("import sys; from pathlib import Path; sys.path.insert(0,sys.argv[1]); from local_corpus import Scanner; r=Scanner({'timeout':60,'depth':64,'files':65536,'max_bytes':8*1024**3}).tree(Path(sys.argv[2])); assert r['complete'],r['errors']; assert r['sha256']=='bf549765c8f22c46cc62c1c8dfe90d7c3e2e8f649a1086cd64b4a964f61f4363',r['sha256']")
        .arg(repo.join("tools")).arg(root).output().unwrap();
    assert!(
        output.status.success(),
        "fixture binding failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
#[ignore = "requires exact private Workshop1614542166 fixture and Vulkan; central runner only"]
fn camera_shake_actual_1614542166_gpu() {
    let root = std::path::PathBuf::from(
        std::env::var_os("WLR_CAM03_PROJECT").expect("exact private fixture path"),
    );
    let assets = std::env::var_os("WLR_CAM03_ASSETS").map(std::path::PathBuf::from);
    let output = std::path::PathBuf::from(
        std::env::var_os("WLR_CAM03_OUTPUT").expect("private output folder"),
    );
    std::fs::create_dir_all(&output).unwrap();
    assert_actual_fixture(&root);
    let worker = std::path::PathBuf::from(
        std::env::var_os("WLR_CAM03_SHADER_WORKER")
            .expect("trusted shader worker built from the matched source"),
    );
    assert!(
        worker.is_absolute() && worker.is_file(),
        "absolute matched trusted worker required"
    );
    let metadata = wlr_content::load_project(&root).unwrap();
    let options = wlr_content::SceneLoadOptions {
        shader_host: &wlr_shader_worker::ShaderWorkerLauncher::new(&worker),
        deadline: std::time::Instant::now() + Duration::from_secs(30),
        cancel: &|| false,
    };
    let mut scene =
        wlr_content::load_scene_with_options(&root, assets.as_deref(), &metadata, &options)
            .unwrap();
    assert_eq!([scene.width, scene.height], [2560, 1080]);
    assert_eq!(scene.images.len(), 1);
    assert_eq!(scene.parallax, None);
    assert_eq!(
        scene.shake,
        Some(CameraShake {
            amplitude: 0.5,
            roughness: 0.1,
            speed: 1.
        })
    );
    assert_eq!(scene.particles.len(), 2);
    assert!(scene.particles.iter().all(|system| !system.perspective
        && !system.placement.worldspace
        && system.event_children.is_empty()));
    let gpu = crate::Gpu::new(crate::Gpu::instance(), None).unwrap();
    let mut renderer =
        crate::SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    let size = [2560, 1080];
    let time = Duration::from_secs_f64(0.25);
    let actual = renderer.capture(&gpu, size, time, 0).unwrap();
    assert_eq!(actual, renderer.capture(&gpu, size, time, 0).unwrap());
    let zero = renderer.capture(&gpu, size, Duration::ZERO, 0).unwrap();
    assert_eq!(
        actual,
        renderer.capture(&gpu, size, time, 0).unwrap(),
        "seek reproducibility"
    );
    assert_ne!(actual, zero, "different time must be visible");
    assert!(
        actual
            .as_chunks::<4>()
            .0
            .iter()
            .any(|p| p[0] != p[1] || p[1] != p[2]),
        "nonempty actual image"
    );
    // Real evidence and a same-time no-shake control preserve every authored
    // system/lifecycle. The independent literal-placement oracle lives in the
    // focused mixed-geometry test; no image-only reference is claimed here.
    let later = renderer
        .capture(&gpu, size, Duration::from_secs_f64(0.75), 0)
        .unwrap();
    assert_ne!(actual, later, "two ordinary authored times");
    scene.shake = None;
    let mut neutral =
        crate::SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    let unshaken = neutral.capture(&gpu, size, time, 0).unwrap();
    assert_ne!(
        actual, unshaken,
        "same authored time, shake independently disabled"
    );
    for (name, bytes) in [
        ("shake-quarter.rgba", actual),
        ("shake-three-quarter.rgba", later),
        ("shake-zero.rgba", zero),
        ("same-time-unshaken.rgba", unshaken),
    ] {
        std::fs::write(output.join(name), bytes).unwrap();
    }
    assert_actual_fixture(&root);
}
