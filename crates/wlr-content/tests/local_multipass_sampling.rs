//! Driver-free preregistration plus explicitly appointed real-loader controls.
#![cfg(target_os = "linux")]
#[path = "support/local_multipass_sampling.rs"]
pub mod controls;
#[path = "support/shader_host.rs"]
mod shader_host;
use controls::{Case, Family, Mode};
#[test]
fn affine_literals_and_decisive_wrong_filter_counterparts_are_fixed_before_load() {
    let l = Case {
        family: Family::L,
        mode: Mode::Linear1,
    };
    assert_eq!(
        l.expected(),
        [
            36, 60, 60, 255, 44, 64, 66, 255, 40, 68, 66, 255, 48, 72, 72, 255
        ]
    );
    assert_eq!(&l.pattern()[0..4], &[16, 24, 32, 255]);
    assert_eq!(&l.pattern()[252..256], &[128, 136, 144, 255]);
    // Nearest at t=(1.25,2.25) selects texel(1,2), not ideal bilinear.
    assert!(controls::difference(&l.expected()[0..4], &[32, 56, 56, 255]) > 1);
    let a = Case {
        family: Family::A,
        mode: Mode::Linear1,
    };
    let expected = a.expected();
    for (j, p) in [
        [0, 16, 32, 255],
        [60, 32, 128, 255],
        [120, 48, 224, 255],
        [180, 64, 128, 255],
    ]
    .iter()
    .enumerate()
    {
        assert_eq!(&expected[j * 16..j * 16 + 16], &p.repeat(4));
    }
    // Wrong untransformed/nearest stripe: row1 would never be (60,32,128).
    assert!(controls::difference(&expected[16..20], &[0, 16, 224, 255]) > 1);
    assert_eq!(a.pattern().len(), 64 * 64 * 4);
    for family in [Family::L, Family::A] {
        let c = Case {
            family,
            mode: Mode::Local8,
        };
        assert_eq!(
            c.expected(),
            Case {
                family,
                mode: Mode::Linear1
            }
            .expected()
        );
    }
    // The reference is recorded for8, NEVER a numerical quality gate for8.
    assert_eq!(controls::cases().len(), 6);
}
#[test]
#[ignore = "ENV CPU only: new WLR_MULTIPASS_SAMPLING_OUT; first-party fixtures compile in-process; external120s bound"]
fn real_loader_distinguishes_ordinary_linear1_and_named_local8_versions() -> Result<(), String> {
    let root = controls::output_environment()?;
    controls::directory(&root)?;
    let deadline = controls::deadline();
    for case in controls::cases() {
        controls::check(deadline)?;
        let dir = root.join(case.label());
        let fixture = controls::Fixture::at(dir, case)?;
        controls::write_new(
            &fixture.root.join("expected-before-load.rgba"),
            &case.expected(),
        )?;
        let scene = fixture
            .load(&shader_host::InProcess, deadline)
            .map_err(|e| e.to_string())?;
        let plan = controls::verify_scene(case, &scene);
        controls::write_new(&fixture.root.join("loaded-plan.txt"), plan.as_bytes())?;
    }
    Ok(())
}
