//! Fixed unlit shader equations, separate builtin control, and public-loader metadata.
#![cfg(target_os = "linux")]
#[path = "support/genericimage4_unlit.rs"]
pub mod controls;
use controls::{Case, View};
use sha2::{Digest, Sha256};
fn quantize(x: f64) -> u8 {
    x.clamp(0.0, 255.0).round() as u8
}
#[test]
fn original_raw_and_final_literals_are_pinned_independently_before_load() {
    let mut raw = [0u8; 16];
    let mut final_rgba = [0u8; 16];
    for i in 0..4 {
        for (c, scale) in [0.5, 0.75, 0.25, 0.5].into_iter().enumerate() {
            raw[i * 4 + c] = quantize(f64::from(controls::INPUT[i * 4 + c]) * scale);
        }
        let a = f64::from(raw[i * 4 + 3]) / 255.0;
        for (c, bg) in [32.0, 64.0, 96.0].into_iter().enumerate() {
            final_rgba[i * 4 + c] = quantize(f64::from(raw[i * 4 + c]) * a + bg * (1.0 - a));
        }
        final_rgba[i * 4 + 3] = 255;
    }
    assert_eq!(raw, controls::RAW);
    assert_eq!(final_rgba, controls::FINAL);
    for case in controls::cases() {
        assert_eq!(
            format!("{:x}", Sha256::digest(case.expected())),
            case.expected_sha()
        );
    }
    assert_eq!(
        controls::CARD,
        "f59f26c85a5eb78c4e3af0a412c655a141cf3e4ec253ba33e98274a749f75979"
    );
}
#[test]
fn opacity_is_unread_by_original_but_independently_packed_by_firstparty_control() {
    for view in [View::Final, View::Rgb, View::Alpha] {
        let a = Case {
            label: "ordinary-literal-only",
            opacity: 0.25,
            view,
        };
        let b = Case { opacity: 0.75, ..a };
        assert_eq!(
            a.expected(),
            b.expected(),
            "original source has no g_Alpha consumer"
        );
    }
    let a = Case {
        label: "separate-packing",
        opacity: 0.25,
        view: View::PackingAlpha,
    };
    let b = Case { opacity: 0.75, ..a };
    assert_eq!(
        a.expected(),
        [
            16, 16, 16, 255, 20, 20, 20, 255, 24, 24, 24, 255, 28, 28, 28, 255
        ]
    );
    assert_eq!(
        b.expected(),
        [
            48, 48, 48, 255, 60, 60, 60, 255, 72, 72, 72, 255, 84, 84, 84, 255
        ]
    );
    assert!(controls::difference(&a.expected(), &b.expected()) >= 32);
    let wrong_alpha = [32, 40, 48, 56];
    assert!((0..4).all(|i| controls::RAW[i * 4 + 3].abs_diff(wrong_alpha[i]) >= 32));
    assert!(controls::difference(&controls::FINAL, &controls::WRONG_EXTRA_OPACITY) >= 8);
}
#[test]
fn source_pin_inventory_is_original_shared_stages_not_the_packing_control() {
    assert_eq!(controls::PINS.len(), 7);
    assert_eq!(
        controls::PINS
            .iter()
            .filter(|p| p.path.ends_with(".vert"))
            .count(),
        1
    );
    assert_eq!(
        controls::PINS
            .iter()
            .filter(|p| p.path.ends_with(".frag"))
            .count(),
        1
    );
    for p in &controls::PINS {
        assert_eq!(p.sha.len(), 64);
        assert!(p.sha.bytes().all(|b| b.is_ascii_hexdigit()));
        assert!(p.bytes > 0 && p.bytes <= 32768);
        assert!(!p.path.contains("proof_separate_packing"));
    }
}
#[test]
#[ignore = "CPU-only Root/ENV appointment: freshly matched trusted worker, exact original shared shaders, fresh absolute WLR_GENERIC4_PROOF_OUT"]
fn public_loader_prepares_original_unlit_and_separate_packing_metadata_cpu_only()
-> Result<(), String> {
    let suite = controls::prepare()?;
    controls::check(suite.deadline)?;
    suite.env.verify()?;
    assert_eq!(suite.prepared.len(), 8);
    controls::write_new(&suite.root.join("cpu-only-complete.txt"),b"8 public-loader Scenes prepared; original7-source closure/actualsamplers/per-fieldplan/Color4 and opacity checked. GPU NOT_RUN. No sixfullscene claim.\n")
}

#[test]
fn original_variant_rejects_forced_zero_and_missing_or_nonzero_discovery() {
    use std::collections::BTreeMap;
    let defaults = BTreeMap::from([("LIGHTING".into(), 0), ("REFLECTION".into(), 0)]);
    controls::verify_original_variant(&BTreeMap::new(), &defaults).unwrap();
    for name in ["LIGHTING", "REFLECTION"] {
        let forced = BTreeMap::from([(name.into(), 0)]);
        for wrong in [None, Some(1)] {
            // Copying this tiny test metadata map creates independent negative inputs.
            let mut discovered = defaults.clone();
            if let Some(value) = wrong {
                discovered.insert(name.into(), value);
            } else {
                discovered.remove(name);
            }
            let error = controls::verify_original_variant(&forced, &discovered).unwrap_err();
            assert!(error.contains("empty explicit combos"));
            let error =
                controls::verify_original_variant(&BTreeMap::new(), &discovered).unwrap_err();
            let expected = format!("discovered default {name}");
            assert!(error.contains(expected.as_str()));
        }
        let error = controls::verify_original_variant(&forced, &defaults).unwrap_err();
        assert!(
            error.contains("empty explicit combos"),
            "even a matching default cannot legitimize a forced override"
        );
    }
}
