//! Appointed12-capture first-party native mask proof. No display/window mutation.
#![cfg(target_os = "linux")]
#[path = "../../wlr-shader-worker/tests/support/tint_masks.rs"]
mod controls;
use wlr_render::{Gpu, SceneRenderer};
pub fn difference(a: &[u8], b: &[u8]) -> u8 {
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
#[ignore = "Root/ENV finite GPU appointment only; exact source/ELF/worker/native inputs and external wall/RSS guard required"]
fn native_tint_versions_mask_uv_mips_raw_clock_and_composite_pixels() -> Result<(), String> {
    let suite = controls::prepare()?;
    controls::check(suite.deadline)?;
    let gpu = Gpu::new(Gpu::instance(), None).map_err(|e| e.to_string())?;
    controls::write(
        &suite.root.join("adapter.txt"),
        format!("{:#?}\n", gpu.adapter.get_info()).as_bytes(),
    )?;
    let mut captures = 0;
    for case in &suite.cases {
        controls::check(suite.deadline)?;
        let mut renderer =
            match SceneRenderer::new(&gpu, &case.scene, wgpu::TextureFormat::Rgba8Unorm) {
                Ok(renderer) => renderer,
                Err(error) => {
                    controls::write(
                        &suite.root.join(format!("{}.prepare-error.txt", case.label)),
                        error.to_string().as_bytes(),
                    )?;
                    return Err(error.to_string());
                }
            };
        let mut previous = None;
        for (index, step) in case.steps.iter().enumerate() {
            controls::check(suite.deadline)?;
            suite.verify()?;
            let actual = match renderer.capture(&gpu, case.size, step.time, 0) {
                Ok(pixels) => pixels,
                Err(error) => {
                    controls::write(
                        &suite
                            .root
                            .join(format!("{}-{index}.driver-error.txt", case.label)),
                        error.to_string().as_bytes(),
                    )?;
                    return Err(error.to_string());
                }
            };
            controls::write(
                &suite
                    .root
                    .join(format!("{}-{index}.actual.rgba", case.label)),
                &actual,
            )?;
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
            controls::write(&suite.root.join(format!("{}-{index}.metrics.txt",case.label)),format!("max_allRGBA_LSB={max} bound=1 exactalpha={alpha} sourcewrites={uploads:?} expected={} animated={animated} expected_animated={} same_time_exact={repeat} active_millis={}\n",step.uploads,case.animated,step.time.as_millis()).as_bytes())?;
            if max > 1
                || !alpha
                || uploads != Some(step.uploads)
                || animated != case.animated
                || !repeat
            {
                return Err(format!(
                    "{}-{index} frozen admission FAIL; pixels/metrics retained",
                    case.label
                ));
            }
            previous = Some((step.time, actual));
            captures += 1;
        }
    }
    if captures != 12 {
        return Err("wrong capture count".into());
    }
    suite.verify()?;
    controls::write(&suite.root.join("gpu-success.txt"),b"PASS12captures9publicScene nativeMASKversions/UV/mips/samplers/Rawclock/composite; SAMEadapter; allRGBA<=1 exactalpha; sourceuploadcounts; mixedproofseparate\n")
}
