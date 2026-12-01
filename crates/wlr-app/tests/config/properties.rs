//! Presets and user property values in the desired config.
use super::*;
use wlr_content::{ComboValue, PropertyValue};

fn desired() -> Value {
    json!({"version":11,"assignments":[{"output":"DP-1","project":"/w/base","fps":60,
        "pointer":false}]})
}

#[test]
fn values_and_preset_roundtrip() {
    let mut config = Config::parse(&serde_json::to_vec(&desired()).unwrap()).unwrap();
    config.assignments[0].preset = Some(PathBuf::from("/w/preset"));
    config.assignments[0].properties = BTreeMap::from([
        ("tint".to_owned(), PropertyValue::Color([1.0, 0.0, 0.0])),
        (
            "mode".to_owned(),
            PropertyValue::Combo(ComboValue::Text("1".into())),
        ),
        ("speed".to_owned(), PropertyValue::Number(2.5)),
    ]);
    let bytes = config.encode().unwrap();
    let saved: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(saved["version"], crate::config::document_version());
    assert_eq!(saved["assignments"][0]["preset"], "/w/preset");
    assert_eq!(saved["assignments"][0]["pointer"], false);
    assert_eq!(
        saved["assignments"][0]["properties"]["tint"],
        json!({"type":"color","value":[1.0,0.0,0.0]})
    );
    assert_eq!(Config::parse(&bytes).unwrap(), config);
}

#[test]
fn malformed_property_values_and_unknown_versions_are_refused_whole() {
    let with = |properties: Value| {
        Config::parse(
            &serde_json::to_vec(&json!({"version":11,"assignments":[{"output":"DP-1",
                "project":"/w/base","properties":properties}]}))
            .unwrap(),
        )
    };
    assert!(with(json!({"a":{"type":"bool","value":true}})).is_ok());
    assert!(with(json!({"a":true})).is_err(), "untyped value");
    assert!(with(json!({"a":{"type":"bool","value":1}})).is_err());
    assert!(with(json!({"a":{"type":"weird","value":1}})).is_err());
    assert!(with(json!([])).is_err());
    assert!(with(json!({"":{"type":"bool","value":true}})).is_err());
    let preset = |preset: &str| {
        Config::parse(
            &serde_json::to_vec(&json!({"version":11,"assignments":[{"output":"DP-1",
                "project":"/w/base","preset":preset}]}))
            .unwrap(),
        )
    };
    assert!(preset("/w/preset").is_ok());
    assert!(preset("relative").is_err());
    for version in [crate::config::CURRENT_VERSION + 1, 99] {
        assert!(
            RuntimeConfig::parse(
                &serde_json::to_vec(&json!({"version":version,"assignments":[]})).unwrap()
            )
            .is_err(),
            "{version}"
        );
    }
}

#[test]
fn saved_state_with_property_values_passes_recovery_validation() {
    let mut config = Config::parse(&serde_json::to_vec(&desired()).unwrap()).unwrap();
    config.assignments[0].properties =
        BTreeMap::from([("a".to_owned(), PropertyValue::Bool(true))]);
    let document: Value = serde_json::from_slice(&config.encode().unwrap()).unwrap();
    let plain: Value = serde_json::from_slice(
        &Config::parse(&serde_json::to_vec(&desired()).unwrap())
            .unwrap()
            .encode()
            .unwrap(),
    )
    .unwrap();
    let state = json!({"version":crate::config::STORE_VERSION,"revision":4,"confirmed":document,"previous_confirmed":plain,
        "desired":document,"enabled":["DP-1"],"runtime_active":false,"failures":{}});
    let bytes = serde_json::to_vec(&state).unwrap();
    assert!(recovery_state(&bytes).is_ok());
}

#[test]
fn frame_rate_mode_and_video_color_roundtrip_with_properties() {
    let document = json!({"version":11,"assignments":[{"output":"DP-1","project":"/w/base",
        "fps_mode":"refresh-divisor","divisor":2,"video_color":"cpu"}]});
    let mut config = Config::parse(&serde_json::to_vec(&document).unwrap()).unwrap();
    let bytes = config.encode().unwrap();
    let saved: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        saved["version"],
        crate::config::document_version(),
        "every write is the current version"
    );
    assert_eq!(saved["assignments"][0]["fps_mode"], "refresh-divisor");
    assert_eq!(saved["assignments"][0]["video_color"], "cpu");
    assert_eq!(Config::parse(&bytes).unwrap(), config);
    config.assignments[0].properties =
        BTreeMap::from([("a".to_owned(), PropertyValue::Bool(true))]);
    let bytes = config.encode().unwrap();
    let saved: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(saved["version"], crate::config::document_version());
    assert_eq!(saved["assignments"][0]["fps_mode"], "refresh-divisor");
    assert_eq!(saved["assignments"][0]["video_color"], "cpu");
    assert_eq!(Config::parse(&bytes).unwrap(), config);
    config.assignments[0].fps_mode =
        wlr_platform::FpsMode::RefreshDivisor(wlr_platform::RefreshDivisor::new(2).unwrap());
    // With a divisor `fps` is the producer cap the parser derives from it.
    config.assignments[0].fps = 120;
    let bytes = config.encode().unwrap();
    let saved: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(saved["version"], crate::config::document_version());
    assert_eq!(saved["assignments"][0]["divisor"], 2);
    assert_eq!(saved["assignments"][0]["properties"]["a"]["value"], true);
    assert_eq!(Config::parse(&bytes).unwrap(), config);
}

#[test]
fn power_settings_are_validated_for_desired_and_topology_plans() {
    let power = json!({"occluded":{"mode":"off"},"fullscreen":{"mode":"reduce","fps":5}});
    let manager = json!({"power":{"idle":{"mode":"pause","after_s":900}}});
    let mut document = desired();
    document["assignments"][0]["power"] = power.clone();
    document["manager"] = manager.clone();
    let mut config = Config::parse(&serde_json::to_vec(&document).unwrap()).unwrap();
    let saved: Value = serde_json::from_slice(&config.encode().unwrap()).unwrap();
    assert_eq!(saved["version"], crate::config::document_version());
    assert_eq!(saved["assignments"][0]["power"], power);
    let plain = Config::parse(&serde_json::to_vec(&desired()).unwrap()).unwrap();
    assert!(
        !String::from_utf8(plain.encode().unwrap())
            .unwrap()
            .contains("power")
    );
    config.assignments[0].preset = Some("/w/preset".into());
    let bytes = config.encode().unwrap();
    let mut saved: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(saved["version"], crate::config::document_version());
    assert_eq!(saved["assignments"][0]["power"], power);
    assert_eq!(Config::parse(&bytes).unwrap(), config);
    // Topology plans use the same settings validator.
    saved["manager"] = manager.clone();
    assert!(Config::parse(&serde_json::to_vec(&saved).unwrap()).is_ok());
    let member = |output: &str| json!({"output":output,"project":"/w/base","power":power});
    let shared = json!({"version":11,"assignments":[member("DP-1"),member("DP-2")],
        "groups":[{"id":"g","members":["DP-1","DP-2"]}],"manager":manager});
    let parsed = RuntimeConfig::parse_plan(&serde_json::to_vec(&shared).unwrap()).unwrap();
    assert!(matches!(parsed, RuntimeConfig::Shared(_)));
    let saved: Value = serde_json::from_slice(&parsed.encode().unwrap()).unwrap();
    assert_eq!(saved["assignments"][1]["power"], power);
    assert_eq!(saved["groups"], shared["groups"]);
    let mut bad = shared;
    bad["manager"]["power"]["idle"]["after_s"] = json!(5);
    assert!(RuntimeConfig::parse_plan(&serde_json::to_vec(&bad).unwrap()).is_err());
}
