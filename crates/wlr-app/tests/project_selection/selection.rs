//! Production CLI/config selection controls; no CEF/GPU/native audio is opened.
use super::*;
use crate::config::Config;
use serde_json::json;
use std::{
    fs,
    os::unix::fs::DirBuilderExt,
    sync::atomic::{AtomicU64, Ordering},
};
static NEXT: AtomicU64 = AtomicU64::new(0);

struct Fixture {
    root: PathBuf,
    selected: PathBuf,
    base: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "wlr-app-preset-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        let base = root.join("base");
        let selected = root.join("selected");
        fs::create_dir(&base).unwrap();
        fs::create_dir(&selected).unwrap();
        fs::write(base.join("project.json"),serde_json::to_vec(&json!({"type":"web","file":"index.html","general":{"properties":{"flag":{"type":"bool","value":false},"raw":{"type":"slider","value":1}}}})).unwrap()).unwrap();
        fs::write(
            base.join("index.html"),
            b"<p>first party preset selection control</p>",
        )
        .unwrap();
        fs::write(
            selected.join("project.json"),
            br#"{"dependency":"base","preset":{"flag":true,"raw":null,"host_only":7}}"#,
        )
        .unwrap();
        Self {
            root,
            selected,
            base,
        }
    }
    fn config(&self) -> Config {
        Config::parse(&serde_json::to_vec(&json!({"version":11,"assignments":[{"output":"CPU-PRESET","project":self.selected,"dependencies":[["base",self.base]]}]})).unwrap()).unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn config_roundtrip_keeps_selected_preset_and_production_resolver_preserves_typed_values() {
    let fixture = Fixture::new();
    let config = fixture.config();
    let bytes = config.encode().unwrap();
    let restored = Config::parse(&bytes).unwrap();
    assert_eq!(restored, config);
    let assignment = &restored.assignments[0];
    assert_eq!(assignment.project, fixture.selected);
    let resolved = resolve(&assignment.project, &assignment.dependencies).unwrap();
    assert_eq!(resolved.base_root(), fixture.base.canonicalize().unwrap());
    assert_eq!(resolved.project().kind(), wlr_content::ProjectKind::Web);
    assert_eq!(
        resolved.properties().definitions()["flag"].value(),
        Some(&json!(true))
    );
    assert_eq!(
        resolved.properties().definitions()["raw"].value(),
        Some(&serde_json::Value::Null)
    );
    assert_eq!(resolved.properties().external_overrides()["host_only"], 7);
    assert!(resolved.value_import_origin("flag").is_some());
    assert!(resolved.value_import_origin("host_only").is_none());
    let direct = resolve(&fixture.base, &BTreeMap::new()).unwrap();
    assert_eq!(
        direct.properties().definitions()["flag"].value(),
        Some(&json!(false))
    );
    assert!(resolve(&fixture.selected, &BTreeMap::new()).is_err());
}

#[test]
fn actual_cli_inspect_resolves_missing_type_before_dispatch_and_requires_explicit_allowlist() {
    let fixture = Fixture::new();
    let args = vec![
        "inspect".into(),
        fixture.selected.to_str().unwrap().into(),
        "--dependency".into(),
        format!("base={}", fixture.base.display()),
    ];
    crate::run_wallpaper(args.into_iter(), None).unwrap();
    assert!(
        crate::run_wallpaper(
            vec!["inspect".into(), fixture.selected.to_str().unwrap().into()].into_iter(),
            None
        )
        .is_err()
    );
}

#[test]
fn unsafe_duplicate_relative_or_excess_dependencies_fail_without_replacing_original() {
    let mut dependencies = BTreeMap::new();
    argument(&mut dependencies, "base=/first/path=with_equals").unwrap();
    assert!(argument(&mut dependencies, "base=/replacement").is_err());
    assert_eq!(
        dependencies["base"],
        PathBuf::from("/first/path=with_equals")
    );
    for value in [
        "missing_equals",
        "=/root",
        "../bad=/root",
        "bad.id=/root",
        "id=relative",
        "id=/root\n",
    ] {
        assert!(argument(&mut dependencies, value).is_err());
    }
    for index in 1..32 {
        argument(&mut dependencies, &format!("id{index}=/root/{index}")).unwrap();
    }
    assert!(argument(&mut dependencies, "excess=/root").is_err());
    for entries in [
        json!([["base", "/one"], ["base", "/two"]]),
        json!([["base", "relative"]]),
        json!({"base":"/one"}),
        json!([["bad.id", "/one"]]),
    ] {
        assert!(Config::parse(&serde_json::to_vec(&json!({"version":11,"assignments":[{"output":"CPU-PRESET","project":"/selected","dependencies":entries}]})).unwrap()).is_err());
    }
    let previous = Config::parse(
        br#"{"version":11,"assignments":[{"output":"CPU-PRESET","project":"/direct"}]}"#,
    )
    .unwrap();
    assert!(previous.assignments[0].dependencies.is_empty());
}
