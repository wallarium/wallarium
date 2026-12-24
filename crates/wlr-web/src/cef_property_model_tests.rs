use super::*;
use serde_json::json;
use std::path::PathBuf;

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "wlr-property-model-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        Self(root)
    }
    fn project(&self, name: &str, data: Value) -> PathBuf {
        let root = self.0.join(name);
        std::fs::create_dir(&root).unwrap();
        std::fs::write(
            root.join("project.json"),
            serde_json::to_vec(&data).unwrap(),
        )
        .unwrap();
        root
    }
    fn base(&self, properties: Value) -> PathBuf {
        self.project(
            "base",
            json!({"type":"web","file":"index.html","general":{"properties":properties}}),
        )
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
fn snapshot(properties: Value) -> PropertySnapshot {
    let fixture = Fixture::new();
    let root = fixture.base(properties);
    wlr_content::load_project(&root)
        .unwrap()
        .property_snapshot()
        .unwrap()
}
#[test]
fn raw_values_missing_null_combo_labels_and_literal_keys_remain_distinct() {
    let original = snapshot(json!({
        "numeric_bool":{"type":"bool","value":1},"boolean":{"type":"bool","value":false},
        "missing":{"type":"slider"},"null":{"value":null},"color":{"type":"color","value":"0.1 0.2 0.3"},
        "label":{"type":"text","text":"Only UI"},
        "combo":{"type":"combo","text":"UI title","value":"1","options":[{"value":1,"label":"Numeric"},{"value":"1","label":"String"}]},
        "unmatched":{"type":"combo","text":"Not selected","value":2,"options":[{"value":1,"label":"One"}]},
        "absent_combo":{"type":"combo","text":"Not selected","options":[]},
        "__proto__":{"value":{"constructor":{"prototype":"literal"},"quote":"</script>\"\\\n"}}
    }));
    let model = UserProperties::from_snapshot(&original).unwrap();
    let event = decode_event(model.bytes()).unwrap();
    assert_eq!(event["numeric_bool"]["value"], true);
    assert_eq!(
        original.definitions()["numeric_bool"].value(),
        Some(&json!(1)),
        "Common raw DTO is unchanged"
    );
    assert_eq!(event["boolean"]["value"], false);
    assert!(event["missing"].get("value").is_none());
    assert_eq!(event["null"].get("value"), Some(&Value::Null));
    assert_eq!(event["combo"]["text"], "String");
    assert!(event["unmatched"].get("text").is_none());
    assert!(event["absent_combo"].get("text").is_none());
    assert_eq!(event["color"]["value"], "0.1 0.2 0.3");
    assert!(event["label"].get("value").is_none());
    assert_eq!(
        event["__proto__"]["value"]["constructor"]["prototype"],
        "literal"
    );
    assert_eq!(event["__proto__"]["value"]["quote"], "</script>\"\\\n");
}
#[test]
fn original_schema_presets_produce_only_changed_keys_and_external_overrides_stay_separate() {
    let f = Fixture::new();
    let base=f.base(json!({"stable":{"value":3},"optional":{"type":"textinput"},"choice":{"type":"combo","value":1,"options":[{"value":1,"label":"Number"},{"value":"1","label":"String"}]}}));
    let selected = f.project(
        "selected",
        json!({"dependency":"base","preset":{"choice":"1","optional":null,"host_fps":60}}),
    );
    let resolved =
        wlr_content::resolve_project(&selected, &BTreeMap::from([("base".into(), base.clone())]))
            .unwrap();
    let original = UserProperties::from_snapshot(
        &wlr_content::load_project(&base)
            .unwrap()
            .property_snapshot()
            .unwrap(),
    )
    .unwrap();
    let changed = UserProperties::from_snapshot(resolved.properties()).unwrap();
    original.check_live_schema(&changed).unwrap();
    let event = decode_event(&changed.changed_event(Some(&original)).unwrap()).unwrap();
    assert_eq!(
        event.keys().map(String::as_str).collect::<Vec<_>>(),
        vec!["choice", "optional"]
    );
    assert_eq!(event["choice"]["text"], "String");
    assert_eq!(event["optional"]["value"], Value::Null);
    assert!(!event.contains_key("host_fps"));
    let reverted = decode_event(&original.changed_event(Some(&changed)).unwrap()).unwrap();
    assert!(
        reverted["optional"].get("value").is_none(),
        "absent is delivered as absent, not a null/clearing promise"
    );
    let projected =
        UserProperties::from_snapshot(&resolved.project().property_snapshot().unwrap()).unwrap();
    assert!(
        matches!(
            original.check_live_schema(&projected),
            Err(WebError::Unsupported(_))
        ),
        "projected authored defaults are not the original schema"
    );
}
#[test]
fn structural_change_is_rejected_and_empty_file_defaults_are_allowed_without_uri_claim() {
    let original=UserProperties::from_snapshot(&snapshot(json!({"file":{"type":"file","value":""},"dir":{"type":"directory","mode":"ondemand","value":""}}))).unwrap();
    assert!(
        original
            .check_live_schema(
                &UserProperties::from_snapshot(&snapshot(
                    json!({"file":{"type":"file","value":""}})
                ))
                .unwrap()
            )
            .is_err()
    );
    for definition in [
        json!({"type":"file","value":"files/private.png"}),
        json!({"type":"directory","value":"/host/path"}),
        json!({"type":"directory","mode":"fetchall","value":""}),
    ] {
        assert!(matches!(
            UserProperties::from_snapshot(&snapshot(json!({"unsupported":definition}))),
            Err(WebError::Unsupported(_))
        ));
    }
    assert!(matches!(
        UserProperties::from_snapshot(&snapshot(
            json!({"combo":{"type":"combo","value":1,"options":[{"value":1,"label":"A"},{"value":1,"label":"B"}]}})
        )),
        Err(WebError::Limit("ambiguous duplicate combo option value"))
    ));
}
#[test]
fn byte_depth_nodes_and_malformed_payloads_fail_before_retention_or_v8() {
    let mut writer = LimitedOutput::new();
    writer.write_all(&vec![0; MAX_BYTES]).unwrap();
    assert!(writer.write_all(&[1]).is_err());
    assert_eq!(writer.bytes.len(), MAX_BYTES);
    assert!(decode_event(&vec![b' '; MAX_BYTES + 1]).is_err());
    assert!(decode_event(b"[]").is_err());
    assert!(decode_event(b"{\"a\":").is_err());
    let mut nested = Value::Null;
    for _ in 0..65 {
        nested = json!([nested]);
    }
    assert!(decode_event(&serde_json::to_vec(&json!({"a":{"value":nested}})).unwrap()).is_err());
    let nodes = json!({"a":{"value":vec![Value::Null;MAX_NODES]}});
    assert!(decode_event(&serde_json::to_vec(&nodes).unwrap()).is_err());
    let mut nested = Value::Null;
    for _ in 0..64 {
        nested = json!([nested]);
    }
    assert!(
        decode_event(&serde_json::to_vec(&json!({"a":{"value":nested}})).unwrap()).is_ok(),
        "Common's64 value levels survive private envelope wrappers"
    );
}

#[test]
fn common_valid_large_combo_label_fits_the_same_wire_cap_without_option_duplication() {
    let label = "x".repeat(700 * 1024);
    let source = snapshot(
        json!({"choice":{"type":"combo","value":1,"text":"UI title","options":[{"value":1,"label":label}]}}),
    );
    let projected = UserProperties::from_snapshot(&source).unwrap();
    assert!(projected.bytes().len() < MAX_BYTES);
    let event = decode_event(projected.bytes()).unwrap();
    assert_eq!(event["choice"]["text"].as_str().unwrap().len(), 700 * 1024);
    assert_eq!(
        event["choice"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        vec!["text", "value"]
    );
    assert!(decode_event(b"{\"a\":{\"type\":\"slider\",\"value\":1}}").is_err());
}

#[test]
fn declared_bool_projects_only_exact_numeric_zero_one_without_truthiness() {
    let valid = snapshot(
        json!({"zero":{"type":"bool","value":0},"one":{"type":"bool","value":1.0},"missing":{"type":"bool"},"null_bool":{"type":"bool","value":null},"raw_null":{"value":null},"raw_number":{"value":2}}),
    );
    let event = decode_event(UserProperties::from_snapshot(&valid).unwrap().bytes()).unwrap();
    assert_eq!(
        event["null_bool"]["value"], false,
        "upstream reads null bool as false"
    );
    assert_eq!(event["zero"]["value"], false);
    assert_eq!(event["one"]["value"], true);
    assert!(event["missing"].get("value").is_none());
    assert_eq!(event["raw_null"]["value"], Value::Null);
    assert_eq!(event["raw_number"]["value"], 2);
    for value in [json!(2), json!(-1), json!(0.5), json!("1"), json!([])] {
        assert!(matches!(
            UserProperties::from_snapshot(&snapshot(json!({"bad":{"type":"bool","value":value}}))),
            Err(WebError::Unsupported(_))
        ));
    }
}

#[test]
fn a_personal_value_is_marked_for_the_renderer_and_the_mark_is_not_for_the_page() {
    let mut project =
        json!({"city":{"type":"textinput","value":"London"},"level":{"type":"slider","value":1}});
    let marked = |properties: &Value| {
        let model = UserProperties::from_snapshot(&snapshot(properties.clone())).unwrap();
        let mut event = decode_event(model.bytes()).unwrap();
        let personal = take_personal(&mut event);
        assert!(event.values().all(|it| it.get(PERSONAL).is_none()));
        (personal, event)
    };
    assert!(!marked(&project).0, "the author's own value");
    let typed = snapshot(project.take())
        .with_user_values([(
            &"city".to_owned(),
            &wlr_content::PropertyValue::Text("KEY".into()),
        )])
        .unwrap();
    let model = UserProperties::from_snapshot(&typed).unwrap();
    let mut event = decode_event(model.bytes()).unwrap();
    assert!(take_personal(&mut event));
    assert_eq!(event["city"], json!({"value":"KEY"}));
    assert!(!take_personal(&mut event));
    assert!(decode_event(br#"{"a":{"value":1,"personal":false}}"#).is_err());
}
