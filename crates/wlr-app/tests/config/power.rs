use super::*;
use crate::config::{Config, RuntimeConfig};

fn assignment(power: Option<Value>) -> Value {
    let mut value = json!({"output":"eDP-1","project":"/p","fps":60});
    if let Some(power) = power {
        value["power"] = power;
    }
    value
}

fn document(power: Option<Value>, manager: Option<Value>) -> Vec<u8> {
    let mut value = json!({"version":11,"assignments":[assignment(power)]});
    if let Some(manager) = manager {
        value["manager"] = manager;
    }
    serde_json::to_vec(&value).unwrap()
}

fn error(bytes: &[u8]) -> String {
    format!("{:#}", Config::parse(bytes).unwrap_err())
}

#[test]
fn power_defaults_apply_without_keys_and_are_never_written() {
    let config = Config::parse(&document(None, None)).unwrap();
    let power = config.assignments[0].power;
    assert_eq!(power, OutputPower::default());
    assert_eq!(power.occluded, Action::Reduce(15));
    assert_eq!(power.fullscreen, Action::Pause);
    let encoded = config.encode().unwrap();
    assert!(!String::from_utf8(encoded).unwrap().contains("power"));
    // Explicit defaults normalize away as well.
    let explicit = document(
        Some(json!({"occluded":{"mode":"reduce","fps":15},"fullscreen":{"mode":"pause"}})),
        None,
    );
    assert_eq!(Config::parse(&explicit).unwrap(), config);

    let manager = ManagerPower::default();
    assert_eq!(manager.idle, Action::Pause);
    assert_eq!(manager.idle_after_s, 600);
    assert_eq!(manager.locked, Action::Pause);
    assert_eq!(manager.battery, Action::Off);
    let mut saved = json!({"version":11,"manager":{"power":{"battery":{"mode":"pause"}}}});
    manager.store_into(&mut saved);
    assert_eq!(
        saved,
        json!({"version":11}),
        "default section is not stored"
    );
}

#[test]
fn power_round_trips_non_default_values_in_desired_and_plans() {
    let power = json!({"occluded":{"mode":"off"},"fullscreen":{"mode":"reduce","fps":5}});
    let config = Config::parse(&document(Some(power.clone()), None)).unwrap();
    assert_eq!(
        config.assignments[0].power,
        OutputPower {
            occluded: Action::Off,
            fullscreen: Action::Reduce(5)
        }
    );
    let encoded: Value = serde_json::from_slice(&config.encode().unwrap()).unwrap();
    assert_eq!(encoded["assignments"][0]["power"], power);
    // Reduce without fps takes the default limit, which is then written explicitly.
    let config = Config::parse(&document(
        Some(json!({"fullscreen":{"mode":"reduce"}})),
        None,
    ))
    .unwrap();
    assert_eq!(config.assignments[0].power.fullscreen, Action::Reduce(15));

    let shared = json!({"version":11,"assignments":[
        {"output":"A","project":"/p","power":{"occluded":{"mode":"pause"}}},
        {"output":"B","project":"/p"}],
        "groups":[{"id":"g","members":["A","B"]}],
        "manager":{"power":{"idle":{"mode":"reduce","fps":10,"after_s":30}}}});
    let parsed = RuntimeConfig::parse_plan(&serde_json::to_vec(&shared).unwrap()).unwrap();
    assert!(matches!(parsed, RuntimeConfig::Shared(_)));
    assert_eq!(parsed.assignments()[0].power.occluded, Action::Pause);
    assert_eq!(parsed.assignments()[1].power, OutputPower::default());
    let manager = ManagerPower::from_document(&shared).unwrap().unwrap();
    assert_eq!(manager.idle, Action::Reduce(10));
    assert_eq!(manager.idle_after_s, 30);
    assert_eq!(
        manager.value(),
        json!({"power":{"idle":{"mode":"reduce","fps":10,"after_s":30}}})
    );
}

#[test]
fn manager_section_absent_means_unchanged_and_present_means_complete() {
    assert_eq!(
        ManagerPower::from_document(&json!({"version":11})).unwrap(),
        None
    );
    let reset = ManagerPower::from_document(&json!({"manager":{}})).unwrap();
    assert_eq!(reset, Some(ManagerPower::default()));
    let partial = ManagerPower::from_document(
        &json!({"manager":{"power":{"battery":{"mode":"reduce","fps":20}}}}),
    )
    .unwrap()
    .unwrap();
    assert_eq!(partial.battery, Action::Reduce(20));
    assert_eq!(partial.idle, Action::Pause, "absent keys are defaults");
    assert_eq!(ManagerPower::default().value(), json!({"power":{}}));
    let mut saved = json!({"version":11,"assignments":[]});
    partial.store_into(&mut saved);
    assert_eq!(
        saved["manager"],
        json!({"power":{"battery":{"mode":"reduce","fps":20}}})
    );
    assert!(
        Config::parse(&serde_json::to_vec(&saved).unwrap())
            .is_ok_and(|config| config.assignments.is_empty())
    );
}

#[test]
fn power_errors_name_the_assignment_and_field() {
    let cases = [
        (
            json!({"occluded":{"mode":"pause","fps":10}}),
            "assignment 0 (output \"eDP-1\"): power.occluded.fps is only allowed with mode \"reduce\"",
        ),
        (
            json!({"occluded":{"mode":"reduce","fps":0}}),
            "power.occluded.fps must be an integer in 1..240",
        ),
        (
            json!({"fullscreen":{"mode":"reduce","fps":241}}),
            "power.fullscreen.fps must be an integer in 1..240",
        ),
        (
            json!({"fullscreen":{"mode":"sleep"}}),
            "unknown variant `sleep`",
        ),
        (json!({"fullscreen":{}}), "missing field `mode`"),
        (
            json!({"occluded":{"mode":"off","after_s":60}}),
            "power.occluded: unknown field \"after_s\"",
        ),
        (
            json!({"idle":{"mode":"off"}}),
            "power: unknown field \"idle\"",
        ),
        (json!("pause"), "expected struct OutputPower"),
    ];
    for (power, expected) in cases {
        let message = error(&document(Some(power.clone()), None));
        assert!(message.contains(expected), "{power}: {message}");
    }
    let cases = [
        (
            json!({"power":{"idle":{"mode":"pause","after_s":29}}}),
            "manager.power.idle.after_s must be an integer in 30..86400",
        ),
        (
            json!({"power":{"idle":{"mode":"pause","after_s":86401}}}),
            "manager.power.idle.after_s must be an integer in 30..86400",
        ),
        (
            json!({"power":{"battery":{"mode":"off","after_s":60}}}),
            "manager.power.battery: unknown field \"after_s\"",
        ),
        (
            json!({"power":{"locked":{"mode":"pause","fps":5}}}),
            "manager.power.locked.fps is only allowed with mode \"reduce\"",
        ),
        (
            json!({"power":{"occluded":{"mode":"off"}}}),
            "manager.power: unknown field \"occluded\"",
        ),
        (json!({"powre":{}}), "manager: unknown field \"powre\""),
    ];
    for (manager, expected) in cases {
        let message = error(&document(None, Some(manager.clone())));
        assert!(message.contains(expected), "{manager}: {message}");
    }
}

/// Every protocol default, written explicitly, means what the manager applies
/// when the key is absent; a client that shows `*_or_default()` shows what
/// runs.
#[test]
fn defaults_are_the_protocol_ones() {
    use crate::config::CURRENT_VERSION;
    use wlr_control::protocol::{
        Assignment as WireAssignment, IdlePolicy, ManagerPower as WireManager,
        OutputPower as WireOutput, PowerPolicy, WallpaperAudio as WireAudio,
    };
    let manager = |power: Value| {
        ManagerPower::from_document(&json!({"manager":{"power":power}}))
            .unwrap()
            .unwrap()
    };
    let absent = manager(json!({}));
    assert_eq!(absent, ManagerPower::default());
    assert_eq!(
        absent,
        manager(json!({"idle": serde_json::to_value(WireManager::DEFAULT_IDLE).unwrap()}))
    );
    assert_eq!(
        absent,
        manager(json!({"locked": serde_json::to_value(WireManager::DEFAULT_LOCKED).unwrap()}))
    );
    assert_eq!(
        absent,
        manager(json!({"battery": serde_json::to_value(WireManager::DEFAULT_BATTERY).unwrap()}))
    );
    assert_eq!(
        absent.idle_after_s,
        WireManager::default()
            .idle_or_default()
            .after_s_or_default()
    );
    assert_eq!(
        manager(json!({"idle":{"mode":"pause"}})).idle_after_s,
        IdlePolicy::DEFAULT_AFTER_S
    );

    let output =
        |power: Option<Value>| Config::parse(&document(power, None)).unwrap().assignments[0].power;
    let absent = output(None);
    assert_eq!(
        absent,
        output(Some(
            json!({"occluded": serde_json::to_value(WireOutput::DEFAULT_OCCLUDED).unwrap()})
        ))
    );
    assert_eq!(
        absent,
        output(Some(
            json!({"fullscreen": serde_json::to_value(WireOutput::DEFAULT_FULLSCREEN).unwrap()})
        ))
    );
    assert_eq!(
        output(Some(json!({"fullscreen":{"mode":"reduce"}}))).fullscreen,
        Action::Reduce(PowerPolicy::DEFAULT_REDUCE_FPS)
    );

    let assignment = |extra: Value| {
        let mut value = json!({"output":"eDP-1","project":"/p"});
        value
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let document = json!({"version":CURRENT_VERSION,"assignments":[value]});
        Config::parse(&serde_json::to_vec(&document).unwrap())
            .unwrap()
            .assignments
            .remove(0)
    };
    assert_eq!(assignment(json!({})).fps, WireAssignment::DEFAULT_FPS);
    let audio = crate::config::WallpaperAudio::parse(&json!({})).unwrap();
    assert_eq!(audio.analysis, WireAudio::default().analysis_or_default());
    assert_eq!(
        audio,
        crate::config::WallpaperAudio::parse(&json!({"analysis": WireAudio::DEFAULT_ANALYSIS}))
            .unwrap()
    );
}

/// The session lock pauses unless configured otherwise, as the protocol says.
#[test]
fn locked_without_key_pauses() {
    let power = ManagerPower::from_document(&json!({"manager":{"power":{}}}))
        .unwrap()
        .unwrap();
    assert_eq!(power.locked, Action::Pause);
    assert_eq!(
        wlr_control::protocol::ManagerPower::default().locked_or_default(),
        wlr_control::protocol::PowerPolicy::PAUSE
    );
}

/// Shared processes are enabled by default and the opt-out is saved.
#[test]
fn shared_processes_is_on_by_default() {
    let current = crate::config::CURRENT_VERSION;
    let parse = |value: Value| ManagerPower::from_document(&value);
    let on = parse(json!({"version":current,"manager":{}}))
        .unwrap()
        .unwrap();
    assert!(on.shared_processes);
    assert_eq!(
        on.value(),
        json!({"power":{}}),
        "the default is not written"
    );
    let off = parse(json!({"version":current,"manager":{"shared_processes":false}}))
        .unwrap()
        .unwrap();
    assert!(!off.shared_processes);
    assert_eq!(off.value(), json!({"power":{},"shared_processes":false}));
    // A `set-settings` section has no version: the current one.
    assert!(
        !parse(json!({"manager":{"shared_processes":false}}))
            .unwrap()
            .unwrap()
            .shared_processes
    );
    assert!(parse(json!({"version":current,"manager":{"shared_processes":1}})).is_err());
    // A saved document round-trips the setting.
    let bytes = serde_json::to_vec(
        &json!({"version":current,"assignments":[],"manager":{"shared_processes":false}}),
    )
    .unwrap();
    let canonical =
        crate::config::canonical_desired(&serde_json::from_slice(&bytes).unwrap()).unwrap();
    assert_eq!(canonical["manager"]["shared_processes"], false);
}

#[test]
fn automute_defaults_to_on_and_is_omitted_from_saved_config() {
    let defaults = ManagerPower::default();
    assert!(defaults.automute);
    assert_eq!(defaults.value(), json!({"power":{}}));
    for manager in [
        json!({}),
        json!({"audio":{}}),
        json!({"audio":{"automute":true}}),
    ] {
        let mut document = json!({"version":11,"assignments":[],"manager":manager});
        let parsed = ManagerPower::from_document(&document).unwrap().unwrap();
        assert!(parsed.automute, "{document}");
        parsed.store_into(&mut document);
        assert_eq!(document, json!({"version":11,"assignments":[]}));
    }
}

#[test]
fn automute_off_round_trips_through_settings_and_desired_config() {
    let settings = json!({"manager":{"audio":{"automute":false}}});
    let parsed = ManagerPower::from_document(&settings).unwrap().unwrap();
    assert!(!parsed.automute);
    let encoded = json!({"power":{},"audio":{"automute":false}});
    assert_eq!(parsed.value(), encoded);
    let mut desired = json!({"version":11,"assignments":[]});
    parsed.store_into(&mut desired);
    assert_eq!(desired["manager"], encoded);
    assert_eq!(ManagerPower::from_document(&desired).unwrap(), Some(parsed));
    assert_eq!(crate::config::canonical_desired(&desired).unwrap(), desired);
}

#[test]
fn manager_audio_rejects_unknown_keys_and_non_boolean_automute() {
    for (audio, message) in [
        (json!({"foo":false}), "manager.audio: unknown field \"foo\""),
        (
            json!({"automute":1}),
            "manager.audio.automute must be a boolean",
        ),
        (
            json!({"automute":null}),
            "manager.audio.automute must be a boolean",
        ),
        (json!(false), "manager.audio must be an object"),
    ] {
        let document = json!({"manager":{"audio":audio}});
        let error = ManagerPower::from_document(&document).unwrap_err();
        assert_eq!(error.to_string(), message, "{document}");
    }
}

#[test]
fn pointer_toggle_manager_off_round_trips_and_on_is_implicit() {
    let parse = |value: Value| ManagerPower::from_document(&value);
    let off = parse(json!({"manager":{"pointer":false}}))
        .unwrap()
        .unwrap();
    assert_eq!(off.value(), json!({"power":{},"pointer":false}));
    let on = parse(json!({"manager":{"pointer":true}})).unwrap().unwrap();
    assert_eq!(on.value(), json!({"power":{}}));
    for invalid in [json!(null), json!("false"), json!(0)] {
        assert!(parse(json!({"manager":{"pointer":invalid}})).is_err());
    }
}

/// `manager.recent`: 8 wallpapers for 10 minutes unless set; only what
/// differs is saved.
#[test]
fn recent_wallpapers_have_defaults_and_bounds() {
    let parse = |recent: Value| ManagerPower::from_document(&json!({"manager":{"recent":recent}}));
    let recent = |value: Value| parse(value).unwrap().unwrap().recent;
    assert_eq!((recent(json!({})).keep, recent(json!({})).for_s), (8, 600));
    for (given, saved) in [
        (json!({"keep":8,"for_s":600}), json!({"power":{}})),
        (json!({"keep":0}), json!({"power":{},"recent":{"keep":0}})),
        (
            json!({"keep":32,"for_s":86400}),
            json!({"power":{},"recent":{"keep":32,"for_s":86400}}),
        ),
    ] {
        let power = parse(given.clone()).unwrap().unwrap();
        assert_eq!(power.value(), saved, "{given}");
        assert_eq!(
            ManagerPower::from_document(&json!({"manager":saved})).unwrap(),
            Some(power)
        );
    }
    for (invalid, message) in [
        (
            json!({"keep":33}),
            "manager.recent.keep must be an integer in 0..32",
        ),
        (
            json!({"keep":null}),
            "manager.recent.keep must be an integer in 0..32",
        ),
        (
            json!({"for_s":59}),
            "manager.recent.for_s must be an integer in 60..86400",
        ),
        (json!({"kept":1}), "manager.recent: unknown field \"kept\""),
        (json!(8), "manager.recent must be an object"),
    ] {
        assert_eq!(parse(invalid).unwrap_err().to_string(), message);
    }
}
