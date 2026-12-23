use std::{
    fs,
    os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt, symlink},
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use crate::config::{Config, Durability, MAX_BYTES, Store};
use serde_json::json;

static NEXT: AtomicU64 = AtomicU64::new(0);
struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let path = crate::memory_dir::root().join(format!(
            "wlr-manager-config-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        Self(path)
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn example() -> serde_json::Value {
    json!({"version":11,"assignments":[{
        "output":"eDP-1","project":"/wallpaper-manager-fixture/scene",
        "assets":"/wallpaper-manager-fixture/assets","fps":60,
        "web":{"timezone":"Asia/Yekaterinburg"}
    }]})
}

#[test]
fn pointer_toggle_assignment_defaults_to_on_and_only_saves_off() {
    let parse = |value: &serde_json::Value| Config::parse(&serde_json::to_vec(value).unwrap());
    let original = parse(&example()).unwrap();
    assert!(original.assignments[0].pointer);
    let mut value = example();
    value["assignments"][0]["pointer"] = json!(true);
    assert_eq!(parse(&value).unwrap(), original);
    assert!(
        original.assignments[0]
            .value()
            .unwrap()
            .get("pointer")
            .is_none()
    );

    value["assignments"][0]["pointer"] = json!(false);
    let off = parse(&value).unwrap();
    assert!(!off.assignments[0].pointer);
    assert_eq!(off.assignments[0].value().unwrap()["pointer"], false);
    assert_eq!(Config::parse(&off.encode().unwrap()).unwrap(), off);
    for invalid in [json!(null), json!(1), json!("false")] {
        value["assignments"][0]["pointer"] = invalid;
        assert!(parse(&value).is_err());
    }
    let mut obsolete = example();
    obsolete["assignments"][0]["pointer_policy"] = json!("passthrough");
    let error = parse(&obsolete).unwrap_err();
    assert!(format!("{error:#}").contains("unknown config field \"pointer_policy\""));
}

#[test]
fn persisted_assignments_roundtrip() {
    let original = Config::parse(&serde_json::to_vec(&example()).unwrap()).unwrap();
    assert_eq!(
        Config::parse(&original.encode().unwrap()).unwrap(),
        original
    );
}

#[test]
fn encode_omits_unset_assets_web_and_timezone() {
    // Decision `protocol/one-assignment-validator-over-wire-type`: the saved
    // form is the wire serialization, which leaves unset optional fields out.
    let config = Config::parse(
        &serde_json::to_vec(&json!({"version":11,"assignments":[
            {"output":"eDP-1","project":"/fixture/scene","assets":null,"web":null},
            {"output":"HDMI-A-1","project":"/fixture/web","web":{"renderer_policy":"software"}}
        ]}))
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        String::from_utf8(config.encode().unwrap()).unwrap(),
        r#"{
  "assignments": [
    {
      "fps": 30,
      "output": "eDP-1",
      "project": "/fixture/scene"
    },
    {
      "fps": 30,
      "output": "HDMI-A-1",
      "project": "/fixture/web",
      "web": {
        "renderer_policy": "software"
      }
    }
  ],
  "version": 11
}
"#
    );
}

#[test]
fn null_fps_is_the_same_as_an_absent_fps() {
    let parse = |assignment| {
        let value = json!({"version":11,"assignments":[assignment]});
        Config::parse(&serde_json::to_vec(&value).unwrap()).unwrap()
    };
    let mut assignment = json!({"output":"A","project":"/fixture"});
    let cap = parse(assignment.clone());
    assert_eq!(cap.assignments[0].fps, 30);
    assignment["fps"] = json!(null);
    assert_eq!(parse(assignment.clone()), cap);

    assignment["fps_mode"] = json!("refresh-divisor");
    assignment["divisor"] = json!(3);
    let divided = parse(assignment.clone());
    assignment.as_object_mut().unwrap().remove("fps");
    assert_eq!(parse(assignment), divided);
    assert_eq!(divided.assignments[0].fps_mode.divisor().unwrap().get(), 3);
}

#[test]
fn programmatic_non_utf8_path_is_fallible_without_lossy_conversion() {
    use std::{ffi::OsString, os::unix::ffi::OsStringExt};
    let mut config = Config::parse(&serde_json::to_vec(&example()).unwrap()).unwrap();
    config.assignments[0].project = PathBuf::from(OsString::from_vec(b"/fixture/\xff".to_vec()));
    assert!(config.encode().is_err());
}

#[test]
fn invalid_settings_versions_duplicates_and_unknown_fields_are_explicit_errors() {
    let mut cases = Vec::new();
    let mut invalid = example();
    invalid["version"] = json!(null);
    cases.push(invalid);
    let mut invalid = example();
    invalid["typo"] = json!(true);
    cases.push(invalid);
    let mut invalid = example();
    invalid["assignments"][0]["project"] = json!("relative");
    cases.push(invalid);
    let mut invalid = example();
    invalid["assignments"][0]["fps"] = json!(0);
    cases.push(invalid);
    let mut invalid = example();
    invalid["assignments"][0]["audio"]["volume"] = json!(101);
    cases.push(invalid);
    let mut invalid = example();
    invalid["assignments"][0]["audio"]["mute"] = json!("yes");
    cases.push(invalid);
    let mut invalid = example();
    invalid["assignments"][0]["audio"]["group"] = json!("bad/group");
    cases.push(invalid);
    let mut invalid = example();
    invalid["assignments"][0]["output"] = json!("HDMI\n-1");
    cases.push(invalid);
    let mut invalid = example();
    invalid["assignments"][0]["web"]["timezone"] = json!(42);
    cases.push(invalid);
    let mut invalid = example();
    let duplicate = invalid["assignments"][0].clone();
    invalid["assignments"]
        .as_array_mut()
        .unwrap()
        .push(duplicate);
    cases.push(invalid);
    for invalid in cases {
        assert!(
            Config::parse(&serde_json::to_vec(&invalid).unwrap()).is_err(),
            "{invalid}"
        );
    }
    assert!(Config::parse(&vec![b' '; MAX_BYTES + 1]).is_err());
}

fn durable(outcome: Durability) {
    match outcome {
        Durability::Durable => {}
        Durability::VisibleNotSynced(reason) => panic!("directory sync: {reason}"),
    }
}

#[test]
fn atomic_store_is_private_exclusive_and_oversize_failure_preserves_old_bytes() {
    let fixture = Fixture::new();
    let path = fixture.0.join("state");
    let store = Store::open(&path).unwrap();
    assert!(
        Store::open(&path).is_err(),
        "second writer must not acquire ownership"
    );
    assert!(store.read().unwrap().is_none());
    durable(store.replace(b"committed old").unwrap());
    assert!(store.replace(&vec![0; MAX_BYTES + 1]).is_err());
    assert_eq!(store.read().unwrap().unwrap(), b"committed old");
    durable(store.replace(b"committed new").unwrap());
    assert_eq!(store.read().unwrap().unwrap(), b"committed new");
    assert_eq!(
        fs::metadata(path.join("manager.json")).unwrap().mode() & 0o777,
        0o600
    );
    drop(store);
    let reopened = Store::reopen(&path).unwrap();
    assert_eq!(reopened.read().unwrap().unwrap(), b"committed new");
}

#[test]
fn previous_boot_store_schema_is_set_aside() {
    let fixture = Fixture::new();
    let path = fixture.0.join("state");
    let store = Store::open(&path).unwrap();
    let previous = br#"{"version":5,"desired":"opaque"}"#;
    durable(store.replace(previous).unwrap());

    store.prepare_boot_store().unwrap();

    assert!(store.read().unwrap().is_none());
    assert_eq!(
        fs::read(path.join("manager.json.old-v5")).unwrap(),
        previous
    );
}

#[test]
fn symlinks_hardlinks_and_public_directories_cannot_redirect_state() {
    let fixture = Fixture::new();
    let state = fixture.0.join("state");
    let store = Store::open(&state).unwrap();
    let outside = fixture.0.join("outside");
    fs::write(&outside, b"untouched").unwrap();
    symlink(&outside, state.join("manager.json")).unwrap();
    assert!(store.read().is_err());
    assert!(store.replace(b"replacement").is_err());
    assert_eq!(fs::read(&outside).unwrap(), b"untouched");
    fs::remove_file(state.join("manager.json")).unwrap();
    fs::set_permissions(&outside, fs::Permissions::from_mode(0o600)).unwrap();
    fs::hard_link(&outside, state.join("manager.json")).unwrap();
    assert!(store.read().is_err());
    assert!(store.replace(b"replacement").is_err());
    drop(store);
    fs::set_permissions(&state, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(Store::open(&state).is_err());
    symlink(&state, fixture.0.join("alias")).unwrap();
    assert!(Store::open(&fixture.0.join("alias")).is_err());
}

#[test]
fn desired_rejects_installation_helper_paths() {
    for (old, expected) in [
        (
            json!({"output":"A","project":"/p","shader_worker":"/w"}),
            "unknown config field \"shader_worker\"",
        ),
        (
            json!({"output":"A","project":"/p","script_worker":"/w"}),
            "unknown config field \"script_worker\"",
        ),
        (
            json!({"output":"A","project":"/p","web":{"helper":"/h"}}),
            "web: unknown field \"helper\"",
        ),
        (
            json!({"output":"A","project":"/p","web":{"runtime":"/r"}}),
            "web: unknown field \"runtime\"",
        ),
    ] {
        let error =
            Config::parse(&serde_json::to_vec(&json!({"version":11,"assignments":[old]})).unwrap())
                .unwrap_err();
        assert!(format!("{error:#}").contains(expected), "{error:#}");
    }
}

#[test]
fn presentation_mode_defaults_and_roundtrips_without_changing_upper_cap() {
    let base = br#"{"version":11,"assignments":[{"output":"CPU","project":"/fixture","fps":180}]}"#;
    let mut parsed = Config::parse(base).unwrap();
    assert_eq!(
        parsed.assignments[0].presentation_mode,
        crate::presentation::Mode::Source
    );
    assert_eq!(parsed.assignments[0].fps, 180);
    parsed.assignments[0].presentation_mode = crate::presentation::Mode::Fixed;
    let bytes = parsed.encode().unwrap();
    assert_eq!(Config::parse(&bytes).unwrap(), parsed);
    let mut value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    value["assignments"][0]["presentation_mode"] = json!(null);
    assert_eq!(
        Config::parse(&serde_json::to_vec(&value).unwrap()).unwrap(),
        Config::parse(base).unwrap()
    );
    for invalid in [json!("auto"), json!(15)] {
        value["assignments"][0]["presentation_mode"] = invalid;
        assert!(Config::parse(&serde_json::to_vec(&value).unwrap()).is_err());
    }
}

#[test]
fn web_renderer_defaults_to_hardware_and_explicit_policies_roundtrip() {
    use crate::config::WebRendererPolicy;
    let default = Config::parse(&serde_json::to_vec(&example()).unwrap()).unwrap();
    assert_eq!(
        default.assignments[0].web.as_ref().unwrap().renderer_policy,
        WebRendererPolicy::Hardware
    );
    let mut value = example();
    value["assignments"][0]["web"]["renderer_policy"] = json!(null);
    assert_eq!(
        Config::parse(&serde_json::to_vec(&value).unwrap()).unwrap(),
        default
    );
    for (name, expected) in [
        ("software", WebRendererPolicy::Software),
        ("hardware", WebRendererPolicy::Hardware),
    ] {
        let mut value = example();
        value["assignments"][0]["web"]["renderer_policy"] = json!(name);
        let config = Config::parse(&serde_json::to_vec(&value).unwrap()).unwrap();
        assert_eq!(
            config.assignments[0].web.as_ref().unwrap().renderer_policy,
            expected
        );
        let encoded = config.encode().unwrap();
        let value: serde_json::Value = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(value["assignments"][0]["web"]["renderer_policy"], name);
        assert_eq!(Config::parse(&encoded).unwrap(), config);
    }
}

#[test]
fn web_renderer_rejects_unknown_and_nonstring_values() {
    for invalid in [json!("auto"), json!("Hardware"), json!(true), json!(1)] {
        let mut value = example();
        value["assignments"][0]["web"]["renderer_policy"] = invalid;
        assert!(
            Config::parse(&serde_json::to_vec(&value).unwrap()).is_err(),
            "{value}"
        );
    }
}

#[test]
fn fps_mode_is_optional_per_output_closed_and_omitted_when_default() {
    use wlr_platform::{FpsMode, RefreshDivisor};
    let base = br#"{"version":11,"assignments":[{"output":"A","project":"/fixture","fps":60},{"output":"B","project":"/fixture","fps_mode":"refresh-divisor","divisor":3}]}"#;
    let parsed = Config::parse(base).unwrap();
    assert_eq!(parsed.assignments[0].fps_mode, FpsMode::Cap);
    assert_eq!(
        parsed.assignments[0].fps, 60,
        "the mode never rewrites the cap"
    );
    assert_eq!(
        parsed.assignments[1].fps_mode,
        FpsMode::RefreshDivisor(RefreshDivisor::new(3).unwrap())
    );
    assert_eq!(
        parsed.assignments[1].fps, 80,
        "the producer cap follows the divisor: 240 / 3"
    );
    let bytes = parsed.encode().unwrap();
    assert_eq!(Config::parse(&bytes).unwrap(), parsed);
    let encoded: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(encoded["version"], crate::config::document_version());
    assert!(encoded["assignments"][0].get("fps_mode").is_none());
    assert!(encoded["assignments"][0].get("divisor").is_none());
    assert_eq!(encoded["assignments"][1]["fps_mode"], "refresh-divisor");
    assert_eq!(encoded["assignments"][1]["divisor"], 3);
    assert!(
        encoded["assignments"][1].get("fps").is_none(),
        "no fps beside the divisor"
    );
    let explicit_cap =
        br#"{"version":11,"assignments":[{"output":"A","project":"/fixture","fps_mode":"cap"}]}"#;
    assert_eq!(
        Config::parse(explicit_cap).unwrap().assignments[0].fps_mode,
        FpsMode::Cap
    );
    let mut bad: serde_json::Value = serde_json::from_slice(base).unwrap();
    for value in [
        json!("divisor"),
        json!("Cap"),
        json!(2),
        json!(null),
        json!(true),
    ] {
        bad["assignments"][1]["fps_mode"] = value;
        assert!(Config::parse(&serde_json::to_vec(&bad).unwrap()).is_err());
    }
    let newer = format!(
        r#"{{"version":{},"assignments":[]}}"#,
        crate::config::CURRENT_VERSION + 1
    );
    assert!(Config::parse(newer.as_bytes()).is_err());
    let unknown_mode = br#"{"version":11,"assignments":[{"output":"A","project":"/fixture","fps":30,"fps_mode":"output"}]}"#;
    let error = format!("{:#}", Config::parse(unknown_mode).unwrap_err());
    assert!(error.contains("unknown variant `output`"), "{error}");
}

#[test]
fn divisor_schema_requires_the_mode_and_refuses_fps_and_out_of_range() {
    use crate::config::RuntimeConfig;
    let refusal = |extra: serde_json::Value, expected: &str| {
        let mut assignment = json!({"output":"HDMI-A-1","project":"/fixture"});
        for (key, value) in extra.as_object().unwrap() {
            assignment[key] = value.clone();
        }
        let config = json!({"version":11,"assignments":[
            {"output":"DP-1","project":"/fixture"}, assignment]});
        let error = RuntimeConfig::parse(&serde_json::to_vec(&config).unwrap())
            .expect_err("invalid divisor settings must be refused");
        let message = format!("{error:#}");
        assert!(
            message.contains(r#"assignment 1 (output "HDMI-A-1")"#) && message.contains(expected),
            "{extra}: {message}"
        );
    };
    // A divisor without its mode, or with another mode.
    refusal(
        json!({"divisor":2}),
        r#"divisor is only valid with fps_mode "refresh-divisor""#,
    );
    refusal(
        json!({"fps_mode":"cap","divisor":2}),
        r#"divisor is only valid with fps_mode "refresh-divisor""#,
    );
    // The mode without a divisor, and fps beside it.
    refusal(
        json!({"fps_mode":"refresh-divisor"}),
        r#"fps_mode "refresh-divisor" requires divisor 1..8"#,
    );
    refusal(
        json!({"fps_mode":"refresh-divisor","divisor":2,"fps":60}),
        r#"fps is not valid with fps_mode "refresh-divisor""#,
    );
    refusal(
        json!({"fps_mode":"refresh-divisor","fps":60}),
        r#"fps_mode "refresh-divisor" requires divisor 1..8"#,
    );
    // Out of range and not an integer.
    for divisor in [json!(0), json!(9)] {
        refusal(
            json!({"fps_mode":"refresh-divisor","divisor":divisor}),
            "divisor must be in 1..8",
        );
    }
    for divisor in [json!(256), json!(-1), json!(2.5), json!("2")] {
        refusal(
            json!({"fps_mode":"refresh-divisor","divisor":divisor}),
            "expected u8",
        );
    }
    refusal(
        json!({"fps_mode":"refresh-divisor","divisor":null}),
        r#"fps_mode "refresh-divisor" requires divisor 1..8"#,
    );
    // Every divisor 1..=8 is accepted.
    for divisor in 1..=8 {
        let config = json!({"version":11,"assignments":[
            {"output":"A","project":"/fixture","fps_mode":"refresh-divisor","divisor":divisor}]});
        let parsed = Config::parse(&serde_json::to_vec(&config).unwrap()).unwrap();
        assert_eq!(
            parsed.assignments[0]
                .fps_mode
                .divisor()
                .map(wlr_platform::RefreshDivisor::get),
            Some(divisor)
        );
    }
}

#[test]
fn manager_refuses_bad_fps_and_fps_mode_naming_the_assignment_and_rule() {
    // `manager apply` validates with RuntimeConfig::parse before sending, and the
    // server parses again; both paths share this parser and its messages.
    use crate::config::RuntimeConfig;
    for (fps, mode, expected) in [
        (json!(0), json!("cap"), "fps must be in 1..240"),
        (json!(241), json!("cap"), "fps must be in 1..240"),
        (json!(60.5), json!("cap"), "expected u32"),
        (json!("60"), json!("cap"), "expected u32"),
        (json!(60), json!("divisor"), "unknown variant `divisor`"),
        (json!(60), json!(2), "expected a FpsMode code"),
        (json!(60), json!("Output"), "unknown variant `Output`"),
        (json!(300), json!("output"), "unknown variant `output`"),
    ] {
        let config = json!({"version":11,"assignments":[
            {"output":"DP-1","project":"/fixture"},
            {"output":"HDMI-A-1","project":"/fixture","fps":fps,"fps_mode":mode}
        ]});
        let error = RuntimeConfig::parse(&serde_json::to_vec(&config).unwrap())
            .expect_err("invalid frame-rate settings must be refused");
        let message = format!("{error:#}");
        assert!(
            message.contains(r#"assignment 1 (output "HDMI-A-1")"#) && message.contains(expected),
            "{fps} {mode}: {message}"
        );
    }
}

#[test]
fn video_color_defaults_to_gpu_and_only_cpu_is_persisted() {
    use crate::video::VideoColor;
    let original = Config::parse(&serde_json::to_vec(&example()).unwrap()).unwrap();
    assert_eq!(original.assignments[0].video_color, VideoColor::Gpu);
    let encoded: serde_json::Value = serde_json::from_slice(&original.encode().unwrap()).unwrap();
    assert!(encoded["assignments"][0].get("video_color").is_none());
    for (name, expected) in [("gpu", VideoColor::Gpu), ("cpu", VideoColor::Cpu)] {
        let mut value = example();
        value["assignments"][0]["video_color"] = json!(name);
        let config = Config::parse(&serde_json::to_vec(&value).unwrap()).unwrap();
        assert_eq!(config.assignments[0].video_color, expected);
        assert_eq!(Config::parse(&config.encode().unwrap()).unwrap(), config);
    }
    for invalid in [json!(null), json!(true), json!("auto"), json!("GPU")] {
        let mut value = example();
        value["assignments"][0]["video_color"] = invalid;
        assert!(Config::parse(&serde_json::to_vec(&value).unwrap()).is_err());
    }
}

/// Sound analysis defaults to the default monitor, and the opt-out is saved
/// in the wallpaper record.
#[test]
fn audio_analysis_is_on_by_default_and_can_be_disabled() {
    use crate::config::Wallpapers;
    let key = std::path::Path::new("/fixture");
    let audio = |settings: serde_json::Value| {
        Wallpapers::edits_from_document(&json!({"wallpapers":{"/fixture":{"audio":settings}}}))
            .map(|records| records[key].clone())
    };
    assert_eq!(
        audio(json!({"source":null})).unwrap().analysis_source(),
        Some("default-monitor")
    );
    assert_eq!(
        audio(json!({"source":"m.monitor"}))
            .unwrap()
            .analysis_source(),
        Some("m.monitor")
    );
    let off = audio(json!({"analysis":false,"source":"m.monitor"})).unwrap();
    assert!(!off.analysis);
    assert_eq!(off.analysis_source(), None);
    assert!(audio(json!({"analysis":"off"})).is_err());
    let document = json!({"version":11,"assignments":[
        {"output":"A","project":"/fixture"},{"output":"B","project":"/other"}],
        "wallpapers":{"/fixture":{"audio":{"analysis":false}},"/other":{"audio":{"analysis":true}}}});
    let canonical = crate::config::canonical_desired(&document).unwrap();
    assert_eq!(canonical["version"], crate::config::CURRENT_VERSION);
    assert_eq!(
        canonical["wallpapers"],
        json!({"/fixture":{"audio":{"analysis":false}}}),
        "the default record is dropped, the opt-out is kept"
    );
    assert_eq!(
        crate::config::canonical_desired(&canonical).unwrap(),
        canonical
    );
}

/// Sound belongs to the wallpaper (decision `audio/sound-belongs-to-wallpaper`):
/// an assignment refuses `audio`, a record refuses `group`, keys are absolute
/// and bounded, and records with only defaults are not kept.
#[test]
fn wallpaper_records_are_strict_and_drop_defaults() {
    use crate::config::{WallpaperAudio, Wallpapers};
    let parse = |value: serde_json::Value| Config::parse(&serde_json::to_vec(&value).unwrap());
    let error = parse(json!({"version":11,"assignments":[
        {"output":"A","project":"/fixture","audio":{"volume":30}}]}))
    .unwrap_err();
    assert!(format!("{error:#}").contains("unknown config field \"audio\""));
    let with = |wallpapers: serde_json::Value| {
        parse(
            json!({"version":11,"assignments":[{"output":"A","project":"/fixture"}],
            "wallpapers":wallpapers}),
        )
    };
    assert!(with(json!({"/fixture":{"audio":{"volume":30,"mute":true,"sink":"s"}}})).is_ok());
    for invalid in [
        json!({"/fixture":{"audio":{"group":"desk"}}}),
        json!({"/fixture":{"audio":{"volume":101}}}),
        json!({"/fixture":{"volume":30}}),
        json!({"relative/fixture":{"audio":{"volume":30}}}),
        json!([]),
    ] {
        assert!(with(invalid.clone()).is_err(), "{invalid}");
    }
    let many: serde_json::Map<_, _> = (0..=wlr_control::protocol::MAX_OUTPUTS)
        .map(|index| (format!("/fixture/{index}"), json!({"audio":{"volume":1}})))
        .collect();
    assert!(with(serde_json::Value::Object(many)).is_err());

    let document = json!({"wallpapers":{
        "/quiet":{"audio":{}},"/rain":{"audio":{"volume":26,"mute":false}}}});
    let records = Wallpapers::from_document(&document).unwrap();
    assert_eq!(
        records.keys().collect::<Vec<_>>(),
        [std::path::Path::new("/rain")]
    );
    assert_eq!(
        records.audio(std::path::Path::new("/quiet")),
        WallpaperAudio::default()
    );
    let edits = Wallpapers::edits_from_document(&document).unwrap();
    assert!(
        edits[std::path::Path::new("/quiet")].is_default(),
        "an edit keeps the reset"
    );
    let mut stored = json!({"version":11,"assignments":[]});
    records.store_into(&mut stored).unwrap();
    assert_eq!(
        stored["wallpapers"],
        json!({"/rain":{"audio":{"volume":26}}})
    );
    Wallpapers::default().store_into(&mut stored).unwrap();
    assert!(stored.get("wallpapers").is_none());
}

/// A workshop preset and its base project are one wallpaper: one key.
#[test]
fn preset_and_its_base_share_one_wallpaper_key() {
    let fixture = Fixture::new();
    let base = fixture.0.join("base");
    let preset = fixture.0.join("preset");
    fs::create_dir(&base).unwrap();
    fs::create_dir(&preset).unwrap();
    fs::write(
        base.join("project.json"),
        br#"{"type":"scene","file":"scene.json"}"#,
    )
    .unwrap();
    fs::write(
        preset.join("project.json"),
        br#"{"dependency":"base","preset":{}}"#,
    )
    .unwrap();
    let assignment = |output: &str, project: &std::path::Path| {
        Config::parse(
            &serde_json::to_vec(&json!({"version":11,"assignments":[{
                "output":output,"project":project,"dependencies":[["base",base]]}]}))
            .unwrap(),
        )
        .unwrap()
        .assignments
        .remove(0)
    };
    let base_key = crate::config::wallpaper_key(&assignment("A", &base)).unwrap();
    let preset_key = crate::config::wallpaper_key(&assignment("B", &preset)).unwrap();
    assert_eq!(base_key, base.canonicalize().unwrap());
    assert_eq!(preset_key, base_key);
}

/// Playback rate uses the 0.01 grid within 0.25..=4 and omits normal speed.
#[test]
fn playback_rate_is_written_only_when_not_normal() {
    use wlr_control::protocol::PlaybackRate;
    let parse = |value: serde_json::Value| Config::parse(&serde_json::to_vec(&value).unwrap());
    let with_rate = |rate: serde_json::Value| {
        parse(json!({"version":11,"assignments":[
            {"output":"A","project":"/fixture","playback_rate":rate}]}))
    };
    let rate = with_rate(json!(1.5)).unwrap().assignments[0].playback_rate;
    assert_eq!(rate.map(PlaybackRate::hundredths), Some(150));
    for normal in [json!(1), json!(null)] {
        assert_eq!(
            with_rate(normal).unwrap().assignments[0].playback_rate,
            None
        );
    }
    for bad in [json!(0.24), json!(4.01), json!(1.005), json!("2")] {
        assert!(with_rate(bad.clone()).is_err(), "{bad}");
    }
    let config = parse(json!({"version":11,"assignments":[
        {"output":"A","project":"/fixture","playback_rate":0.25},
        {"output":"B","project":"/fixture","playback_rate":1.0}]}))
    .unwrap();
    let encoded: serde_json::Value = serde_json::from_slice(&config.encode().unwrap()).unwrap();
    assert_eq!(encoded["version"], crate::config::CURRENT_VERSION);
    assert_eq!(encoded["assignments"][0]["playback_rate"], json!(0.25));
    assert!(encoded["assignments"][1].get("playback_rate").is_none());
    assert_eq!(parse(encoded).unwrap(), config);
}

#[test]
fn saved_state_holds_current_configs_without_groups() {
    use crate::config::recovery_state;
    let desired = json!({"version":11,"assignments":[{"output":"A","project":"/fixture"}]});
    let state = |version: u64, next: &serde_json::Value| {
        serde_json::to_vec(&json!({"version":version,"revision":7,"confirmed":desired,
            "previous_confirmed":desired,"desired":next,"enabled":["A"],
            "runtime_active":false,"failures":{}}))
        .unwrap()
    };
    assert!(recovery_state(&state(crate::config::STORE_VERSION, &desired)).is_ok());
    assert!(
        recovery_state(&state(crate::config::STORE_VERSION - 1, &desired)).is_err(),
        "an older Store is never read"
    );
    let mut with_sound = desired.clone();
    with_sound["wallpapers"] = json!({"/fixture":{"audio":{"volume":26}},
        "/other":{"audio":{"volume":30}}});
    let remembered = |recency: Option<serde_json::Value>| {
        let mut document: serde_json::Value =
            serde_json::from_slice(&state(crate::config::STORE_VERSION, &with_sound)).unwrap();
        if let Some(recency) = recency {
            document["wallpaper_recency"] = recency;
        }
        crate::config::parse_boot_state(&serde_json::to_vec(&document).unwrap())
    };
    let (_, boot) = remembered(Some(json!(["/other", "/fixture"]))).unwrap();
    assert_eq!(
        boot.wallpapers
            .audio(std::path::Path::new("/fixture"))
            .volume,
        26
    );
    assert_eq!(
        boot.wallpapers.oldest_first().collect::<Vec<_>>(),
        [
            std::path::Path::new("/other"),
            std::path::Path::new("/fixture")
        ],
        "the saved order is read"
    );
    for bad in [
        None,
        Some(json!(["/fixture"])),
        Some(json!(["/fixture", "/fixture"])),
        Some(json!(["/fixture", "/other", "/third"])),
        Some(json!(["/fixture", "/third"])),
        Some(json!("/fixture")),
    ] {
        assert!(remembered(bad.clone()).is_err(), "{bad:?}");
    }
    let mut document: serde_json::Value =
        serde_json::from_slice(&state(crate::config::STORE_VERSION, &desired)).unwrap();
    document["wallpaper_recency"] = json!([]);
    assert!(
        crate::config::parse_boot_state(&serde_json::to_vec(&document).unwrap()).is_err(),
        "recency without records"
    );
    let mut grouped = desired.clone();
    grouped["groups"] = json!([{"id":"desk","members":["A"]}]);
    assert!(recovery_state(&state(crate::config::STORE_VERSION, &grouped)).is_err());
}

#[test]
fn only_volume_above_zero_and_mute_change_a_wallpaper_sound_live() {
    use crate::config::WallpaperAudio;
    let sound = |volume: u8, mute: bool| WallpaperAudio {
        volume,
        mute,
        ..Default::default()
    };
    let playing = sound(40, false);
    // Live: the volume between two values above 0, mute either way, and mute of a silent wallpaper.
    assert!(playing.same_route(&sound(60, false)));
    assert!(playing.same_route(&sound(40, true)));
    assert!(sound(40, true).same_route(&sound(70, false)));
    assert!(sound(0, false).same_route(&sound(0, true)));
    // Rebuild: across 0, another sink, analysis or source.
    assert!(!playing.same_route(&sound(0, false)));
    assert!(!sound(0, false).same_route(&playing));
    for other in [
        WallpaperAudio {
            sink: Some("hdmi".into()),
            ..playing.clone()
        },
        WallpaperAudio {
            analysis: !playing.analysis,
            ..playing.clone()
        },
        WallpaperAudio {
            source: Some("mic".into()),
            ..playing.clone()
        },
    ] {
        assert!(!playing.same_route(&other), "{other:?}");
    }
}
