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
#[ignore = "Root/ENV GPU appointment only; exact worker/packages/shared root; new WLR_MULTIPASS_FORMULA_OUT; external120s wall/sampled2GiB guard/bounded cleanup"]
fn original_downsample_cast_gaussian_combine_pixels_and_separate_local8_observations()
-> Result<(), String> {
    let suite = controls::prepare()?;
    controls::check(suite.deadline)?;
    let gpu = match Gpu::new(Gpu::instance(), None) {
        Ok(g) => g,
        Err(e) => {
            controls::write_new(
                &suite.root.join("first-driver-failure.txt"),
                e.to_string().as_bytes(),
            )?;
            return Err(e.to_string());
        }
    };
    controls::write_new(
        &suite.root.join("adapter.txt"),
        format!("{:#?}\n", gpu.adapter.get_info()).as_bytes(),
    )?;
    let mut controlled = 0;
    let mut observations = 0;
    for p in &suite.prepared {
        controls::check(suite.deadline)?;
        p.fixture.verify()?;
        let mut renderer = match SceneRenderer::new(&gpu, &p.scene, wgpu::TextureFormat::Rgba8Unorm)
        {
            Ok(r) => r,
            Err(e) => {
                controls::write_new(
                    &p.fixture.root.join("first-driver-prepare-failure.txt"),
                    e.to_string().as_bytes(),
                )?;
                return Err(e.to_string());
            }
        };
        let expected_uploads = match p.case.formula {
            controls::Formula::Downsample | controls::Formula::BlurCombine => 3,
            controls::Formula::ShineCombine => 2,
            _ => 1,
        };
        for &time in p.case.times() {
            controls::check(suite.deadline)?;
            let actual = match renderer.capture(&gpu, p.case.extent(), time, 0) {
                Ok(a) => a,
                Err(e) => {
                    controls::write_new(
                        &p.fixture
                            .root
                            .join(format!("first-driver-failure-{}.txt", time.as_secs())),
                        e.to_string().as_bytes(),
                    )?;
                    return Err(e.to_string());
                }
            };
            controls::write_new(
                &p.fixture
                    .root
                    .join(format!("capture-{}.rgba", time.as_secs())),
                &actual,
            )?;
            let reference = p.case.expected(time);
            let difference = controls::difference(&actual, &reference);
            let alpha_exact = actual.as_chunks::<4>().0.iter().all(|p| p[3] == 255);
            let uploads = renderer.source_upload_count();
            let source_stable =
                uploads == Some(expected_uploads) && !renderer.has_animated_images();
            p.fixture.verify()?;
            controls::write_new(&p.fixture.root.join(format!("metrics-{}.txt",time.as_secs())),format!("observation=public-opaque-{}-observer\nactive_seconds={}\nmode={}\nreference_sha256={}\nmax_allRGBA_LSB={difference}\ncontrolled_RGB_bound=1 observer_alpha255_exact={alpha_exact}\nsource_upload_count={uploads:?} expected={expected_uploads} stable_static={source_stable}\nproduction8_quality_admission=NONE vendor_parity=UNKNOWN transformed_L_A=NOT_COVERED\n",if p.case.observer==controls::Observer::Rgb{"RGB"}else{"A"},time.as_secs(),if p.case.local8_observation{"LOCAL8_RETAINED_OBSERVATION_NOT_NUMERIC_QUALITY_GATE"}else{"ORIGINAL_SHADER_CONTROLLED_LINEAR1"},p.case.expected_sha256(time)).as_bytes())?;
            if !alpha_exact
                || !source_stable
                || actual.len() != reference.len()
                || (!p.case.local8_observation && difference > 1)
            {
                return Err(format!(
                    "{} @{} failed; first failure stops remaining driver calls; capture retained",
                    p.case.label,
                    time.as_secs()
                ));
            }
            if p.case.local8_observation {
                observations += 1
            } else {
                controlled += 1
            }
        }
    }
    assert_eq!((controlled, observations), (34, 4));
    controls::write_new(&suite.root.join("complete.txt"),b"34 controlled original-source formula captures passed scoped1LSB/exactobserveralpha. Four local8 captures retained with NO numerical8 quality gate. No whole-shine/blur chain/corpus/anisotropic parity claim.\n")
}
