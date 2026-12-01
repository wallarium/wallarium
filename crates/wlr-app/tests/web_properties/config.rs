//! CPU-only configuration controls; dummy resources are never executed or loaded.

use super::*;
use serde_json::json;
use std::{
    collections::BTreeMap,
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

static NEXT: AtomicU64 = AtomicU64::new(0);
struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "wlr-app-web-properties-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        Self(root)
    }
    fn config(&self) -> wlr_web::CefConfig {
        let helper = self.0.join("inert-helper");
        fs::write(&helper, b"INERT CPU fixture; never execute").unwrap();
        let runtime = self.0.join("runtime");
        fs::create_dir_all(runtime.join("locales")).unwrap();
        for name in [
            "libcef.so",
            "icudtl.dat",
            "resources.pak",
            "chrome_100_percent.pak",
            "chrome_200_percent.pak",
            "v8_context_snapshot.bin",
            "locales/en-US.pak",
        ] {
            fs::write(runtime.join(name), b"INERT CPU fixture; never load").unwrap();
        }
        wlr_web::CefConfig::new(&helper, &runtime).unwrap()
    }
    fn project(&self, properties: serde_json::Value) -> wlr_content::ResolvedProject {
        let root = self.0.join("project");
        fs::create_dir(&root).unwrap();
        fs::write(
            root.join("project.json"),
            serde_json::to_vec(&json!({"type":"web","file":"index.html",
            "general":{"properties":properties}}))
            .unwrap(),
        )
        .unwrap();
        wlr_content::resolve_project(&root, &BTreeMap::new()).unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn authored_defaults_missing_null_numeric_bool_and_empty_files_reach_config_projection() {
    let fixture = Fixture::new();
    let resolved = fixture.project(json!({"toggle":{"type":"bool","value":1},
        "missing":{"type":"slider"},"null":{"value":null},
        "file":{"type":"file","value":""},"color":{"type":"color","value":"0.1 0.2 0.3"}}));
    let original = resolved.properties();
    assert_eq!(original.definitions()["toggle"].value(), Some(&json!(1)));
    assert_eq!(original.definitions()["missing"].value(), None);
    assert_eq!(
        original.definitions()["null"].value(),
        Some(&serde_json::Value::Null)
    );
    configure(fixture.config(), &resolved).unwrap();
}

#[test]
fn actual_app_projection_refuses_nonempty_file_before_any_helper_or_gpu_launch() {
    let fixture = Fixture::new();
    let resolved = fixture.project(json!({"file":{"type":"file","value":"files/authored.png"}}));
    let files = resolved.base_root().join("files");
    fs::create_dir(&files).unwrap();
    // A real decodable file at the base path cannot grant preset authority.
    image::RgbaImage::from_pixel(1, 1, image::Rgba([19, 37, 73, 255]))
        .save(files.join("authored.png"))
        .unwrap();
    assert!(resolved.import_origins().is_empty());
    assert!(resolved.value_import_origin("file").is_none());
    let error = configure(fixture.config(), &resolved)
        .expect_err("a base/default file has no winning preset import authority");
    assert!(
        matches!(
            error.downcast_ref::<wlr_web::WebError>(),
            Some(wlr_web::WebError::Unsupported(
                "nonempty file property requires its winning preset import origin"
            ))
        ),
        "expected the exact authority refusal before helper/GPU launch: {error:#}"
    );
}
