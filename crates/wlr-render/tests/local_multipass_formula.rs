//! Original selected shader closures with controlled1 formula gates and separate local8 observations.
#![cfg(target_os = "linux")]
#[path = "../../wlr-shader-worker/tests/support/local_multipass_formula.rs"]
pub mod controls;
use wlr_render::{Gpu, SceneRenderer};

#[test]
fn formula_scene_inventory_distinguishes_numeric_gates_from_local8_observations() {
    let cases = controls::cases();
    assert_eq!(cases.len(), 32);
    assert_eq!(cases.iter().filter(|c| c.local8_observation).count(), 2);
    for c in &cases {
        for &t in c.times() {
            assert_eq!(c.expected_sha256(t).len(), 64);
            assert!(c.expected(t).as_chunks::<4>().0.iter().all(|p| p[3] == 255));
        }
    }
}

#[test]
#[ignore = "Vulkan GPU; needs private originals: three Wallpaper Engine packages and shared assets (WLR_FORMULA_*), plus WLR_SHADER_WORKER"]
fn original_downsample_cast_gaussian_combine_pixels_and_separate_local8_observations()
-> Result<(), String> {
    let suite = controls::prepare()?;
    let gpu = Gpu::new(Gpu::instance(), None).map_err(|e| e.to_string())?;
    let mut controlled = 0;
    let mut observations = 0;
    for controls::Prepared { case, scene } in &suite.prepared {
        let mut renderer = SceneRenderer::new(&gpu, scene, wgpu::TextureFormat::Rgba8Unorm)
            .map_err(|e| format!("{}: {e}", case.label))?;
        let expected_uploads = match case.formula {
            controls::Formula::Downsample | controls::Formula::BlurCombine => 3,
            controls::Formula::ShineCombine => 2,
            _ => 1,
        };
        for &time in case.times() {
            let actual = renderer
                .capture(&gpu, case.extent(), time, 0)
                .map_err(|e| format!("{} @{}: {e}", case.label, time.as_secs()))?;
            let reference = case.expected(time);
            let difference = controls::difference(&actual, &reference);
            let alpha_exact = actual.as_chunks::<4>().0.iter().all(|p| p[3] == 255);
            let uploads = renderer.source_upload_count();
            let source_stable =
                uploads == Some(expected_uploads) && !renderer.has_animated_images();
            if !alpha_exact
                || !source_stable
                || actual.len() != reference.len()
                || (!case.local8_observation && difference > 1)
            {
                return Err(format!(
                    "{} @{}: max diff {difference}, alpha_exact {alpha_exact}, uploads {uploads:?} (expected {expected_uploads}), stable static sources {source_stable}, bytes {}/{}",
                    case.label,
                    time.as_secs(),
                    actual.len(),
                    reference.len()
                ));
            }
            if case.local8_observation {
                observations += 1
            } else {
                controlled += 1
            }
        }
    }
    assert_eq!((controlled, observations), (34, 4));
    Ok(())
}
