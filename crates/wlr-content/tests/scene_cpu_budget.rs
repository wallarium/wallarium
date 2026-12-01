//! Trusted budget boundary; no GPU or shader worker is needed.
#[path = "support/shader_host.rs"]
mod shader_host;
use wlr_content::{ContentError, SceneCpuBudget};
#[path = "support/particle.rs"]
mod fixture;

fn tex(width: u32, height: u32, pixels: bool) -> Vec<u8> {
    let mut bytes = b"TEXV0005\0TEXI0001\0".to_vec();
    for n in [0u32, 2, width, height, width, height, 0] {
        bytes.extend_from_slice(&n.to_le_bytes());
    }
    bytes.extend_from_slice(b"TEXB0001\0");
    let count = width.checked_mul(height).unwrap().checked_mul(4).unwrap();
    for n in [1u32, 1, width, height, count] {
        bytes.extend_from_slice(&n.to_le_bytes());
    }
    if pixels {
        bytes.resize(bytes.len() + count as usize, 127);
    }
    bytes
}

#[test]
fn trusted_budget_validates_without_assets_and_keeps_default_and_other_limits() {
    assert_eq!(SceneCpuBudget::default().bytes(), 512 << 20);
    assert_eq!(
        SceneCpuBudget::default().bytes(),
        wlr_content::Limits::default().scene_decoded_bytes
    );
    assert_eq!(SceneCpuBudget::from_mib(1).unwrap().bytes(), 1 << 20);
    assert_eq!(SceneCpuBudget::from_mib(512).unwrap().bytes(), 512 << 20);
    assert_eq!(SceneCpuBudget::from_mib(1024).unwrap().bytes(), 1024 << 20);
    for invalid in [0, 1025, u64::MAX] {
        assert!(
            matches!(SceneCpuBudget::from_mib(invalid),Err(ContentError::Invalid{asset,..}) if asset=="scene CPU budget")
        );
    }
    // Checked, private policy construction precedes any project/asset read.
    let f = fixture::Fixture::new();
    f.scene(serde_json::json!([{"image":"models/base.json","size":"2 2"}]));
    let metadata = wlr_content::load_project(&f.0).unwrap();
    // Header only: do not allocate256MiB to prove the independent128MiB asset cap.
    f.write("materials/original.tex", &tex(8192, 8192, false));
    for result in [
        wlr_content::load_scene(&f.0, None),
        wlr_content::load_scene_from_project_with_budget(
            &f.0,
            None,
            &metadata,
            SceneCpuBudget::from_mib(512).unwrap(),
            None,
        ),
    ] {
        assert!(
            matches!(result,Err(ContentError::Invalid{asset,reason}) if asset=="materials/original.tex" && reason.contains("decoded") && reason.contains("134217728"))
        );
    }
    // Cancellation wins before the malformed scene would be read under the larger policy.
    f.write("scene.json", b"not json");
    let options = wlr_content::SceneLoadOptions {
        shader_host: &shader_host::NoCompile,
        deadline: std::time::Instant::now() + std::time::Duration::from_secs(30),
        cancel: &(|| true),
    };
    assert!(
        matches!(wlr_content::load_scene_from_project_with_budget(&f.0,None,&metadata,SceneCpuBudget::from_mib(512).unwrap(),Some(&options)),Err(ContentError::Invalid{reason,..}) if reason=="scene preparation cancelled")
    );
}

#[test]
fn explicit_tiny_budget_refuses_then_exact_sufficient_policy_retains_all_pixels() {
    let f = fixture::Fixture::new();
    f.scene(serde_json::json!([{"image":"models/base.json","size":"2 2"}]));
    // One valid1,050,624-byte RGBA buffer, just2048 bytes beyond1MiB.
    let bytes = tex(512, 513, true);
    f.write("materials/original.tex", &bytes);
    let metadata = wlr_content::load_project(&f.0).unwrap();
    let error = wlr_content::load_scene_from_project_with_budget(
        &f.0,
        None,
        &metadata,
        SceneCpuBudget::from_mib(1).unwrap(),
        None,
    )
    .unwrap_err();
    assert!(
        matches!(error,ContentError::Invalid{asset,reason} if asset=="materials/original.tex" && reason.contains("1050624") && reason.contains("1048576"))
    );
    let scene = wlr_content::load_scene_from_project_with_budget(
        &f.0,
        None,
        &metadata,
        SceneCpuBudget::from_mib(2).unwrap(),
        None,
    )
    .unwrap();
    let wlr_content::ImageSource::Texture(image) = &scene.images[0].source else {
        panic!("same ordinary source ownership")
    };
    assert_eq!([image.width, image.height], [512, 513]);
    assert_eq!(image.rgba.len(), 1_050_624);
    assert!(image.rgba.iter().all(|&byte| byte == 127));
    // Existing public wrapper keeps its256MiB default instead of adopting explicit1MiB.
    let default = wlr_content::load_scene(&f.0, None).unwrap();
    let wlr_content::ImageSource::Texture(original) = &default.images[0].source else {
        panic!("default source")
    };
    assert_eq!(original.rgba, image.rgba);
}
