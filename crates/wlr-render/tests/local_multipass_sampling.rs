//! Same-device L/A controlled1 gates and separately retained production8 observations.
#![cfg(target_os = "linux")]
#[path = "../../wlr-content/tests/support/local_multipass_sampling.rs"]
pub mod controls;
use controls::{Family, Mode};
use std::time::Duration;
use wlr_render::{Gpu, SceneRenderer};
#[test]
fn sampling_capture_inventory_has_two_producers_two_comparators_two_observations() {
    let cases = controls::cases();
    assert_eq!(cases.len(), 6);
    for mode in [Mode::Producer, Mode::Linear1, Mode::Local8] {
        assert_eq!(cases.iter().filter(|c| c.mode == mode).count(), 2);
    }
    assert_eq!(cases.iter().filter(|c| c.family == Family::L).count(), 3);
    assert_eq!(
        cases
            .iter()
            .map(|c| c.output_side() * c.output_side())
            .sum::<u32>(),
        8 * 8 + 64 * 64 + 2 * 4 + 2 * 16
    );
}
#[test]
#[ignore = "Root/ENV GPU appointment ONLY; new WLR_MULTIPASS_SAMPLING_OUT + trusted WLR_SHADER_WORKER procfd; external120s/sampled2GiB guard; singleGpu failfast"]
fn producer_exact_linear1_affine_literals_and_retained_local8_same_device() -> Result<(), String> {
    let (worker, root) = controls::environment()?;
    controls::directory(&root)?;
    let deadline = controls::deadline();
    let mut prepared = Vec::new();
    // Freeze synthetic input/reference and validate actual loader plans BEFORE GPU.
    for case in controls::cases() {
        controls::check(deadline)?;
        let fixture = controls::Fixture::at(root.join(case.label()), case)?;
        controls::write_new(
            &fixture.root.join("expected-before-load.rgba"),
            &case.expected(),
        )?;
        let scene = fixture
            .load(
                &wlr_shader_worker::ShaderWorkerLauncher::new(&worker),
                deadline,
            )
            .map_err(|e| e.to_string())?;
        let plan = controls::verify_scene(case, &scene);
        controls::write_new(&fixture.root.join("loaded-plan.txt"), plan.as_bytes())?;
        prepared.push((fixture, scene));
    }
    let gpu = match Gpu::new(Gpu::instance(), None) {
        Ok(gpu) => gpu,
        Err(error) => {
            controls::write_new(
                &root.join("first-driver-init-failure.txt"),
                error.to_string().as_bytes(),
            )?;
            return Err(error.to_string());
        }
    };
    controls::write_new(&root.join("adapter-capability.txt"),format!("adapter={:#?}\ndownlevel={:#?}\nformat=Rgba8Unorm\none shared adapter/device for all6\n",gpu.adapter.get_info(),gpu.adapter.get_downlevel_capabilities()).as_bytes())?;
    let mut counts = [0usize; 3];
    for (fixture, scene) in prepared {
        controls::check(deadline)?;
        let c = fixture.case;
        let mut renderer = match SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm) {
            Ok(r) => r,
            Err(e) => {
                controls::write_new(
                    &fixture.root.join("first-driver-prepare-failure.txt"),
                    e.to_string().as_bytes(),
                )?;
                return Err(e.to_string());
            }
        };
        let actual = match renderer.capture(&gpu, [c.output_side(); 2], Duration::ZERO, 0) {
            Ok(a) => a,
            Err(e) => {
                controls::write_new(
                    &fixture.root.join("first-driver-capture-failure.txt"),
                    e.to_string().as_bytes(),
                )?;
                return Err(e.to_string());
            }
        };
        controls::write_new(&fixture.root.join("actual.rgba"), &actual)?;
        let expected = c.expected();
        let difference = controls::difference(&actual, &expected);
        let alpha = actual.as_chunks::<4>().0.iter().all(|p| p[3] == 255);
        let controlled = c.mode != Mode::Local8;
        let bound = if c.mode == Mode::Producer { 0 } else { 1 };
        controls::write_new(&fixture.root.join("metrics.txt"),format!("case={}\noutput={}x{}\nactual_bytes={}\nmax_rgba_difference_to_linear1_reference={difference}\nalpha255={alpha}\ncontrolled={controlled}\ncontrolled_RGB_bound={bound}\nlocal8_numerical_quality_gate=NONE\nsource_uploads={:?}\nsource_metadata_is_NOT_bound_descriptor_observation\ninline_core_descriptor_capability_controls_are_separate_source_linked_evidence\nremaining_gap=exact_resource_version_slot_sampler_creation_binding_observation\nOpenGL_vendor_parity=UNKNOWN\n",c.label(),c.output_side(),c.output_side(),actual.len(),renderer.source_upload_count()).as_bytes())?;
        if actual.len() != expected.len() || !alpha || (controlled && difference > bound) {
            return Err(format!(
                "{} failed fixed control; bytes retained; stop further driver calls",
                c.label()
            ));
        }
        counts[match c.mode {
            Mode::Producer => 0,
            Mode::Linear1 => 1,
            Mode::Local8 => 2,
        }] += 1;
    }
    assert_eq!(counts, [2, 2, 2]);
    controls::write_new(&root.join("complete.txt"),b"Two exact producer captures and two independent linear1 affine gates passed; two same-device production local8 captures retained WITHOUT anisotropy numerical quality threshold. Exact runtime slot sampler observation remains uncovered.\n")
}
