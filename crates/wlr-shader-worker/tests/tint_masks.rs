//! Driver-free literal controls and public-loader checks for native Tint masks.
#![cfg(target_os = "linux")]
#[path = "support/tint_masks.rs"]
pub mod controls;

#[test]
fn native_tint_mask_literal_versions_crop_sampler_mip_and_composite_are_nonvacuous() {
    controls::literals().unwrap();
}
#[test]
#[ignore = "needs private originals: old and Steam Wallpaper Engine shared assets with the native Tint shaders (WLR_TINT_OLD_ASSETS, WLR_TINT_STEAM_ASSETS), plus WLR_SHADER_WORKER"]
fn native_tint_mask_public_loader_preflight_cpu_only() -> Result<(), String> {
    let suite = controls::prepare()?;
    if suite.cases.len() != 9 || suite.cases.iter().map(|c| c.steps.len()).sum::<usize>() != 12 {
        return Err("expected nine Tint cases and twelve capture steps".into());
    }
    for case in &suite.cases {
        for step in &case.steps {
            if step.expected.len() != (case.size[0] * case.size[1] * 4) as usize
                || step.uploads == 0
            {
                return Err("invalid capture buffer length or source upload count".into());
            }
            if case.animated && step.time.as_millis() > 125 {
                return Err("unexpected clock sample".into());
            }
        }
        if case.scene.images.len() != 1 || case.label.is_empty() {
            return Err("malformed prepared scene".into());
        }
    }
    suite.refusals()
}
