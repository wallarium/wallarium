//! Driver-free literal controls and appointed public native-resource preparation.
#![cfg(target_os = "linux")]
#[path = "support/tint_masks.rs"]
mod controls;
#[test]
fn native_tint_mask_literal_versions_crop_sampler_mip_and_composite_are_nonvacuous() {
    controls::literals().unwrap();
}
#[test]
#[ignore = "CPU-only public loader; exact appointed native shader capabilities and source/ELF/worker bindings required; no GPU"]
fn native_tint_mask_public_loader_preflight_cpu_only() -> Result<(), String> {
    let suite = controls::prepare()?;
    controls::check(suite.deadline)?;
    if suite.cases.len() != 9 || suite.cases.iter().map(|c| c.steps.len()).sum::<usize>() != 12 {
        return Err("wrong frozen matrix".into());
    }
    for case in &suite.cases {
        for step in &case.steps {
            if step.expected.len() != (case.size[0] * case.size[1] * 4) as usize
                || step.uploads == 0
            {
                return Err("malformed frozen expectation".into());
            }
            if case.animated && step.time.as_millis() > 125 {
                return Err("unexpected clock sample".into());
            }
        }
        if case.scene.images.len() != 1 || case.label.is_empty() {
            return Err("malformed prepared scene".into());
        }
    }
    suite.verify()?;
    controls::write(&suite.root.join("cpu-success.txt"),b"PASS publicloader+nativeMASKtypedresources; GPU_NOT_CREATED; existingmixedrequestcountunchanged\n")
}
