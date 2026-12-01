//! Actual config/update/LaunchRecipe ownership, without launching a process.
use super::*;
use crate::cef_preset_fixture::Fixture;
use serde_json::{Value, json};
fn config() -> CefConfig {
    CefConfig {
        helper: "never-executed".into(),
        runtime: "never-loaded".into(),
        lifetime: CefLifetime::Continuous,
        timezone: "UTC".into(),
        local_audio: false,
        frame_rate: 30,
        properties: None,
        hardware: None,
        gpu_frames: GpuFrameConfig::default(),
        tools: crate::cef_tools::CefTools::unexecuted(),
        injected_fault: None,
        contained_service: false,
        contained_parent: None,
    }
}
#[test]
fn resolved_config_scalar_update_and_recovery_retain_exact_capabilities() {
    let fixture = Fixture::new();
    let resolved = fixture.resolve(json!({}), json!({"picture":"files/same.png","flag":true}));
    assert!(
        config()
            .with_user_properties(resolved.properties())
            .is_err()
    );
    let configured = config().with_resolved_user_properties(&resolved).unwrap();
    let retained = configured.properties.as_ref().unwrap();
    let before: Value = serde_json::from_slice(retained.snapshot.bytes()).unwrap();
    let changed = fixture.resolve(json!({}), json!({"picture":"files/same.png","flag":false}));
    let updated = retained.updated(changed.properties()).unwrap().unwrap();
    let after: Value = serde_json::from_slice(updated.snapshot.bytes()).unwrap();
    assert_eq!(after["picture"], before["picture"]);
    assert_eq!(after["flag"]["value"], false);
    assert_eq!(updated.revision, 2);
    assert!(updated.updated(changed.properties()).unwrap().is_none());
    std::fs::write(
        fixture.outer.join("files/another.png"),
        Fixture::png([1, 2, 3, 255]),
    )
    .unwrap();
    let denied = fixture.resolve(
        json!({}),
        json!({"picture":"files/another.png","flag":false}),
    );
    assert!(
        retained.updated(denied.properties()).is_err(),
        "snapshot alone never opens even an available file"
    );
    assert_eq!(retained.revision, 1);
    assert_eq!(
        serde_json::from_slice::<Value>(retained.snapshot.bytes()).unwrap(),
        before
    );
    let argument = retained.snapshot.imports().unwrap().argument().unwrap();
    let recipe = LaunchRecipe {
        instance: crate::CefSessionInstance::fresh().unwrap(),
        config: configured.clone(),
        root: std::sync::Arc::new(File::open(&fixture.base).unwrap()),
        entry: "index.html".into(),
        pointer_ordinal: 0,
    };
    let recovered = recipe.clone();
    assert!(std::sync::Arc::ptr_eq(
        &recipe.config.properties.as_ref().unwrap().snapshot,
        &recovered.config.properties.as_ref().unwrap().snapshot
    ));
    drop(recipe);
    drop(configured);
    drop(resolved);
    drop(changed);
    std::fs::remove_file(fixture.outer.join("files/same.png")).unwrap();
    let imports = recovered
        .config
        .properties
        .as_ref()
        .unwrap()
        .snapshot
        .imports()
        .unwrap();
    assert_eq!(imports.argument().as_deref(), Some(argument.as_str()));
    let mounted = imports.mounted().unwrap();
    let url = before["picture"]["value"].as_str().unwrap();
    assert_eq!(
        mounted.read(&url[1..]).unwrap().unwrap(),
        Fixture::png([17, 101, 231, 255]),
        "owned inode survives source unlink and config/recovery sharing"
    );
}
#[test]
fn import_count_retained_bytes_and_argument_bounds_are_explicit() {
    let fixture = Fixture::new();
    let schema: serde_json::Map<_, _> = (0..33)
        .map(|i| (format!("file{i:02}"), json!({"type":"file","value":""})))
        .collect();
    fixture.schema(Value::Object(schema));
    let values = |count: usize| {
        Value::Object(
            (0..count)
                .map(|i| (format!("file{i:02}"), json!("files/same.png")))
                .collect(),
        )
    };
    let bounded = fixture.resolve(json!({}), values(32));
    let configured = config().with_resolved_user_properties(&bounded).unwrap();
    assert_eq!(
        configured
            .properties
            .as_ref()
            .unwrap()
            .snapshot
            .imports()
            .unwrap()
            .files()
            .len(),
        32
    );
    assert!(
        config()
            .with_resolved_user_properties(&fixture.resolve(json!({}), values(33)))
            .is_err()
    );
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(fixture.outer.join("files/same.png"))
        .unwrap();
    file.set_len(4 * 1024 * 1024).unwrap();
    assert!(
        config()
            .with_resolved_user_properties(&fixture.resolve(json!({}), values(9)))
            .is_err(),
        "9*4MiB exceeds retained32MiB"
    );
    use crate::cef_imports::MountedImports;
    assert!(MountedImports::from_arguments(&[]).unwrap().is_none());
    for args in [
        vec!["--wlr-imports=x:1".into()],
        vec![format!("--wlr-imports={}:01", "a".repeat(32))],
        vec![format!("--wlr-imports={}:+1", "a".repeat(32))],
        vec![format!("--wlr-imports={}:0", "a".repeat(32))],
        vec![format!("--wlr-imports={}:33", "a".repeat(32))],
        vec!["--wlr-imports=too:many:fields".into()],
        vec![
            format!("--wlr-imports={}:1", "a".repeat(32)),
            format!("--wlr-imports={}:1", "a".repeat(32)),
        ],
    ] {
        assert!(MountedImports::from_arguments(&args).is_err());
    }
}
