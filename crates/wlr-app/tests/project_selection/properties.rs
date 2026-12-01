//! `--set` / `--preset` parsing and resolution; no GPU, browser or worker.
use super::*;
use serde_json::json;
use std::{
    fs,
    sync::atomic::{AtomicU64, Ordering},
};
use wlr_content::{PropertyValue, ValueSource};

static NEXT: AtomicU64 = AtomicU64::new(0);

struct Dirs(PathBuf);
impl Dirs {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "wlr-app-set-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        let base = root.join("base");
        fs::create_dir(&base).unwrap();
        fs::write(
            base.join("project.json"),
            serde_json::to_vec(
                &json!({"type":"web","file":"index.html","general":{"properties":{
                    "speed":{"type":"slider","value":1,"min":0,"max":10},
                    "tint":{"type":"color","value":"1 1 1"},
                    "mode":{"type":"combo","value":"a","options":[{"value":"a"},{"value":"b"}]},
                    "show":{"type":"bool","value":true}
                }}}),
            )
            .unwrap(),
        )
        .unwrap();
        fs::write(base.join("index.html"), b"<p>x</p>").unwrap();
        let preset = root.join("preset");
        fs::create_dir(&preset).unwrap();
        fs::write(
            preset.join("project.json"),
            br#"{"dependency":"anything","preset":{"speed":3,"tint":"0 0 1"}}"#,
        )
        .unwrap();
        Self(root)
    }
    fn base(&self) -> PathBuf {
        self.0.join("base")
    }
    fn preset(&self) -> PathBuf {
        self.0.join("preset")
    }
}
impl Drop for Dirs {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn parsed(command: &str, flags: &[(&str, &str)]) -> Result<PropertyArguments> {
    let mut arguments = PropertyArguments::default();
    for (flag, value) in flags {
        ensure!(
            arguments.argument(command, flag, value)?,
            "not a property flag"
        );
    }
    Ok(arguments)
}

#[test]
fn flags_are_checked_before_the_project_is_opened() {
    let mut arguments = PropertyArguments::default();
    assert!(!arguments.argument("capture", "--fps", "30").unwrap());
    for command in ["capture", "preview", "background"] {
        assert!(parsed(command, &[("--set", "a=1"), ("--preset", "/p")]).is_ok());
    }
    for command in ["inspect", "mirror-preview", "mirror-background"] {
        assert!(parsed(command, &[("--set", "a=1")]).is_err(), "{command}");
    }
    assert!(parsed("capture", &[("--set", "novalue")]).is_err());
    assert!(parsed("capture", &[("--set", "=1")]).is_err());
    assert!(parsed("capture", &[("--set", "a=1"), ("--set", "a=2")]).is_err());
    assert!(parsed("capture", &[("--preset", "relative")]).is_err());
    assert!(parsed("capture", &[("--preset", "/a"), ("--preset", "/b")]).is_err());
    // Only the first '=' separates; text values may contain '='.
    let arguments = parsed("capture", &[("--set", "a=b=c")]).unwrap();
    assert_eq!(arguments.values["a"], "b=c");
}

#[test]
fn set_values_are_typed_by_the_schema_and_lay_over_the_preset() {
    let dirs = Dirs::new();
    let arguments = parsed(
        "capture",
        &[
            ("--preset", dirs.preset().to_str().unwrap()),
            ("--set", "tint=#ff0000"),
            ("--set", "mode=b"),
            ("--set", "show=false"),
        ],
    )
    .unwrap();
    let resolved = arguments.resolve(&dirs.base(), &BTreeMap::new()).unwrap();
    let value = |name: &str| resolved.properties().definitions()[name].value().cloned();
    assert_eq!(value("speed"), Some(json!(3)));
    assert_eq!(value("tint"), Some(json!("1 0 0")));
    assert_eq!(value("mode"), Some(json!("b")));
    assert_eq!(value("show"), Some(json!(false)));
    assert_eq!(resolved.value_source("speed"), Some(ValueSource::Preset));
    assert_eq!(resolved.value_source("tint"), Some(ValueSource::User));
}

#[test]
fn invalid_set_values_are_errors_with_their_code() {
    let dirs = Dirs::new();
    for (set, code) in [
        ("speed=11", "out_of_range"),
        ("speed=fast", "type_mismatch"),
        ("show=1", "type_mismatch"),
        ("mode=z", "no_such_option"),
        ("tint=2 0 0", "out_of_range"),
        ("tint=red", "type_mismatch"),
        ("missing=1", "unknown_property"),
    ] {
        let error = parsed("preview", &[("--set", set)])
            .unwrap()
            .resolve(&dirs.base(), &BTreeMap::new())
            .unwrap_err();
        assert!(
            format!("{error:#}").contains(code),
            "{set}: {error:#} lacks {code}"
        );
    }
}

#[test]
fn assignment_values_round_trip_through_worker_arguments() {
    let dirs = Dirs::new();
    let mut assignment = crate::config::Config::parse(
        &serde_json::to_vec(&json!({"version":11,"assignments":[{"output":"CPU-1",
            "project":dirs.base(),"preset":dirs.preset(),"properties":{
                "tint":{"type":"color","value":[0.25,0.5,1.0]},
                "speed":{"type":"number","value":2.5},
                "mode":{"type":"combo","value":"b"}}}]}))
        .unwrap(),
    )
    .unwrap()
    .assignments
    .remove(0);
    let args = worker_arguments(&assignment).unwrap();
    let mut arguments = PropertyArguments::default();
    for pair in args.chunks(2) {
        assert!(
            arguments
                .argument("background", &pair[0], &pair[1])
                .unwrap()
        );
    }
    let from_args = arguments.resolve(&dirs.base(), &BTreeMap::new()).unwrap();
    let from_assignment = resolve_assignment(&assignment).unwrap();
    assert_eq!(from_args.properties(), from_assignment.properties());
    // A stored value the schema rejects fails resolution with its code.
    assignment
        .properties
        .insert("speed".into(), PropertyValue::Number(99.0));
    assert!(format!("{:#}", resolve_assignment(&assignment).unwrap_err()).contains("out_of_range"));
}
