use super::*;
use crate::{PropertySnapshot, resolve_project, resolve_project_with_preset};
use serde_json::json;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
};

fn schema(authored: Value) -> PropertySchema {
    PropertySchema::from_authored("p", &authored)
}

fn code(result: Result<Value, PropertyRejection>) -> RejectionCode {
    result.expect_err("value must be rejected").code
}

#[test]
fn schema_reads_corpus_shapes_and_keeps_unknown_types() {
    let slider = schema(
        json!({"type":"slider","value":0.5,"min":0,"max":1,"step":0.1,
        "precision":2,"fraction":true,"order":131,"text":"Opacity","condition":"a.value == true"}),
    );
    assert_eq!(slider.kind, PropertyKind::Slider);
    assert_eq!(slider.default, Some(PropertyValue::Number(0.5)));
    assert_eq!(
        (slider.min, slider.max, slider.step),
        (Some(0.0), Some(1.0), Some(0.1))
    );
    assert_eq!(slider.precision, Some(2));
    assert_eq!(slider.order, Some(131));
    assert_eq!(slider.text.as_deref(), Some("Opacity"));
    assert_eq!(slider.condition.as_deref(), Some("a.value == true"));

    let color = schema(json!({"type":"color","value":"0.12157 0.12549 0.13333"}));
    assert_eq!(
        color.default,
        Some(PropertyValue::Color([0.12157, 0.12549, 0.13333]))
    );
    let combo = schema(json!({"type":"combo","value":1,"options":[
        {"label":"Top","value":1},{"label":"Text","value":"1"}]}));
    assert_eq!(combo.options.len(), 2);
    assert_eq!(combo.options[1].value, ComboValue::Text("1".into()));
    assert_eq!(
        schema(json!({"type":"bool"})).default,
        Some(PropertyValue::Bool(false))
    );
    assert_eq!(schema(json!({"type":"Text"})).kind, PropertyKind::Text);
    assert_eq!(schema(json!({"order":5})).kind, PropertyKind::Untyped);
    let unknown = schema(json!({"type":"usershortcut","value":{"k":1}}));
    assert_eq!(unknown.kind, PropertyKind::Unknown("usershortcut".into()));
    assert_eq!(unknown.raw_default, Some(json!({"k":1})));
    // Serializable for `inspect --json`; the kind is a plain snake_case token.
    let encoded = serde_json::to_value(&slider).unwrap();
    assert_eq!(encoded["kind"], "slider");
    assert_eq!(encoded["default"], json!({"type":"number","value":0.5}));
    assert_eq!(
        serde_json::to_value(&unknown).unwrap()["kind"],
        json!({"unknown":"usershortcut"})
    );
}

#[test]
fn schema_only_reads_metadata_for_its_kind() {
    let mut authored = json!({
        "type": "bool",
        "min": 0,
        "max": 10,
        "step": 0.5,
        "precision": 1,
        "fraction": true,
        "editable": true,
        "fileType": "video",
        "mode": "fetchall",
        "options": [{"label": "One", "value": 1}]
    });
    let flag = PropertySchema::from_authored("flag", &authored);
    assert_eq!((flag.min, flag.max, flag.step), (None, None, None));
    assert_eq!(
        (flag.precision, flag.fraction, flag.editable),
        (None, None, None)
    );
    assert_eq!(flag.file_type, None);
    assert_eq!(flag.mode, None);
    assert!(flag.options.is_empty());
    assert!(flag.authored_options.is_empty());

    let encoded = serde_json::to_value(&flag).unwrap();
    for field in [
        "min",
        "max",
        "step",
        "precision",
        "fraction",
        "editable",
        "file_type",
        "mode",
    ] {
        assert_eq!(encoded.get(field), Some(&Value::Null), "bool field {field}");
    }
    assert_eq!(encoded["options"], json!([]));

    authored["type"] = json!("slider");
    let slider = PropertySchema::from_authored("slider", &authored);
    assert_eq!(
        (slider.min, slider.max, slider.step),
        (Some(0.0), Some(10.0), Some(0.5))
    );
    assert_eq!(slider.precision, Some(1));
    assert_eq!(slider.fraction, Some(true));
    assert_eq!(slider.editable, Some(true));
    assert_eq!(slider.file_type, None);
    assert_eq!(slider.mode, None);
    assert!(slider.options.is_empty());
    assert!(slider.authored_options.is_empty());
}

#[test]
fn invalid_values_are_rejected_with_codes_never_clamped() {
    let slider = schema(json!({"type":"slider","value":0.5,"min":0,"max":1}));
    assert_eq!(
        slider.validate(&PropertyValue::Number(1.0)).unwrap(),
        json!(1.0)
    );
    assert_eq!(
        code(slider.validate(&PropertyValue::Number(1.5))),
        RejectionCode::OutOfRange
    );
    assert_eq!(
        code(slider.validate(&PropertyValue::Number(f64::NAN))),
        RejectionCode::OutOfRange
    );
    assert_eq!(
        code(slider.validate(&PropertyValue::Bool(true))),
        RejectionCode::TypeMismatch
    );
    let whole = schema(json!({"type":"slider","value":1,"min":0,"max":10,"fraction":false}));
    assert_eq!(
        code(whole.validate(&PropertyValue::Number(2.5))),
        RejectionCode::TypeMismatch
    );
    let color = schema(json!({"type":"color","value":"1 0 0","min":0.25,"max":0.75}));
    assert_eq!(
        color
            .validate(&PropertyValue::Color([0.0, 0.5, 1.0]))
            .unwrap(),
        json!("0 0.5 1")
    );
    assert_eq!(
        code(color.validate(&PropertyValue::Color([1.2, 0.0, 0.0]))),
        RejectionCode::OutOfRange
    );
    let combo = schema(json!({"type":"combo","value":1,"options":[{"value":1},{"value":"1"}]}));
    // The authored value is returned verbatim: number 1 stays an integer.
    assert_eq!(
        combo
            .validate(&PropertyValue::Combo(ComboValue::Number(1.0)))
            .unwrap(),
        json!(1)
    );
    assert_eq!(
        combo
            .validate(&PropertyValue::Combo(ComboValue::Text("1".into())))
            .unwrap(),
        json!("1")
    );
    assert_eq!(
        code(combo.validate(&PropertyValue::Combo(ComboValue::Number(2.0)))),
        RejectionCode::NoSuchOption
    );
    let flag = schema(json!({"type":"bool","value":true}));
    assert_eq!(
        code(flag.validate(&PropertyValue::Number(1.0))),
        RejectionCode::TypeMismatch
    );
    let text = schema(json!({"type":"textinput","value":"x"}));
    assert_eq!(
        code(text.validate(&PropertyValue::Text("y".repeat(MAX_TEXT_BYTES + 1)))),
        RejectionCode::OutOfRange
    );
    for unsupported in [
        json!({"type":"file"}),
        json!({"type":"scenetexture","value":""}),
        json!({"type":"text"}),
        json!({"type":"group"}),
        json!({"type":"weird"}),
    ] {
        assert_eq!(
            code(schema(unsupported).validate(&PropertyValue::File("files/a.png".into()))),
            RejectionCode::NotSupported
        );
    }
}

#[test]
fn command_line_text_parses_per_type_and_round_trips() {
    let color = schema(json!({"type":"color","value":"1 0 0"}));
    assert_eq!(
        color.parse_text("1,0.5, 0").unwrap(),
        PropertyValue::Color([1.0, 0.5, 0.0])
    );
    assert_eq!(
        color.parse_text("#ff0000").unwrap(),
        PropertyValue::Color([1.0, 0.0, 0.0])
    );
    assert!(color.parse_text("1 0").is_err());
    assert!(color.parse_text("2 0 0").is_err());
    let flag = schema(json!({"type":"bool","value":true}));
    assert_eq!(
        flag.parse_text("false").unwrap(),
        PropertyValue::Bool(false)
    );
    assert_eq!(
        flag.parse_text("yes").unwrap_err().code,
        RejectionCode::TypeMismatch
    );
    let combo = schema(json!({"type":"combo","value":"0","options":[{"value":"0"},{"value":"1"}]}));
    assert_eq!(
        combo.parse_text("1").unwrap(),
        PropertyValue::Combo(ComboValue::Text("1".into()))
    );
    assert_eq!(
        combo.parse_text("7").unwrap_err().code,
        RejectionCode::NoSuchOption
    );
    let numeric = schema(json!({"type":"combo","value":1,"options":[{"value":1},{"value":2}]}));
    assert_eq!(
        numeric.parse_text("2").unwrap(),
        PropertyValue::Combo(ComboValue::Number(2.0))
    );
    let slider = schema(json!({"type":"slider","value":0.5,"min":0,"max":1}));
    for value in [
        slider.parse_text("0.25").unwrap(),
        color.parse_text("0.1 0.2 0.3").unwrap(),
        numeric.parse_text("2").unwrap(),
    ] {
        let schema = match value {
            PropertyValue::Number(_) => &slider,
            PropertyValue::Color(_) => &color,
            _ => &numeric,
        };
        assert_eq!(schema.parse_text(&value.to_text()).unwrap(), value);
    }
}

#[test]
fn values_outcomes_and_rejections_serialize_as_documented() {
    assert_eq!(
        serde_json::to_value(PropertyValue::Color([1.0, 0.0, 0.0])).unwrap(),
        json!({"type":"color","value":[1.0,0.0,0.0]})
    );
    assert_eq!(
        serde_json::from_value::<PropertyValue>(json!({"type":"combo","value":"1"})).unwrap(),
        PropertyValue::Combo(ComboValue::Text("1".into()))
    );
    let rejected = ApplyOutcome::Rejected {
        reason: PropertyRejection::new(RejectionCode::NoSuchOption, "no"),
    };
    assert_eq!(
        serde_json::to_value(&rejected).unwrap(),
        json!({"outcome":"rejected","reason":{"code":"no_such_option","message":"no"}})
    );
    assert_eq!(
        serde_json::to_value(ApplyOutcome::NeedsReprepare).unwrap(),
        json!({"outcome":"needs_reprepare"})
    );
    assert_eq!(
        serde_json::to_value(ApplyOutcome::applied()).unwrap(),
        json!({"outcome":"applied"})
    );
    assert_eq!(
        serde_json::to_value(ApplyOutcome::no_consumer()).unwrap(),
        json!({"outcome":"applied","note":"no_consumer"})
    );
    assert_eq!(
        serde_json::from_value::<ApplyOutcome>(json!({"outcome":"applied"})).unwrap(),
        ApplyOutcome::applied()
    );
    assert!(ApplyOutcome::no_consumer().is_applied());
    assert_eq!(
        serde_json::to_value(ValueSource::Preset).unwrap(),
        json!("preset")
    );
}

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct Dir(PathBuf);
impl Dir {
    fn new(project: &Value) -> Self {
        let path = std::env::temp_dir().join(format!(
            "wlr-user-props-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        std::fs::write(
            path.join("project.json"),
            serde_json::to_vec(project).unwrap(),
        )
        .unwrap();
        std::fs::write(path.join("index.html"), "<html></html>").unwrap();
        Self(path)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn base() -> Dir {
    Dir::new(
        &json!({"type":"web","file":"index.html","general":{"properties":{
            "speed":{"type":"slider","value":1,"min":0,"max":10},
            "tint":{"type":"color","value":"1 1 1"},
            "mode":{"type":"combo","value":"a","options":[{"value":"a"},{"value":"b"}]},
            "show":{"type":"bool","value":true}
        }}}),
    )
}

#[test]
fn effective_value_merges_default_preset_and_user_with_known_sources() {
    let base = base();
    let preset = Dir::new(&json!({"dependency":"base","preset":{"speed":3,"tint":"0 0 1"}}));
    let mut resolved =
        resolve_project_with_preset(base.path(), preset.path(), &BTreeMap::new()).unwrap();
    assert_eq!(resolved.base_root(), base.path().canonicalize().unwrap());
    assert_eq!(resolved.value_source("show"), Some(ValueSource::Default));
    assert_eq!(resolved.value_source("speed"), Some(ValueSource::Preset));
    assert_eq!(resolved.value_source("nope"), None);
    let user = BTreeMap::from([
        ("tint".to_owned(), PropertyValue::Color([1.0, 0.0, 0.0])),
        ("show".to_owned(), PropertyValue::Bool(false)),
    ]);
    resolved.apply_user_values(&user).unwrap();
    let values = |name: &str| resolved.properties().definitions()[name].value().cloned();
    assert_eq!(values("speed"), Some(json!(3)), "preset over default");
    assert_eq!(values("tint"), Some(json!("1 0 0")), "user over preset");
    assert_eq!(values("show"), Some(json!(false)), "user over default");
    assert_eq!(values("mode"), Some(json!("a")), "default");
    assert_eq!(resolved.value_source("tint"), Some(ValueSource::User));
    assert_eq!(resolved.value_source("speed"), Some(ValueSource::Preset));
    // Projected metadata (what loaders read) follows; authored schema does not.
    assert_eq!(
        resolved.project().properties()["tint"]["value"],
        json!("1 0 0")
    );
    assert_eq!(
        resolved.properties().definitions()["tint"].authored()["value"],
        json!("1 1 1")
    );
}

#[test]
fn a_rejected_user_value_leaves_every_value_unchanged() {
    let base = base();
    let mut resolved = resolve_project(base.path(), &BTreeMap::new()).unwrap();
    let before = resolved.properties().clone();
    for (values, expected) in [
        (
            BTreeMap::from([
                ("speed".to_owned(), PropertyValue::Number(5.0)),
                ("speed2".to_owned(), PropertyValue::Number(5.0)),
            ]),
            RejectionCode::UnknownProperty,
        ),
        (
            BTreeMap::from([
                ("show".to_owned(), PropertyValue::Bool(false)),
                ("speed".to_owned(), PropertyValue::Number(11.0)),
            ]),
            RejectionCode::OutOfRange,
        ),
        (
            BTreeMap::from([(
                "mode".to_owned(),
                PropertyValue::Combo(ComboValue::Text("c".into())),
            )]),
            RejectionCode::NoSuchOption,
        ),
        (
            BTreeMap::from([("tint".to_owned(), PropertyValue::Bool(true))]),
            RejectionCode::TypeMismatch,
        ),
    ] {
        assert_eq!(
            resolved.apply_user_values(&values).unwrap_err().code,
            expected
        );
        assert_eq!(resolved.properties(), &before);
        assert_eq!(resolved.value_source("show"), Some(ValueSource::Default));
    }
}

#[test]
fn explicit_preset_must_be_a_preset_bound_to_the_selected_project() {
    let (base, other) = (base(), base());
    assert!(resolve_project_with_preset(base.path(), other.path(), &BTreeMap::new()).is_err());
    let preset = Dir::new(&json!({"dependency":"base","preset":{"speed":3}}));
    let conflicting = BTreeMap::from([("base".to_owned(), other.path().to_owned())]);
    assert!(resolve_project_with_preset(base.path(), preset.path(), &conflicting).is_err());
}

#[test]
fn snapshot_schemas_are_ordered_and_validate_by_name() {
    let snapshot = PropertySnapshot::from_project_data(&json!({"general":{"properties":{
        "b":{"type":"bool","order":2},"a":{"type":"bool","order":1},"c":{"type":"bool"}
    }}}))
    .unwrap();
    let names: Vec<_> = snapshot.schemas().into_iter().map(|s| s.name).collect();
    assert_eq!(names, ["a", "b", "c"]);
    assert_eq!(
        snapshot
            .validate_user_value("z", &PropertyValue::Bool(true))
            .unwrap_err()
            .code,
        RejectionCode::UnknownProperty
    );
}

#[test]
fn typed_value_reads_effective_values_like_the_default() {
    let tint = schema(json!({"type":"color","value":"1 1 1"}));
    assert_eq!(
        tint.typed_value(&json!("1 0 0")),
        Some(PropertyValue::Color([1.0, 0.0, 0.0]))
    );
    let speed = schema(json!({"type":"slider","value":1,"min":0,"max":10}));
    assert_eq!(
        speed.typed_value(&json!(3)),
        Some(PropertyValue::Number(3.0))
    );
    assert_eq!(speed.typed_value(&json!("fast")), None);
    let label = schema(json!({"type":"text","text":"About"}));
    assert_eq!(label.typed_value(&json!("x")), None);
}
