//! Same-device L/A producer, linear1, and local8 captures.
#![cfg(target_os = "linux")]
#[path = "../../wlr-content/tests/support/local_multipass_sampling.rs"]
pub mod controls;
use controls::{Family, Mode};
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};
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
#[ignore = "Vulkan GPU and WLR_SHADER_WORKER"]
fn producer_exact_linear1_affine_literals_and_retained_local8_same_device() -> Result<(), String> {
    let worker = std::env::var_os("WLR_SHADER_WORKER")
        .map(PathBuf::from)
        .ok_or("WLR_SHADER_WORKER required")?;
    let dir = tempfile::TempDir::new().map_err(|error| error.to_string())?;
    let mut prepared = Vec::new();
    for case in controls::cases() {
        let fixture = controls::Fixture::at(dir.path().join(case.label()), case)?;
        let scene = fixture
            .load(
                &wlr_shader_worker::ShaderWorkerLauncher::new(&worker),
                Instant::now() + Duration::from_secs(90),
            )
            .map_err(|error| format!("{}: {error}", case.label()))?;
        controls::verify_scene(case, &scene);
        prepared.push((fixture, scene));
    }

    let gpu = Gpu::new(Gpu::instance(), None).map_err(|error| error.to_string())?;
    let mut counts = [0usize; 3];
    for (fixture, scene) in prepared {
        let case = fixture.case;
        let label = case.label();
        let mut renderer = SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm)
            .map_err(|error| format!("{label}: {error}"))?;
        let actual = renderer
            .capture(&gpu, [case.output_side(); 2], Duration::ZERO, 0)
            .map_err(|error| format!("{label}: {error}"))?;
        let expected = case.expected();
        let difference = controls::difference(&actual, &expected);
        let alpha = actual.as_chunks::<4>().0.iter().all(|p| p[3] == 255);
        let controlled = case.mode != Mode::Local8;
        let bound = if case.mode == Mode::Producer { 0 } else { 1 };
        if actual.len() != expected.len() || !alpha || (controlled && difference > bound) {
            return Err(format!(
                "{label}: captured {} bytes (expected {}), opaque={alpha}, RGBA difference={difference}",
                actual.len(),
                expected.len(),
            ));
        }
        counts[match case.mode {
            Mode::Producer => 0,
            Mode::Linear1 => 1,
            Mode::Local8 => 2,
        }] += 1;
    }
    assert_eq!(counts, [2, 2, 2]);
    Ok(())
}
