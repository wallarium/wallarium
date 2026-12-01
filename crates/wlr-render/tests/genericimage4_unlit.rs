//! Original unlit raw observers and final-over-clear, with separate firstparty packing controls.
#![cfg(target_os = "linux")]
#[path = "../../wlr-shader-worker/tests/support/genericimage4_unlit.rs"]
pub mod controls;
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
#[test]
#[ignore = "Root/ENV GPU appointment only; matched worker + WLR_GENERIC4_SHARED_ASSETS + fresh WLR_GENERIC4_PROOF_OUT; external120s/sampleRSS2GiB guard and boundedcleanup; no compilerAS profile"]
fn original_generic4_raw_rgb_alpha_observers_final_over_clear_and_separate_opacity_packing()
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
    let mut captures = 0;
    for p in &suite.prepared {
        controls::check(suite.deadline)?;
        suite.env.verify()?;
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
        for time in controls::TIMES {
            controls::check(suite.deadline)?;
            suite.env.verify()?;
            p.fixture.verify()?;
            let actual = match renderer.capture(&gpu, [2, 2], time, 0) {
                Ok(bytes) => bytes,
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
            // Retain actual before admission; opaque observers expose raw channels honestly.
            controls::write_new(
                &p.fixture
                    .root
                    .join(format!("capture-{}.rgba", time.as_secs())),
                &actual,
            )?;
            let expected = p.case.expected();
            let diff = controls::difference(&actual, &expected);
            let alpha_exact = actual.as_chunks::<4>().0.iter().all(|p| p[3] == 255);
            let uploads = renderer.source_upload_count();
            let stable = uploads == Some(1) && !renderer.has_animated_images();
            suite.env.verify()?;
            p.fixture.verify()?;
            controls::write_new(&p.fixture.root.join(format!("metrics-{}.txt",time.as_secs())),format!("case={} source={} observation={:?} active_seconds={} expected_sha256={} max_allRGBA_LSB={diff} boundRGB=1 alpha255exact={alpha_exact} source_upload_count={uploads:?} expected_static_uploads=1 stable={stable}\noriginalOpacityConsumer=NONE packingControlDistinct=true sixfullscenes=UNKNOWN format4=NOT_TESTED\n",p.case.label,if p.case.original(){"ORIGINAL_SHARED_GENERICIMAGE4"}else{"FIRSTPARTY_PACKING_CONTROL_NOT_ORIGINAL_SHADER"},p.case.view,time.as_secs(),p.case.expected_sha()).as_bytes())?;
            if actual.len() != 16 || diff > 1 || !alpha_exact || !stable {
                return Err(format!(
                    "{} @{} failed; remaining driver calls NOT_RUN; capture retained",
                    p.case.label,
                    time.as_secs()
                ));
            }
            captures += 1;
        }
    }
    assert_eq!(captures, 16);
    controls::write_new(&suite.root.join("complete.txt"),b"12 original-source captures plus4 distinct firstparty packing captures passed preregistered1LSB/exactopaquealpha at t0/t2. No full-six-scene/TEX4/lighting/Windows parity/performance claim.\n")
}
