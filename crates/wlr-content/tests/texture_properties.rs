//! User texture keys never become literal asset paths.
use serde_json::json;
use std::{
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};
use wlr_content::{ContentError, load_scene};
static NEXT: AtomicU64 = AtomicU64::new(0);
struct Fixture(PathBuf);
impl Fixture {
    fn new(value: serde_json::Value) -> Self {
        let root = std::env::temp_dir().join(format!(
            "wlr-texture-property-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&root).unwrap();
        let f = Self(root);
        for n in ["models", "materials", "shaders"] {
            std::fs::create_dir(f.0.join(n)).unwrap();
        }
        f.write("project.json",&serde_json::to_vec(&json!({"type":"scene","file":"scene.json","general":{"properties":{"picture":{"type":"scenetexture","value":value}}}})).unwrap());
        f.write("scene.json",br#"{"general":{"orthogonalprojection":{"width":32,"height":16}},"objects":[{"image":"models/image.json"}]}"#);
        f.write(
            "models/image.json",
            br#"{"material":"materials/image.json"}"#,
        );
        f.write("materials/image.json",br#"{"passes":[{"shader":"genericimage2","blending":"translucent","textures":["original"],"usertextures":["picture"]}]}"#);
        f.write(
            "shaders/genericimage2.vert",
            include_bytes!("../src/shader/reference/genericimage2.vert"),
        );
        f.write(
            "shaders/genericimage2.frag",
            include_bytes!("../src/shader/reference/genericimage2.frag"),
        );
        f.texture("original", [11, 22, 33, 255]);
        f.texture("picture", [91, 82, 73, 255]);
        f
    }
    fn write(&self, name: &str, data: &[u8]) {
        std::fs::write(self.0.join(name), data).unwrap();
    }
    fn texture(&self, name: &str, color: [u8; 4]) {
        let mut bytes = b"TEXV0005\0TEXI0001\0".to_vec();
        for n in [0u32, 2, 2, 2, 2, 2, 0] {
            bytes.extend_from_slice(&n.to_le_bytes());
        }
        bytes.extend_from_slice(b"TEXB0001\0");
        for n in [1u32, 1, 2, 2, 16] {
            bytes.extend_from_slice(&n.to_le_bytes());
        }
        bytes.extend_from_slice(&color.repeat(4));
        self.write(&format!("materials/{name}.tex"), &bytes);
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
#[test]
fn declared_empty_replacement_keeps_authored_pixels_despite_property_named_decoy() {
    let f = Fixture::new(json!(""));
    let scene = load_scene(&f.0, None).unwrap();
    assert_eq!(
        scene.images[0].source.as_texture().unwrap().rgba,
        [11, 22, 33, 255].repeat(4)
    );
    std::fs::remove_file(f.0.join("materials/original.tex")).unwrap();
    assert!(
        matches!(load_scene(&f.0,None),Err(ContentError::Invalid{asset,..}) if asset=="materials/original.tex"),
        "decoy must not satisfy required ordinary asset"
    );
}
#[test]
fn nonempty_or_undefined_property_refuses_before_literal_property_key_lookup() {
    for value in [serde_json::Value::Null, json!(17)] {
        let f = Fixture::new(value);
        std::fs::remove_file(f.0.join("materials/original.tex")).unwrap();
        assert!(
            matches!(load_scene(&f.0,None),Err(ContentError::Unsupported{asset,feature}) if asset=="materials/image.json" && feature.contains("scene_texture")),
            "no same-named literal TEX fallback"
        );
    }
}

#[test]
fn nonempty_without_resolved_origin_refuses_without_reading_original_tex() {
    let f = Fixture::new(json!("files/replacement.png"));
    f.write("scene.json",br#"{"general":{"orthogonalprojection":{"width":32,"height":16}},"objects":[{"image":"models/image.json","size":[2,2]}]}"#);
    std::fs::remove_file(f.0.join("materials/original.tex")).unwrap();
    assert!(
        matches!(load_scene(&f.0,None),Err(ContentError::Unsupported{asset,feature}) if asset=="files/replacement.png" && feature=="scene texture import requires retained ResolvedProject")
    );
}

/// 2866203962 shape: `usertextures` names a key the project never declares
/// (the property was removed). No value can exist, so the authored slot stays.
#[test]
fn undeclared_property_key_keeps_authored_pixels() {
    let f = Fixture::new(json!(""));
    f.write(
        "project.json",
        &serde_json::to_vec(&json!({"type":"scene","file":"scene.json","general":{"properties":{"other":{"type":"bool","value":true}}}})).unwrap(),
    );
    let scene = load_scene(&f.0, None).unwrap();
    assert_eq!(
        scene.images[0].source.as_texture().unwrap().rgba,
        [11, 22, 33, 255].repeat(4)
    );
    // The key is never a literal TEX name: without the authored texture the
    // same-named decoy does not stand in.
    std::fs::remove_file(f.0.join("materials/original.tex")).unwrap();
    assert!(
        matches!(load_scene(&f.0,None),Err(ContentError::Invalid{asset,..}) if asset=="materials/original.tex")
    );
    // A declared key of another type is still refused.
    f.write(
        "project.json",
        &serde_json::to_vec(&json!({"type":"scene","file":"scene.json","general":{"properties":{"picture":{"type":"file","value":""}}}})).unwrap(),
    );
    assert!(
        matches!(load_scene(&f.0,None),Err(ContentError::Unsupported{feature,..}) if feature.contains("scenetexture"))
    );
}
