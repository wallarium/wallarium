//! Offscreen pixel checks for original unlit shaders and independent first-party packing controls.
#![cfg(target_os = "linux")]
#[path = "../../wlr-shader-worker/tests/support/genericimage4_unlit.rs"]
pub mod controls;
use controls::Source;
use wlr_render::{Gpu, SceneRenderer};
#[test]
fn proof_inventory_keeps_original_shader_and_builtin_control_distinct() {
    let cases = controls::cases();
    assert_eq!(cases.iter().filter(|c| c.original()).count(), 6);
    assert_eq!(cases.iter().filter(|c| !c.original()).count(), 2);
    assert_eq!(cases.len() * controls::TIMES.len(), 16);
    for case in cases {
        assert!(
            case.expected()
                .as_chunks::<4>()
                .0
                .iter()
                .all(|p| p[3] == 255)
        );
    }
}

fn render(source: Source) -> Result<usize, String> {
    let suite = controls::prepare(source)?;
    let gpu = Gpu::new(Gpu::instance(), None).map_err(|e| e.to_string())?;
    let mut captures = 0;
    for controls::Prepared { case, scene } in &suite.prepared {
        let mut renderer = SceneRenderer::new(&gpu, scene, wgpu::TextureFormat::Rgba8Unorm)
            .map_err(|e| format!("{} prepare renderer: {e}", case.label))?;
        for time in controls::TIMES {
            let actual = renderer
                .capture(&gpu, [2, 2], time, 0)
                .map_err(|e| format!("{} at {time:?}: capture failed: {e}", case.label))?;
            let diff = controls::difference(&actual, &case.expected());
            let alpha_exact = actual.as_chunks::<4>().0.iter().all(|p| p[3] == 255);
            let uploads = renderer.source_upload_count();
            let animated = renderer.has_animated_images();
            if actual.len() != 16 || diff > 1 || !alpha_exact || uploads != Some(1) || animated {
                return Err(format!(
                    "{} at {time:?}: bytes={}, max RGBA difference={diff}, opaque={alpha_exact}, source uploads={uploads:?}, animated images={animated}",
                    case.label,
                    actual.len(),
                ));
            }
            captures += 1;
        }
    }
    Ok(captures)
}

#[test]
#[ignore = "Vulkan GPU and WLR_SHADER_WORKER"]
fn firstparty_separate_opacity_packing_pixels() -> Result<(), String> {
    assert_eq!(render(Source::FirstParty)?, 4);
    Ok(())
}

#[test]
#[ignore = "Vulkan GPU; needs private originals: Wallpaper Engine shared assets (WLR_SHARED_ASSETS), plus WLR_SHADER_WORKER"]
fn original_generic4_raw_rgb_alpha_observers_final_over_clear() -> Result<(), String> {
    assert_eq!(render(Source::Original)?, 12);
    Ok(())
}
