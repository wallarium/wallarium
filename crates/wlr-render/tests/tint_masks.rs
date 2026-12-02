//! Offscreen pixel checks for native Tint mask versions, sampling, animation, and compositing.
#![cfg(target_os = "linux")]
#[path = "../../wlr-shader-worker/tests/support/tint_masks.rs"]
pub mod controls;

use wlr_render::{Gpu, SceneRenderer};
fn difference(a: &[u8], b: &[u8]) -> u8 {
    if a.len() != b.len() {
        return 255;
    }
    a.iter()
        .zip(b)
        .map(|(a, b)| a.abs_diff(*b))
        .max()
        .unwrap_or(0)
}
#[test]
fn native_tint_mask_renderer_literals_are_nonvacuous() {
    controls::literals().unwrap();
}
#[test]
#[ignore = "Vulkan GPU; needs private originals: old and Steam Wallpaper Engine shared assets with the native Tint shaders (WLR_TINT_OLD_ASSETS, WLR_TINT_STEAM_ASSETS), plus WLR_SHADER_WORKER"]
fn native_tint_versions_mask_uv_mips_raw_clock_and_composite_pixels() -> Result<(), String> {
    let suite = controls::prepare()?;
    let gpu = Gpu::new(Gpu::instance(), None).map_err(|e| e.to_string())?;
    let mut captures = 0;
    for case in &suite.cases {
        let label = &case.label;
        let mut renderer = SceneRenderer::new(&gpu, &case.scene, wgpu::TextureFormat::Rgba8Unorm)
            .map_err(|e| format!("{label}: {e}"))?;
        let mut previous = None;
        for (index, step) in case.steps.iter().enumerate() {
            let actual = renderer
                .capture(&gpu, case.size, step.time, 0)
                .map_err(|e| format!("{label}-{index}: {e}"))?;
            let max = difference(&actual, &step.expected);
            let alpha = actual.len() == step.expected.len()
                && actual
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(step.expected.as_chunks::<4>().0)
                    .all(|(a, b)| a[3] == b[3]);
            let uploads = renderer.source_upload_count();
            let animated = renderer.has_animated_images();
            let repeat =
                previous
                    .as_ref()
                    .is_none_or(|(time, pixels): &(std::time::Duration, Vec<u8>)| {
                        *time != step.time || *pixels == actual
                    });
            if max > 1
                || !alpha
                || uploads != Some(step.uploads)
                || animated != case.animated
                || !repeat
            {
                return Err(format!(
                    "{label}-{index} @{} ms: max diff {max}, exact alpha {alpha}, uploads {uploads:?} (expected {}), animated {animated} (expected {}), same-time pixels match {repeat}, bytes {}/{}",
                    step.time.as_millis(),
                    step.uploads,
                    case.animated,
                    actual.len(),
                    step.expected.len()
                ));
            }
            previous = Some((step.time, actual));
            captures += 1;
        }
    }
    if captures != 12 {
        return Err(format!("expected 12 captures, got {captures}"));
    }
    Ok(())
}
