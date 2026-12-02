//! First-party mixed execution proof. All public JSON preparations precede GPU;
//! padded cases change only typed source metadata, not a TEX decoder or shader.
#![cfg(target_os = "linux")]
#[path = "../../wlr-shader-worker/tests/support/ordered_effects.rs"]
pub mod controls;
use std::time::Duration;
use wlr_render::{Gpu, SceneRenderer};

#[test]
fn mixed_order_renderer_admission_literals_are_nonvacuous() {
    controls::validate_literal_controls().unwrap();
}

#[test]
#[ignore = "Vulkan GPU; needs private originals: Wallpaper Engine shared assets with the native Tint shaders (WLR_ORDER_SHARED_ASSETS), plus WLR_SHADER_WORKER"]
fn mixed_json_native_authored_order_crop_current_target_and_legacy_default_pixels()
-> Result<(), String> {
    let suite = controls::prepare()?;
    let gpu = Gpu::new(Gpu::instance(), None).map_err(|e| e.to_string())?;
    for case in &suite.cases {
        let label = &case.label;
        let mut renderer = SceneRenderer::new(&gpu, &case.scene, wgpu::TextureFormat::Rgba8Unorm)
            .map_err(|e| format!("{label}: {e}"))?;
        let actual = renderer
            .capture(&gpu, controls::EXTENT, Duration::ZERO, 0)
            .map_err(|e| format!("{label}: {e}"))?;
        let max = if actual.len() == case.expected.len() {
            controls::difference(&actual, &case.expected)
        } else {
            255
        };
        let alpha = actual.len() == 140 && actual.as_chunks::<4>().0.iter().all(|p| p[3] == 255);
        let uploads = renderer.source_upload_count();
        let animated = renderer.has_animated_images();
        if max > 1 || !alpha || uploads != Some(1) || animated {
            return Err(format!(
                "{label}: max diff {max}, exact alpha 255 {alpha}, uploads {uploads:?} (expected 1), animated {animated}, bytes {}/{}",
                actual.len(),
                case.expected.len()
            ));
        }
    }
    Ok(())
}
