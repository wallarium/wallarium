//! Independent source/formula controls, with original assets read only by appointed selectors.
#![cfg(target_os = "linux")]
#[path = "support/local_multipass_formula.rs"]
pub mod controls;
use sha2::{Digest, Sha256};
use std::time::Duration;

#[test]
fn formula_pixels_are_independently_pinned_before_any_loader_or_gpu() {
    let cases = controls::cases();
    assert_eq!(cases.len(), 32);
    assert_eq!(cases.iter().filter(|c| !c.local8_observation).count(), 30);
    let mut controlled = 0;
    let mut observed = 0;
    for c in &cases {
        for &t in c.times() {
            let bytes = c.expected(t);
            assert_eq!(bytes.len(), (c.extent()[0] * c.extent()[1] * 4) as usize);
            assert!(bytes.as_chunks::<4>().0.iter().all(|p| p[3] == 255));
            assert_eq!(
                format!("{:x}", Sha256::digest(&bytes)),
                c.expected_sha256(t),
                "{} @{}",
                c.label,
                t.as_secs()
            );
            if c.local8_observation {
                observed += 1
            } else {
                controlled += 1
            }
        }
    }
    assert_eq!((controlled, observed), (34, 4));
    assert_eq!(
        controls::ORACLE,
        "296305834dfbd7cfad0b0c94343de382969f514a38bdbe05737c03d2eaf9e62d"
    );
}
fn named(label: &str, t: Duration) -> Vec<u8> {
    controls::cases()
        .into_iter()
        .find(|c| c.label == label)
        .expect("preregistered case")
        .expected(t)
}
#[test]
fn decisive_swizzle_time_kernel_and_combine_counterparts_are_separated() {
    let t2 = named("d2-new-alpha", Duration::from_secs(2));
    assert_eq!(
        t2,
        [
            47, 47, 47, 255, 61, 61, 61, 255, 47, 47, 47, 255, 61, 61, 61, 255
        ]
    );
    let wrong = [
        46, 46, 46, 255, 61, 61, 61, 255, 79, 79, 79, 255, 106, 106, 106, 255,
    ];
    assert_eq!(controls::difference(&t2, &wrong), 45);
    assert_eq!(
        controls::difference(&t2, &named("d2-new-alpha", Duration::ZERO)),
        20
    );
    assert_eq!(
        named("d2-new-rgb", Duration::ZERO),
        named("d2-new-rgb", Duration::from_secs(2))
    );
    for (name, x, xy, scaled) in [
        ("old", [43, 54, 126], [7, 12, 63], 83),
        ("new", [50, 54, 126], [10, 12, 63], 70),
    ] {
        for k in 0..3 {
            for (axis, value) in [("x", x[k]), ("xy", xy[k])] {
                let p = named(&format!("g-{name}-k{k}-{axis}"), Duration::ZERO);
                assert_eq!(
                    &p[(8 * 17 + 8) * 4..(8 * 17 + 8) * 4 + 4],
                    &[value, value, value, 255]
                );
            }
        }
        let p = named(&format!("g-{name}-k1-scale07-x"), Duration::ZERO);
        assert_eq!(p[(8 * 17 + 8) * 4], scaled);
    }
    let old_scaled = named("g-old-k1-scale07-x", Duration::ZERO);
    let new_scaled = named("g-new-k1-scale07-x", Duration::ZERO);
    assert_eq!(
        old_scaled[(8 * 17 + 8) * 4].abs_diff(new_scaled[(8 * 17 + 8) * 4]),
        13
    );
    assert!(controls::difference(&old_scaled, &new_scaled) > 1);
    assert!(
        controls::difference(
            &named("b-blur-rgb", Duration::ZERO),
            &[32, 64, 128, 255].repeat(4)
        ) > 1
    );
    assert!(
        controls::difference(
            &named("b-blur-rgb", Duration::ZERO),
            &[224, 160, 32, 255].repeat(4)
        ) > 1
    );
    assert_eq!(
        named("b-blur-alpha", Duration::ZERO),
        [160, 160, 160, 255].repeat(4)
    );
    assert_eq!(
        controls::difference(
            &named("s-old-rgb", Duration::ZERO),
            &[114, 153, 255, 255].repeat(4)
        ),
        19
    );
}
#[test]
fn every_original_material_stage_and_include_has_a_pinned_origin() {
    for c in controls::cases() {
        for material in c.original_materials() {
            let pins = controls::source_pins(&c, material);
            assert!(
                pins.iter()
                    .any(|p| p.path == material && p.origin == "package")
            );
            assert!(pins.iter().any(|p| p.path.ends_with(".vert")));
            assert!(pins.iter().any(|p| p.path.ends_with(".frag")));
            for p in &pins {
                assert_eq!(p.sha.len(), 64);
                assert!(p.sha.bytes().all(|b| b.is_ascii_hexdigit()));
                assert!(p.bytes > 0);
                assert!(matches!(p.origin, "package" | "shared"));
            }
            assert_eq!(
                pins.iter()
                    .map(|p| p.path)
                    .collect::<std::collections::BTreeSet<_>>()
                    .len(),
                pins.len()
            );
        }
    }
}
#[test]
#[ignore = "CPU-only: exact appointed worker, three selected original package paths/shared root, and fresh WLR_MULTIPASS_FORMULA_OUT required"]
fn prepare_original_closures_sampler1_and_production8_metadata_cpu_only() -> Result<(), String> {
    let suite = controls::prepare()?;
    controls::check(suite.deadline)?;
    assert_eq!(suite.prepared.len(), 32);
    controls::write_new(&suite.root.join("cpu-only-complete.txt"),b"32 firstparty Scenes prepared; exact original material/stage/include hashes and sampler metadata checked. GPU NOT_RUN. No whole-family/corpus claim.\n")
}

#[test]
fn production_local8_observer_refuses_ingress_v0_even_with_valid_clamp1_metadata() {
    use wlr_content::{
        LocalPass, LocalTargetId, PassContext, PassTexture, TextureAddress, TextureFilter,
        TextureSampling,
    };
    let sampling = TextureSampling {
        address: TextureAddress::ClampToEdge,
        mag: TextureFilter::Linear,
        min: TextureFilter::Linear,
        mip: TextureFilter::Linear,
    };
    let context = |draw| {
        PassContext::LocalEffect(LocalPass {
            scope: 0,
            draw,
            ingress_extent: [2, 2],
            output_sampling: sampling,
            pixel_quad: false,
        })
    };
    let input = |version, anisotropy| PassTexture::LocalTarget {
        id: LocalTargetId { scope: 0, version },
        extent: [2, 2],
        sampling,
        anisotropy,
    };
    let ingress = input(0, 1);
    let produced = input(1, 8);
    controls::verify_local8_role(context(0), Some(&ingress), [2, 2], 0).unwrap();
    controls::verify_local8_role(context(1), Some(&produced), [2, 2], 1).unwrap();
    let error = controls::verify_local8_role(context(1), Some(&ingress), [2, 2], 1).unwrap_err();
    assert!(error.contains("scope0/v1/aniso8"));
    assert!(
        controls::verify_local8_role(context(1), Some(&produced), [1, 1], 1)
            .unwrap_err()
            .contains("2x2 ingress/output")
    );
}
