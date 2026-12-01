//! First-party mixed execution proof. All public JSON preparations precede GPU;
//! padded cases change only typed source metadata, not a TEX decoder or shader.
#![cfg(target_os = "linux")]
#[path = "../../wlr-shader-worker/tests/support/ordered_effects.rs"]
mod controls;
use std::time::Duration;
use wlr_render::{Gpu, SceneRenderer};

#[test]
fn mixed_order_renderer_admission_literals_are_nonvacuous() {
    controls::validate_literal_controls().unwrap();
}

#[test]
#[ignore = "Root/ENV appointed GPU proof only; external finite wall/RSS guards and fresh exact source/test/worker/native-assets binding required"]
fn mixed_json_native_authored_order_crop_current_target_and_legacy_default_pixels()
-> Result<(), String> {
    let suite = controls::prepare()?;
    controls::check(suite.deadline)?;
    let gpu = Gpu::new(Gpu::instance(), None).map_err(|e| e.to_string())?;
    // One SAME adapter/device performs every capture; export before any draw.
    controls::write(
        &suite.root.join("adapter.txt"),
        format!("{:#?}\n", gpu.adapter.get_info()).as_bytes(),
    )?;
    for case in &suite.cases {
        controls::check(suite.deadline)?;
        let mut renderer =
            match SceneRenderer::new(&gpu, &case.scene, wgpu::TextureFormat::Rgba8Unorm) {
                Ok(renderer) => renderer,
                Err(error) => {
                    controls::write(
                        &suite.root.join(format!("{}.error.txt", case.label)),
                        error.to_string().as_bytes(),
                    )?;
                    return Err(error.to_string());
                }
            };
        let actual = match renderer.capture(&gpu, controls::EXTENT, Duration::ZERO, 0) {
            Ok(bytes) => bytes,
            Err(error) => {
                controls::write(
                    &suite.root.join(format!("{}.error.txt", case.label)),
                    error.to_string().as_bytes(),
                )?;
                return Err(error.to_string());
            }
        };
        controls::write(
            &suite.root.join(format!("{}.actual.rgba", case.label)),
            &actual,
        )?;
        let max = if actual.len() == case.expected.len() {
            controls::difference(&actual, &case.expected)
        } else {
            255
        };
        let alpha = actual.len() == 140 && actual.as_chunks::<4>().0.iter().all(|p| p[3] == 255);
        let uploads = renderer.source_upload_count();
        let animated = renderer.has_animated_images();
        controls::write(&suite.root.join(format!("{}.metrics.txt",case.label)),format!("extent=7x5 active_time=0 max_all_RGBA_LSB={max} exact_alpha255={alpha} actual_source_upload_calls={uploads:?} expected_source_upload_calls=1 animated={animated} max_allowed_LSB=1\n").as_bytes())?;
        // Retain actual pixels and observed metrics before the first admission error.
        if max > 1 || !alpha || uploads != Some(1) || animated {
            return Err(format!(
                "{}: frozen all-pixel order/crop/current-target admission FAIL; evidence retained",
                case.label
            ));
        }
    }
    suite.verify()?;
    controls::write(&suite.root.join("gpu-success.txt"),b"PASS five captures: raw2orders,padded2orders,legacy999counterpart; allRGBA<=1LSB exactalpha255 sourcewrites1; SAMEadapter; RawactiveClockReuseSeparateProofNoAppPauseClaim\n")
}
