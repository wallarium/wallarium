//! Wire schema: round trips, exact JSON shapes and refusal of unknown fields.

mod common;

use std::collections::BTreeMap;

use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use wlr_control::protocol::{
    AnalysisState, AnalysisUnavailableCode, Applied, AppliedNote, ApplyMode, Assignment,
    AudioMuteReason, AudioState, AudioStatus, Capability, ClientFrame, ClientHello, ComboOption,
    ComboValue, DESIRED_VERSION, Dependency, DesiredConfig, DesktopMode, ErrorBody, ErrorCode,
    Event, Execution, Fit, FitSupport, FpsMode, IdlePolicy, Inspect, LiveOutcome, LogicalGeometry,
    MAX_OUTPUTS, ManagerAudio, ManagerPower, ManagerSettings, Offer, OutputAssignments, OutputInfo,
    OutputPower, OutputSet, OutputStatus, PROTOCOL_VERSION, PageProblem, PageProblemCode,
    PageStatus, PauseState, PhysicalSize, PlaybackRate, PlaybackRateSupport, PowerEffect,
    PowerMode, PowerPolicy, PowerState, PresentationMode, Problem, ProblemCode, ProcessId,
    ProcessKind, ProcessRestart, ProcessStatus, ProjectKind, PropertyKind, PropertyOutcome,
    PropertySchema, PropertyValue, ProtocolRange, RecentWallpapers, RejectedCode, RejectionCode,
    Reply, Request, RestartState, SeparateReason, ServerFrame, ServerHello, SharedSupport,
    SoundStatus, Stage, Support, Target, TransactionPhase, Transform, ValueSource, Verdict,
    VideoColor, WallpaperAudio, WallpaperAudioApplied, WallpaperCapabilities, WallpaperSettings,
    WallpaperStatus, WebRendererPolicy, WebSettings, parse_assignment,
};

/// Serializes, checks the exact JSON, and decodes back to an equal value.
fn exact<T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug>(value: &T, wire: Value) {
    let encoded = serde_json::to_value(value).unwrap();
    assert_eq!(encoded, wire, "encoding of {value:?}");
    let decoded: T = serde_json::from_value(wire).unwrap();
    assert_eq!(&decoded, value);
}

fn round_trip<T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug>(value: &T) {
    let encoded = serde_json::to_string(value).unwrap();
    let decoded: T = serde_json::from_str(&encoded).unwrap();
    assert_eq!(&decoded, value, "round trip through {encoded}");
}

fn refused<T: DeserializeOwned + std::fmt::Debug>(wire: Value) {
    let result = serde_json::from_value::<T>(wire.clone());
    assert!(result.is_err(), "{wire} decoded as {result:?}");
}

fn full_assignment() -> Assignment {
    let mut assignment = Assignment::new("eDP-1", "/fixture/scene");
    assignment.dependencies = vec![Dependency {
        id: "123".into(),
        root: "/fixture/base".into(),
    }];
    assignment.assets = Some("/fixture/assets".into());
    assignment.fps_mode = FpsMode::RefreshDivisor;
    assignment.divisor = Some(2);
    assignment.presentation_mode = Some(PresentationMode::Fixed);
    assignment.web = Some(WebSettings {
        timezone: Some("Asia/Yekaterinburg".into()),
        renderer_policy: Some(WebRendererPolicy::Software),
    });
    assignment.pointer = Some(false);
    assignment
}

fn sample_status() -> wlr_control::protocol::Status {
    let mut status = common::status(12);
    status.desktop_policy.mode = DesktopMode::Auto;
    status.last_error = Some(Problem::new(ProblemCode::InternalError, "boom"));
    status.outputs = vec![OutputStatus {
        last_rejected: None,
        name: "DP-1".into(),
        connected: true,
        make: Some("Dell".into()),
        model: Some("U2720Q".into()),
        physical: Some(PhysicalSize {
            width: 3840,
            height: 2160,
        }),
        refresh_mhz: Some(60_000),
        stage: Stage::Active,
        enabled: true,
        paused: PauseState {
            manual: true,
            automatic: false,
        },
        confirmed: Some(Assignment::new("DP-1", "/a")),
        desired: Some(full_assignment()),
        last_failure: None,
        recovery: None,
        generation: Some(7),
        process: Some(ProcessStatus {
            kind: ProcessKind::Separate,
            id: ProcessId("output:DP-1".into()),
            peers: Vec::new(),
            reason: Some(SeparateReason::Alone),
            restart: None,
        }),
        power: Some(PowerState {
            effect: PowerEffect::Cap,
            cap: Some(15),
            reasons: vec!["occluded".into()],
            summary: "reduced: occluded".into(),
        }),
        applied_interval_ms: Some(13.888_792_440_330_275),
        applied_hz: Some(72.000_5),
        transition: None,
        audio: Some(AudioStatus::analysis(AnalysisState::Unavailable {
            code: AnalysisUnavailableCode::BackendUnavailable,
            reason: "no PulseAudio server".into(),
        })),
        page: Some(PageStatus {
            restarting: true,
            problem: Some(PageProblem {
                code: PageProblemCode::MediaUnsupported,
                file: Some("films/sea.mp4".into()),
            }),
            network_blocked: Some(vec!["https://api.example.org".into()]),
        }),
        ..OutputStatus::default()
    }];
    status.outputs.push(OutputStatus {
        name: "HDMI-A-1".into(),
        connected: true,
        stage: Stage::WaitingForOutput,
        enabled: true,
        desired: Some(Assignment::new("HDMI-A-1", "/p")),
        process: Some(ProcessStatus {
            kind: ProcessKind::Shared,
            id: ProcessId("shared:desk".into()),
            peers: vec!["HDMI-A-2".into()],
            reason: None,
            restart: None,
        }),
        audio: Some(AudioStatus::analysis(AnalysisState::Active)),
        ..OutputStatus::default()
    });
    status.outputs.push(OutputStatus {
        name: "HDMI-A-3".into(),
        connected: false,
        make: Some("LG".into()),
        desired: Some(Assignment::new("HDMI-A-3", "/p")),
        ..OutputStatus::default()
    });
    status.wallpapers = vec![
        WallpaperStatus {
            name: None,
            key: "/a".into(),
            audio: WallpaperAudio::default(),
            sound: None,
        },
        WallpaperStatus {
            name: None,
            key: "/fixture/scene".into(),
            audio: WallpaperAudio {
                volume: Some(30),
                sink: Some("sink".into()),
                analysis: Some(false),
                ..WallpaperAudio::default()
            },
            sound: Some(SoundStatus {
                state: AudioState::Disabled,
                reason: Some("audio timeout: opening playback stream".into()),
                since_ms: Some(1500),
                attempts: Some(1),
                mute_reason: None,
            }),
        },
        WallpaperStatus {
            name: None,
            key: "/p".into(),
            audio: WallpaperAudio {
                volume: Some(26),
                ..WallpaperAudio::default()
            },
            sound: Some(SoundStatus {
                state: AudioState::Ok,
                reason: None,
                since_ms: None,
                attempts: None,
                mute_reason: Some(AudioMuteReason::MutedByOtherApp),
            }),
        },
    ];
    status.settings.shared_processes = Some(false);
    status.settings.pointer = Some(false);
    status.diagnostics = Some(json!({"anything": [1, 2]}));
    status
}

fn sample_output() -> OutputInfo {
    OutputInfo {
        name: "DP-1".into(),
        description: Some("Dell".into()),
        make: None,
        model: None,
        logical: Some(LogicalGeometry {
            x: -10,
            y: 0,
            width: 2560,
            height: 1440,
        }),
        physical: Some(PhysicalSize {
            width: 3840,
            height: 2160,
        }),
        scale: 1.5,
        refresh_mhz: Some(59_997),
        transform: Transform::Flipped90,
    }
}

fn sample_schema() -> PropertySchema {
    PropertySchema {
        name: "speed".into(),
        kind: PropertyKind::Slider,
        text: Some("Speed".into()),
        default: Some(PropertyValue::Number(1.0)),
        raw_default: Some(json!(1)),
        min: Some(0.0),
        max: Some(10.0),
        step: Some(0.5),
        precision: Some(1),
        fraction: Some(true),
        editable: Some(true),
        file_type: None,
        mode: None,
        authored: None,
        options: vec![ComboOption {
            label: None,
            value: ComboValue::Text("a".into()),
        }],
        condition: Some("show.value".into()),
        order: Some(2),
        value: Some(PropertyValue::Number(2.5)),
        source: Some(ValueSource::User),
    }
}

fn sample_inspect() -> Inspect {
    Inspect {
        kind: ProjectKind::Scene,
        title: Some("Aurora".into()),
        verdict: Verdict::Partial {
            reasons: vec!["effect".into()],
        },
        properties: vec![sample_schema()],
        preset: Some("/presets/night".into()),
        capabilities: WallpaperCapabilities {
            playback_rate: PlaybackRateSupport::Supported {
                min: 0.25,
                max: 4.0,
                step: 0.01,
            },
            audio: Support::Supported {},
            audio_reactive: Support::Supported {},
            pointer: Support::Unsupported {
                reason: "none".into(),
            },
            shared: SharedSupport::Unsupported {
                code: "web-unsupported".into(),
                reason: "video".into(),
            },
            fit: FitSupport::Supported {
                modes: Fit::ALL.to_vec(),
            },
        },
    }
}

#[test]
fn assignment_mirrors_the_desired_json_format() {
    exact(
        &full_assignment(),
        json!({"output":"eDP-1","project":"/fixture/scene",
            "dependencies":[["123","/fixture/base"]],"assets":"/fixture/assets",
            "fps_mode":"refresh-divisor","divisor":2,"presentation_mode":"fixed",
            "web":{"timezone":"Asia/Yekaterinburg","renderer_policy":"software"},
            "pointer":false}),
    );
    // The absent pointer switch is on, and cap is implicit.
    exact(
        &Assignment::new("A", "/p"),
        json!({"output":"A","project":"/p"}),
    );
}

#[test]
fn assignment_accepts_the_manager_store_encoding_with_nulls() {
    // Shape written by the manager store (`Assignment::value` in wlr-app).
    let stored = json!({"output":"eDP-1","project":"/p","assets":null,"fps":30,"web":null});
    let assignment: Assignment = serde_json::from_value(stored).unwrap();
    assert_eq!(assignment.assets, None);
    assert_eq!(assignment.web, None);
    assert_eq!(assignment.fps, Some(30));
    assert_eq!(assignment.fps_mode, FpsMode::Cap);
    for mode in ["cap", "refresh-divisor"] {
        let value = json!({"output":"A","project":"/p","fps_mode":mode});
        let assignment: Assignment = serde_json::from_value(value).unwrap();
        let encoded = serde_json::to_value(&assignment).unwrap();
        assert_eq!(encoded.get("fps_mode").is_some(), mode != "cap", "{mode}");
    }
}

#[test]
fn video_color_defaults_to_gpu_and_only_cpu_is_written() {
    let absent: Assignment = serde_json::from_value(json!({"output":"A","project":"/p"})).unwrap();
    assert_eq!(absent.video_color, VideoColor::Gpu);
    assert!(
        serde_json::to_value(&absent)
            .unwrap()
            .get("video_color")
            .is_none()
    );
    let gpu: Assignment =
        serde_json::from_value(json!({"output":"A","project":"/p","video_color":"gpu"})).unwrap();
    assert_eq!(gpu, absent, "explicit gpu equals the default");
    let cpu = json!({"output":"A","project":"/p","video_color":"cpu"});
    let assignment: Assignment = serde_json::from_value(cpu.clone()).unwrap();
    assert_eq!(assignment.video_color, VideoColor::Cpu);
    assert_eq!(serde_json::to_value(&assignment).unwrap(), cpu);
}

#[test]
fn version_3_carries_preset_and_typed_properties() {
    let v3 = json!({"version":DESIRED_VERSION,"assignments":[{"output":"A","project":"/p","preset":"/presets/night",
        "properties":{"clock":{"type":"bool","value":true},"speed":{"type":"number","value":2.5},
            "tint":{"type":"color","value":[1.0,0.5,0.0]},"mode":{"type":"combo","value":"fast"},
            "level":{"type":"combo","value":2.0},"bg":{"type":"scenetexture","value":"t.png"}}}]});
    let config: DesiredConfig = serde_json::from_value(v3.clone()).unwrap();
    let assignment = &config.assignments()[0];
    assert_eq!(
        assignment.preset.as_deref(),
        Some(std::path::Path::new("/presets/night"))
    );
    assert_eq!(
        assignment.properties["mode"],
        PropertyValue::Combo(ComboValue::Text("fast".into()))
    );
    assert_ne!(
        assignment.properties["level"],
        PropertyValue::Combo(ComboValue::Text("2".into())),
        "1 and \"1\" are distinct options"
    );
    let mut current = v3.clone();
    current["version"] = json!(DESIRED_VERSION);
    assert_eq!(
        serde_json::to_value(&config).unwrap(),
        current,
        "written as read"
    );
    // Another version is refused.
    refused::<DesiredConfig>(
        json!({"version":1,"assignments":[{"output":"A","project":"/p","preset":"/x"}]}),
    );
    // Groups are not part of the current desired format (decision `shared/auto-topology`).
    refused::<DesiredConfig>(json!({"version":DESIRED_VERSION,
        "assignments":[{"output":"A","project":"/p","properties":{"c":{"type":"bool","value":false}}},
            {"output":"B","project":"/p","properties":{"c":{"type":"bool","value":false}}}],
        "groups":[{"id":"desk","members":["A","B"]}]}));
    refused::<Assignment>(
        json!({"output":"A","project":"/p","properties":{"c":{"type":"rgb","value":1}}}),
    );
}

#[test]
fn version_8_carries_the_playback_rate_and_normal_speed_is_not_written() {
    let wire = json!({"version":DESIRED_VERSION,"assignments":[
        {"output":"A","project":"/p","playback_rate":1.5}]});
    let config: DesiredConfig = serde_json::from_value(wire.clone()).unwrap();
    let assignment = &config.assignments()[0];
    assert_eq!(assignment.playback_rate, PlaybackRate::from_hundredths(150));
    assert_eq!(
        assignment.playback_rate.map(PlaybackRate::hundredths),
        Some(150)
    );
    assert_eq!(serde_json::to_value(&config).unwrap(), wire);
    // The key, with any value, is a shape error in every older version.
    for old in 0..8 {
        for rate in [json!(1.5), json!(1), json!(1.0)] {
            refused::<DesiredConfig>(json!({"version":old,"assignments":[
                {"output":"A","project":"/p","playback_rate":rate}]}));
        }
    }
    // Normal speed decodes to an absent field and is not written.
    let normal: DesiredConfig =
        serde_json::from_value(json!({"version":DESIRED_VERSION,"assignments":[
        {"output":"A","project":"/p","playback_rate":1}]}))
        .unwrap();
    assert_eq!(normal.assignments()[0].playback_rate, None);
    assert_eq!(
        serde_json::to_value(&normal).unwrap(),
        json!({"version":DESIRED_VERSION,"assignments":[{"output":"A","project":"/p"}]})
    );
    // Groups are not part of the current desired format (decision `shared/auto-topology`).
    refused::<DesiredConfig>(json!({"version":8,"assignments":[
        {"output":"A","project":"/p","playback_rate":0.25},
        {"output":"B","project":"/p","playback_rate":0.25}],
        "groups":[{"id":"desk","members":["A","B"]}]}));
    // A wire assignment at normal speed writes no key.
    let mut assignment = Assignment::new("A", "/p");
    assignment.playback_rate = Some(PlaybackRate::NORMAL);
    assert_eq!(
        serde_json::to_value(&assignment).unwrap(),
        json!({"output":"A","project":"/p"})
    );
    // Off the grid, out of range or not a number: refused, never rounded.
    for bad in [
        json!(0.24),
        json!(4.01),
        json!(1.005),
        json!(0),
        json!(-1),
        json!("1.5"),
    ] {
        refused::<Assignment>(json!({"output":"A","project":"/p","playback_rate":bad}));
    }
}

#[test]
fn version_4_carries_the_refresh_divisor() {
    let v4 = json!({"version":DESIRED_VERSION,"assignments":[
        {"output":"A","project":"/p","fps_mode":"refresh-divisor","divisor":3}]});
    let config: DesiredConfig = serde_json::from_value(v4.clone()).unwrap();
    let assignment = &config.assignments()[0];
    assert_eq!(
        (
            assignment.fps_mode.clone(),
            assignment.divisor,
            assignment.fps
        ),
        (FpsMode::RefreshDivisor, Some(3), None)
    );
    let mut current = v4.clone();
    current["version"] = json!(DESIRED_VERSION);
    assert_eq!(
        serde_json::to_value(&config).unwrap(),
        current,
        "written as the current version"
    );
    // A divisor needs version 4, in either variant.
    for version in [0, 1, 2, 3] {
        refused::<DesiredConfig>(json!({"version":version,"assignments":[
            {"output":"A","project":"/p","fps_mode":"refresh-divisor","divisor":3},
            {"output":"B","project":"/p"}],
            "groups":[{"id":"desk","members":["A","B"]}]}));
        refused::<DesiredConfig>(json!({"version":version,"assignments":[
            {"output":"A","project":"/p","fps_mode":"refresh-divisor","divisor":3}]}));
    }
    // Groups are not part of the current desired format (decision `shared/auto-topology`).
    refused::<DesiredConfig>(json!({"version":DESIRED_VERSION,"assignments":[
        {"output":"A","project":"/p","fps_mode":"refresh-divisor","divisor":1},
        {"output":"B","project":"/p"}],"groups":[{"id":"desk","members":["A","B"]}]}));
    // The legacy refresh-divisor with fps of versions 0..3 is a file format:
    // the wire refuses it (its divisor would depend on the live monitor).
    refused::<DesiredConfig>(json!({"version":1,"assignments":[
        {"output":"A","project":"/p","fps":60,"fps_mode":"refresh-divisor"}]}));
    // Range and combinations are the manager validator's job; the shape is a u8.
    refused::<Assignment>(json!({"output":"A","project":"/p","divisor":-1}));
    refused::<Assignment>(json!({"output":"A","project":"/p","divisor":256}));
}

/// Decision `audio/sound-belongs-to-wallpaper`: sound settings live in
/// `wallpapers`, keyed by the base project directory, not in assignments.
#[test]
fn desired_carries_wallpaper_audio() {
    let wire = json!({"version":DESIRED_VERSION,"assignments":[
        {"output":"A","project":"/p"},{"output":"B","project":"/p"}],
        "wallpapers":{"/p":{"audio":{"volume":26,"mute":true,"sink":"hdmi",
            "analysis":false,"source":"alsa_output.monitor"}}}});
    let config: DesiredConfig = serde_json::from_value(wire.clone()).unwrap();
    assert_eq!(
        config.wallpapers()[std::path::Path::new("/p")].audio,
        WallpaperAudio {
            volume: Some(26),
            mute: Some(true),
            sink: Some("hdmi".into()),
            analysis: Some(false),
            source: Some("alsa_output.monitor".into()),
        }
    );
    assert_eq!(serde_json::to_value(&config).unwrap(), wire);
    round_trip(&config);
    assert_eq!(DESIRED_VERSION, 11);

    // An explicit default record keeps its key and serializes as an empty object.
    let defaults: DesiredConfig = serde_json::from_value(json!({"version":DESIRED_VERSION,
        "assignments":[{"output":"A","project":"/p"}],
        "wallpapers":{"/p":{"audio":{"volume":0,"mute":false,"analysis":true}},"/q":{}}}))
    .unwrap();
    assert_eq!(
        serde_json::to_value(&defaults).unwrap()["wallpapers"],
        json!({"/p":{}, "/q":{}})
    );
    // Default fields inside a kept record are left out.
    let partial: DesiredConfig = serde_json::from_value(json!({"version":DESIRED_VERSION,
        "assignments":[{"output":"A","project":"/p"}],
        "wallpapers":{"/p":{"audio":{"volume":30,"mute":false,"analysis":true}}}}))
    .unwrap();
    assert_eq!(
        serde_json::to_value(&partial).unwrap()["wallpapers"],
        json!({"/p":{"audio":{"volume":30}}})
    );

    // Keys are absolute paths; at most one record per possible assignment.
    refused::<DesiredConfig>(json!({"version":DESIRED_VERSION,"assignments":[],
        "wallpapers":{"relative/p":{"audio":{"volume":1}}}}));
    let too_many: serde_json::Map<String, Value> = (0..=MAX_OUTPUTS)
        .map(|index| (format!("/p{index}"), json!({"audio":{"volume":1}})))
        .collect();
    refused::<DesiredConfig>(json!({"version":DESIRED_VERSION,"assignments":[],
        "wallpapers":too_many}));
    refused::<DesiredConfig>(json!({"version":DESIRED_VERSION,"assignments":[],
        "wallpapers":{"/p":{"audio":{"volume":"loud"}}}}));
    refused::<DesiredConfig>(json!({"version":DESIRED_VERSION,"assignments":[],
        "wallpapers":[]}));

    // Version 10 (audio in assignments) is refused; groups stay gone.
    refused::<DesiredConfig>(json!({"version":10,"assignments":[
        {"output":"A","project":"/p","audio":{"volume":30}}]}));
    refused::<DesiredConfig>(json!({"version":DESIRED_VERSION,"assignments":[
        {"output":"A","project":"/p"},{"output":"B","project":"/p"}],
        "groups":[{"id":"g","members":["A","B"]}]}));
}

#[test]
fn desired_keeps_an_explicit_default_wallpaper_record() {
    let config: DesiredConfig = serde_json::from_value(json!({
        "version": DESIRED_VERSION,
        "assignments": [{"output":"A","project":"/p"}],
        "wallpapers": {"/p":{"audio":{"volume":0}}}
    }))
    .unwrap();

    assert_eq!(
        config
            .wallpapers()
            .get(std::path::Path::new("/p"))
            .map(|record| &record.audio),
        Some(&WallpaperAudio::default()),
        "the default record still identifies the wallpaper to reset"
    );
    let wire = serde_json::to_value(&config).unwrap();
    assert_eq!(wire["wallpapers"].get("/p"), Some(&json!({})), "{wire}");
    round_trip(&config);
}

/// `tools/tests/test_manager_unit.py` checks that the probes send these documents and read this
/// status (`fixtures/manager/README.md`).
#[test]
fn the_probes_and_the_protocol_agree() {
    let documents: Vec<Value> =
        serde_json::from_str(include_str!("../../../fixtures/manager/probe-desired.json")).unwrap();
    assert!(!documents.is_empty());
    for document in documents {
        assert_eq!(document["version"], DESIRED_VERSION);
        let frame = json!({"id":1,"request":{"type":"apply","config":document}});
        if let Err(error) = serde_json::from_value::<ClientFrame>(frame) {
            panic!("the manager refuses {document}: {error}");
        }
    }
    let wire: Value =
        serde_json::from_str(include_str!("../../../fixtures/manager/probe-status.json")).unwrap();
    let status: wlr_control::protocol::Status = serde_json::from_value(wire.clone()).unwrap();
    assert_eq!(serde_json::to_value(&status).unwrap(), wire);
}

/// The former per-output `audio` (with `group`) is an unknown field in every
/// request that carries assignments.
#[test]
fn assignment_audio_is_refused_in_requests() {
    let audio = json!({"output":"A","project":"/p","audio":{"volume":30}});
    refused::<ClientFrame>(json!({"id":1,"request":{"type":"set-assignment",
        "assignments":{"A":audio.clone()}}}));
    refused::<ClientFrame>(json!({"id":1,"request":{"type":"set-assignment",
        "assignments":{"A":{"output":"A","project":"/q"}},"expected_assignment":{"A":audio.clone()}}}));
    refused::<ClientFrame>(json!({"id":1,"request":{"type":"apply",
        "config":{"version":DESIRED_VERSION,"assignments":[audio]}}}));
    // A wallpaper record has no `group`.
    refused::<ClientFrame>(json!({"id":1,"request":{"type":"apply",
        "config":{"version":DESIRED_VERSION,"assignments":[{"output":"A","project":"/p"}],
            "wallpapers":{"/p":{"audio":{"volume":30,"group":"g"}}}}}}));
    // Without the audio key the same frames decode.
    let ok: ClientFrame = serde_json::from_value(json!({"id":1,"request":{"type":"apply",
        "config":{"version":DESIRED_VERSION,"assignments":[{"output":"A","project":"/p"}],
            "wallpapers":{"/p":{"audio":{"volume":30}}}}}}))
    .unwrap();
    round_trip(&ok);
}

#[test]
fn set_wallpaper_audio_shapes() {
    let request = Request::SetWallpaperAudio {
        wallpaper: "/p".into(),
        audio: WallpaperAudio {
            volume: Some(40),
            mute: Some(true),
            ..WallpaperAudio::default()
        },
        expected_audio: Some(WallpaperAudio {
            volume: Some(26),
            ..WallpaperAudio::default()
        }),
    };
    exact(
        &request,
        json!({"type":"set-wallpaper-audio","wallpaper":"/p",
            "audio":{"volume":40,"mute":true},"expected_audio":{"volume":26}}),
    );
    assert_eq!(request.kind(), "set-wallpaper-audio");
    assert_eq!(request.execution(), Execution::Offer);
    assert_eq!(
        request.required_capability(),
        Some(Capability::WallpaperAudio)
    );
    assert!(request.replayable_before_reply());
    exact(&Capability::WallpaperAudio, json!("wallpaper-audio"));

    // Without a precondition; `{}` restores the defaults.
    let defaults = Request::SetWallpaperAudio {
        wallpaper: "/p".into(),
        audio: WallpaperAudio::default(),
        expected_audio: None,
    };
    exact(
        &defaults,
        json!({"type":"set-wallpaper-audio","wallpaper":"/p","audio":{}}),
    );

    // Through the frame parser: strict keys, absolute key, object shapes.
    let frame = |request: Value| json!({"id":1,"request":request});
    let decoded: ClientFrame = serde_json::from_value(frame(
        json!({"type":"set-wallpaper-audio","wallpaper":"/p","audio":{"volume":40}}),
    ))
    .unwrap();
    round_trip(&decoded);
    for bad in [
        json!({"type":"set-wallpaper-audio","wallpaper":"/p","audio":{"volume":40,"bass":1}}),
        json!({"type":"set-wallpaper-audio","wallpaper":"/p","audio":{"group":"g"}}),
        json!({"type":"set-wallpaper-audio","wallpaper":"/p","audio":{},
            "expected_audio":{"group":"g"}}),
        json!({"type":"set-wallpaper-audio","wallpaper":"p","audio":{}}),
        json!({"type":"set-wallpaper-audio","wallpaper":"/p","audio":[]}),
        json!({"type":"set-wallpaper-audio","wallpaper":"/p"}),
        json!({"type":"set-wallpaper-audio","audio":{}}),
        json!({"type":"set-wallpaper-audio","project":"/p","audio":{}}),
        json!({"type":"set-wallpaper-audio","wallpaper":"/p","audio":{},"outputs":["A"]}),
    ] {
        refused::<ClientFrame>(frame(bad));
    }
}

#[test]
fn set_assignment_carries_wallpaper_records() {
    let request = Request::SetAssignment {
        assignments: assignments(vec![Assignment::new("DP-1", "/p")]),
        expected_assignment: Some(BTreeMap::from([("DP-1".to_owned(), None)])),
        wallpapers: BTreeMap::from([(
            "/p".into(),
            WallpaperSettings {
                audio: WallpaperAudio {
                    volume: Some(30),
                    ..WallpaperAudio::default()
                },
            },
        )]),
    };
    exact(
        &request,
        json!({"type":"set-assignment","assignments":{"DP-1":{"output":"DP-1","project":"/p"}},
            "expected_assignment":{"DP-1":null},"wallpapers":{"/p":{"audio":{"volume":30}}}}),
    );
    let frame = |wallpapers: Value| {
        json!({"id":1,"request":{"type":"set-assignment",
            "assignments":{"DP-1":{"output":"DP-1","project":"/p"}},"wallpapers":wallpapers}})
    };
    let decoded: ClientFrame =
        serde_json::from_value(frame(json!({"/p":{"audio":{"volume":30}}}))).unwrap();
    round_trip(&decoded);
    for bad in [
        json!({"/p":{"audio":{"volume":30},"label":"x"}}),
        json!({"/p":{"audio":{"volume":30,"bass":1}}}),
        json!({"/p":{"audio":{"group":"g"}}}),
        json!({"/p":[]}),
        json!({"relative":{"audio":{}}}),
        json!([]),
    ] {
        refused::<ClientFrame>(frame(bad));
    }
}

#[test]
fn wallpaper_audio_reply_shapes() {
    let mut status = common::status(8);
    status.wallpapers = vec![WallpaperStatus {
        name: None,
        key: "/p".into(),
        audio: WallpaperAudio {
            volume: Some(40),
            ..WallpaperAudio::default()
        },
        sound: None,
    }];
    let stored = Reply::WallpaperAudio {
        revision: 8,
        applied: WallpaperAudioApplied::Stored,
        outputs: Vec::new(),
        status: status.clone(),
    };
    let wire = serde_json::to_value(&stored).unwrap();
    assert_eq!(wire["type"], "wallpaper-audio");
    assert_eq!(wire["applied"], "stored");
    assert!(wire.get("outputs").is_none(), "{wire}");
    round_trip(&stored);
    let applying = Reply::WallpaperAudio {
        revision: 9,
        applied: WallpaperAudioApplied::Transaction,
        outputs: vec!["HDMI-A-1".into(), "eDP-1".into()],
        status,
    };
    let wire = serde_json::to_value(&applying).unwrap();
    assert_eq!(wire["applied"], "transaction");
    assert_eq!(wire["outputs"], json!(["HDMI-A-1", "eDP-1"]));
    round_trip(&applying);

    let request = Request::SetWallpaperAudio {
        wallpaper: "/p".into(),
        audio: WallpaperAudio::default(),
        expected_audio: None,
    };
    assert!(request.expects(&applying));
    assert!(!request.expects(&Reply::Accepted {
        revision: 9,
        status: common::status(9),
    }));
    refused::<Reply>(
        json!({"type":"wallpaper-audio","revision":1,"applied":"live",
        "status":serde_json::to_value(common::status(1)).unwrap()}),
    );
}

#[test]
fn status_lists_wallpapers_with_their_sound() {
    let status = sample_status();
    let wire = serde_json::to_value(&status).unwrap();
    assert_eq!(
        wire["wallpapers"],
        json!([
            {"key":"/a","audio":{}},
            {"key":"/fixture/scene","audio":{"volume":30,"sink":"sink","analysis":false},
                "sound":{"state":"disabled","reason":"audio timeout: opening playback stream",
                    "since_ms":1500,"attempts":1}},
            {"key":"/p","audio":{"volume":26},
                "sound":{"state":"ok","mute_reason":"muted-by-other-app"}}
        ])
    );
    // Outputs keep only the analysis of their own process.
    assert_eq!(
        wire["outputs"][1]["audio"],
        json!({"analysis_state":{"type":"active"}})
    );
    round_trip(&status);
    // A sound entry always has its state.
    refused::<SoundStatus>(json!({"mute_reason":"muted-by-other-app"}));
    exact(
        &SoundStatus {
            state: AudioState::Degraded,
            reason: None,
            since_ms: Some(20),
            attempts: Some(2),
            mute_reason: None,
        },
        json!({"state":"degraded","since_ms":20,"attempts":2}),
    );
}

#[test]
fn protocol_version_is_3() {
    assert_eq!(PROTOCOL_VERSION, 4);
    exact(
        &ClientHello::new("gui/1"),
        json!({"protocol":4,"client":"gui/1"}),
    );
}

#[test]
fn audio_status_carries_the_analysis_state() {
    let status = sample_status();
    let wire = serde_json::to_value(&status).unwrap();
    assert_eq!(
        wire["outputs"][0]["audio"]["analysis_state"],
        json!({"type":"unavailable","code":"backend-unavailable","reason":"no PulseAudio server"})
    );
    assert_eq!(
        wire["outputs"][1]["audio"]["analysis_state"],
        json!({"type":"active"})
    );
    // Analysis alone: no hosted sound, so no playback `state`.
    for (state, text) in [
        (AnalysisState::Off, "off"),
        (AnalysisState::NotNeeded, "not-needed"),
        (AnalysisState::Active, "active"),
    ] {
        let audio = AudioStatus::analysis(state);
        let wire = serde_json::to_value(&audio).unwrap();
        assert_eq!(wire, json!({"analysis_state":{"type":text}}));
        round_trip(&audio);
    }
    // Each unavailable state reports its stable cause.
    for (code, text) in [
        (AnalysisUnavailableCode::NoDefaultSink, "no-default-sink"),
        (
            AnalysisUnavailableCode::MonitorOpenFailed,
            "monitor-open-failed",
        ),
        (
            AnalysisUnavailableCode::BackendUnavailable,
            "backend-unavailable",
        ),
    ] {
        exact(
            &AnalysisState::Unavailable {
                code,
                reason: "r".into(),
            },
            json!({"type":"unavailable","code":text,"reason":"r"}),
        );
    }
}

#[test]
fn an_output_tells_of_its_web_page_only_when_there_is_something_to_tell() {
    let wire = serde_json::to_value(sample_status()).unwrap();
    assert_eq!(
        wire["outputs"][0]["page"],
        json!({"restarting":true,
            "problem":{"code":"media-unsupported","file":"films/sea.mp4"},
            "network_blocked":["https://api.example.org"]})
    );
    assert_eq!(wire["outputs"][1].get("page"), None);
    exact(
        &PageStatus {
            problem: Some(PageProblem {
                code: PageProblemCode::ScriptError,
                file: None,
            }),
            ..PageStatus::default()
        },
        json!({"restarting":false,"problem":{"code":"script-error"}}),
    );
    exact(
        &PageStatus {
            network_blocked: Some(Vec::new()),
            ..PageStatus::default()
        },
        json!({"restarting":false,"network_blocked":[]}),
    );
}

#[test]
fn audio_status_has_only_the_analysis_state() {
    exact(&AudioStatus::default(), json!({}));
    // Playback state moved to `wallpapers[].sound`.
    let decoded: AudioStatus =
        serde_json::from_value(json!({"analysis_state":{"type":"off"}})).unwrap();
    assert_eq!(decoded, AudioStatus::analysis(AnalysisState::Off));
}

#[test]
fn output_status_reports_the_applied_interval() {
    let status = sample_status();
    let wire = serde_json::to_value(&status).unwrap();
    assert_eq!(wire["outputs"][0]["applied_hz"], json!(72.000_5));
    assert_eq!(
        wire["outputs"][0]["applied_interval_ms"],
        json!(13.888_792_440_330_275)
    );
    // Absent until the display process reports it.
    let mut quiet = status.clone();
    quiet.outputs[0].applied_interval_ms = None;
    quiet.outputs[0].applied_hz = None;
    let wire = serde_json::to_value(&quiet).unwrap();
    assert!(wire["outputs"][0].get("applied_hz").is_none());
    assert!(wire["outputs"][0].get("applied_interval_ms").is_none());
    round_trip(&quiet);
}

#[test]
fn output_status_frame_stats_shape() {
    use wlr_control::protocol::{FrameSource, FrameStats};
    let shown = FrameStats {
        fps: 59.9,
        discarded_fps: Some(0.0),
        source: FrameSource::Presentation,
    };
    exact(
        &shown,
        json!({"fps":59.9,"discarded_fps":0.0,"source":"presentation"}),
    );
    // Without feedback the discarded rate is unknown: no key, not 0.
    let committed = FrameStats {
        fps: 30.0,
        discarded_fps: None,
        source: FrameSource::Commit,
    };
    exact(&committed, json!({"fps":30.0,"source":"commit"}));

    let mut status = sample_status();
    // No key until the process reports a measurement.
    let wire = serde_json::to_value(&status).unwrap();
    assert!(wire["outputs"][0].get("frames").is_none(), "{wire}");
    let decoded: wlr_control::protocol::Status = serde_json::from_value(wire).unwrap();
    assert_eq!(decoded.outputs[0].frames, None);

    status.outputs[0].frames = Some(shown.clone());
    status.outputs[1].frames = Some(committed);
    let wire = serde_json::to_value(&status).unwrap();
    assert_eq!(
        wire["outputs"][0]["frames"],
        json!({"fps":59.9,"discarded_fps":0.0,"source":"presentation"})
    );
    round_trip(&status);

    for unknown in ["future-source", "Bad Code!"] {
        let mut wire = serde_json::to_value(&status).unwrap();
        wire["outputs"][1]["frames"]["source"] = json!(unknown);
        refused::<wlr_control::protocol::Status>(wire);
    }
}

#[test]
fn desired_config_versions() {
    let one = DesiredConfig {
        assignments: vec![Assignment::new("A", "/p")],
        wallpapers: BTreeMap::new(),
        manager: None,
    };
    exact(
        &one,
        json!({"version":DESIRED_VERSION,"assignments":[{"output":"A","project":"/p"}]}),
    );
    // Only the current version is read and written.
    for version in 0..DESIRED_VERSION {
        refused::<DesiredConfig>(
            json!({"version":version,"assignments":[{"output":"A","project":"/p"}]}),
        );
    }
    // The current version has no groups (decision `shared/auto-topology`).
    refused::<DesiredConfig>(
        json!({"version":DESIRED_VERSION,"assignments":[{"output":"A","project":"/p"},{"output":"B","project":"/p"}],
            "groups":[{"id":"desk","members":["A","B"]}]}),
    );
    refused::<DesiredConfig>(json!({"version":DESIRED_VERSION + 1,"assignments":[]}));
    refused::<DesiredConfig>(json!({"version":DESIRED_VERSION,"assignments":[],"extra":1}));
}

fn assignments(list: Vec<Assignment>) -> OutputAssignments {
    OutputAssignments::new(list).unwrap()
}

fn set(outputs: &[&str]) -> OutputSet {
    OutputSet::new(outputs.iter().map(|name| (*name).to_owned()).collect()).unwrap()
}

#[test]
fn every_request_round_trips() {
    let mut values = BTreeMap::new();
    values.insert("speed".to_owned(), PropertyValue::Number(2.5));
    let requests = vec![
        Request::Status {},
        Request::ListOutputs {},
        Request::Inspect {
            project: None,
            output: Some("DP-1".into()),
            dependencies: Vec::new(),
            assets: None,
        },
        Request::Inspect {
            project: Some("/p".into()),
            output: None,
            dependencies: vec![Dependency {
                id: "1".into(),
                root: "/r".into(),
            }],
            assets: Some("/a".into()),
        },
        Request::Subscribe { pictures: false },
        Request::Apply {
            config: DesiredConfig {
                assignments: vec![full_assignment()],
                wallpapers: BTreeMap::new(),
                manager: Some(ManagerSettings::default()),
            },
            outputs: Some(set(&["eDP-1"])),
        },
        Request::SetAssignment {
            assignments: assignments(vec![full_assignment(), Assignment::new("DP-2", "/p")]),
            expected_assignment: None,
            wallpapers: BTreeMap::new(),
        },
        Request::SetAssignment {
            assignments: assignments(vec![full_assignment()]),
            expected_assignment: Some(BTreeMap::from([("eDP-1".to_owned(), None)])),
            wallpapers: BTreeMap::new(),
        },
        Request::SetAssignment {
            assignments: assignments(vec![Assignment::new("DP-2", "/p")]),
            expected_assignment: None,
            wallpapers: BTreeMap::from([(
                "/p".into(),
                WallpaperSettings {
                    audio: WallpaperAudio {
                        volume: Some(30),
                        ..WallpaperAudio::default()
                    },
                },
            )]),
        },
        Request::SetWallpaperAudio {
            wallpaper: "/p".into(),
            audio: WallpaperAudio {
                volume: Some(30),
                ..WallpaperAudio::default()
            },
            expected_audio: Some(WallpaperAudio::default()),
        },
        Request::RemoveAssignment {
            outputs: set(&["DP-1"]),
        },
        Request::Start { outputs: None },
        Request::Stop {
            outputs: Some(set(&["DP-1", "DP-2"])),
        },
        Request::Recover { outputs: None },
        Request::Pause { outputs: None },
        Request::Resume { outputs: None },
        Request::DesktopPolicy {
            mode: DesktopMode::Auto,
        },
        Request::SetProperty {
            outputs: set(&["DP-1"]),
            values,
            mode: ApplyMode::Preview,
        },
        Request::SelectPreset {
            outputs: set(&["DP-1", "DP-2"]),
            preset: None,
            mode: ApplyMode::Commit,
        },
        Request::ResetProperties {
            outputs: set(&["DP-1"]),
            names: Some(vec!["speed".into()]),
        },
        Request::RevertPreview {
            outputs: set(&["DP-1"]),
        },
        Request::SetSettings {
            manager: ManagerSettings::default(),
        },
        Request::ForgetOutput {
            outputs: set(&["HDMI-A-3"]),
        },
        Request::Quiesce {},
    ];
    for request in &requests {
        round_trip(request);
        let wire = serde_json::to_value(request).unwrap();
        assert_eq!(wire["type"], request.kind());
        assert!(request.replayable_before_reply());
    }
}

/// Decision `protocol/v2-without-groups`: commands addressed by output take
/// a non-empty set without repeats; group commands and fields are gone and
/// are `invalid-request` (a parse error), not skipped.
#[test]
fn output_sets_and_no_group_commands() {
    exact(
        &Request::SetAssignment {
            assignments: assignments(vec![
                Assignment::new("DP-1", "/p"),
                Assignment::new("DP-2", "/q"),
            ]),
            expected_assignment: Some(BTreeMap::from([
                ("DP-1".to_owned(), Some(Assignment::new("DP-1", "/old"))),
                ("DP-2".to_owned(), None),
            ])),
            wallpapers: BTreeMap::new(),
        },
        json!({"type":"set-assignment",
            "assignments":{"DP-1":{"output":"DP-1","project":"/p"},"DP-2":{"output":"DP-2","project":"/q"}},
            "expected_assignment":{"DP-1":{"output":"DP-1","project":"/old"},"DP-2":null}}),
    );
    // At least one, keyed by its own valid output.
    refused::<Request>(json!({"type":"set-assignment","assignments":{}}));
    refused::<Request>(json!({"type":"set-assignment",
        "assignments":{"DP-2":{"output":"DP-1","project":"/p"}}}));
    refused::<Request>(json!({"type":"set-assignment",
        "assignments":{"DP 1":{"output":"DP 1","project":"/p"}}}));
    // The former shape (one assignment for a set of outputs) is gone.
    refused::<Request>(json!({"type":"set-assignment","outputs":["DP-1"],
        "assignment":{"output":"DP-1","project":"/p"}}));
    refused::<Request>(json!({"type":"stop","outputs":[]}));
    refused::<Request>(json!({"type":"stop","outputs":["DP-1","DP-1"]}));
    refused::<Request>(json!({"type":"stop","outputs":["DP 1"]}));
    refused::<Request>(json!({"type":"stop","output":"DP-1"}));
    refused::<Request>(
        json!({"type":"set-assignment","assignment":{"output":"DP-1","project":"/p"}}),
    );
    refused::<Request>(json!({"type":"set-property","target":{"output":"DP-1"},
        "values":{"speed":{"type":"number","value":2.5}},"mode":"commit"}));
    for request in [
        json!({"type":"create-group","members":["A","B"],"assignment":{"output":"A","project":"/p"}}),
        json!({"type":"set-group-members","group":"desk","members":["A","B"]}),
        json!({"type":"set-group-assignment","group":"desk","assignment":{"output":"A","project":"/p"}}),
        json!({"type":"dissolve-group","group":"desk","keep":true}),
        json!({"type":"inspect","group":"desk"}),
        json!({"type":"reset-properties","outputs":["A"],"target":{"group":"desk"}}),
    ] {
        refused::<Request>(request);
    }
    refused::<Target>(json!({"group":"desk"}));
    // Forgetting a monitor: offer/accept, `accepted`, no capability.
    let forget = Request::ForgetOutput {
        outputs: set(&["HDMI-A-3", "DP-9"]),
    };
    exact(
        &forget,
        json!({"type":"forget-output","outputs":["HDMI-A-3","DP-9"]}),
    );
    assert_eq!(forget.execution(), wlr_control::protocol::Execution::Offer);
    assert_eq!(forget.required_capability(), None);
    refused::<Request>(json!({"type":"forget-output","outputs":[]}));
    refused::<Capability>(json!(""));
    assert!("groups".parse::<Capability>().is_err());
}

#[test]
fn property_shapes() {
    exact(
        &Request::SetProperty {
            outputs: set(&["DP-1"]),
            values: BTreeMap::from([("speed".to_owned(), PropertyValue::Number(2.5))]),
            mode: ApplyMode::Commit,
        },
        json!({"type":"set-property","outputs":["DP-1"],
            "values":{"speed":{"type":"number","value":2.5}},"mode":"commit"}),
    );
    exact(
        &Event::PropertyApplied {
            target: Target::Output("DP-1".into()),
            revision: 3,
            name: "speed".into(),
            value: None,
            preview: false,
            outcome: LiveOutcome::Applied {
                note: Some(AppliedNote::NoConsumer),
            },
        },
        json!({"type":"property-applied","target":{"output":"DP-1"},"revision":3,"name":"speed",
            "preview":false,"outcome":{"type":"applied","note":"no_consumer"}}),
    );
    exact(
        &LiveOutcome::NeedsReprepare {},
        json!({"type":"needs-reprepare"}),
    );
    exact(
        &PropertyKind::Unknown("fancy".into()),
        json!({"unknown":"fancy"}),
    );
    exact(&PropertyKind::TextInput, json!("textinput"));
    let mut error = ErrorBody::new(ErrorCode::PropertyRejected, "glow out of range");
    error.rejection = Some(RejectionCode::OutOfRange);
    exact(
        &error,
        json!({"code":"property-rejected","message":"glow out of range","rejection":"out_of_range"}),
    );
    let schema = serde_json::to_value(sample_schema()).unwrap();
    assert_eq!(schema["kind"], "slider");
    assert_eq!(schema["source"], "user");
    assert_eq!(schema["default"], json!({"type":"number","value":1.0}));
    let mut without_value = sample_schema();
    without_value.value = None;
    without_value.source = None;
    let wire = serde_json::to_value(&without_value).unwrap();
    assert!(wire.get("value").is_none() && wire.get("source").is_none());
}

#[test]
fn reset_properties_shapes() {
    use wlr_control::protocol::Execution;
    let named = Request::ResetProperties {
        outputs: set(&["DP-1"]),
        names: Some(vec!["speed".into(), "tint".into()]),
    };
    exact(
        &named,
        json!({"type":"reset-properties","outputs":["DP-1"],"names":["speed","tint"]}),
    );
    // Without `names` every user value is reset; the member stays off the wire.
    let all = Request::ResetProperties {
        outputs: set(&["DP-1", "DP-2"]),
        names: None,
    };
    exact(
        &all,
        json!({"type":"reset-properties","outputs":["DP-1","DP-2"]}),
    );
    exact(
        &Request::ResetProperties {
            outputs: set(&["DP-1"]),
            names: Some(Vec::new()),
        },
        json!({"type":"reset-properties","outputs":["DP-1"],"names":[]}),
    );
    refused::<Request>(json!({"type":"reset-properties","names":["speed"]}));
    refused::<Request>(json!({"type":"reset-properties","outputs":["DP-1"],"names":"speed"}));
    refused::<Request>(json!({"type":"reset-properties","outputs":["DP-1"],"mode":"commit"}));
    assert_eq!(all.kind(), "reset-properties");
    assert_eq!(all.execution(), Execution::Offer);
    assert!(all.replayable_before_reply());
    assert_eq!(all.required_capability(), Some(Capability::ResetProperties));
    assert!(all.expects(&Reply::Property {
        outcome: PropertyOutcome::Applied,
        revisions: BTreeMap::new(),
    }));
    exact(&Capability::ResetProperties, json!("reset-properties"));
    let hello: ServerHello = serde_json::from_value(
        json!({"protocol":4,"server":"m","capabilities":["reset-properties"]}),
    )
    .unwrap();
    assert!(hello.supports(&Capability::ResetProperties));
}

#[test]
fn request_shapes_and_execution() {
    exact(&Request::Status {}, json!({"type":"status"}));
    exact(
        &Request::DesktopPolicy {
            mode: DesktopMode::Off,
        },
        json!({"type":"desktop-policy","mode":"off"}),
    );
    exact(
        &Request::DesktopPolicy {
            mode: DesktopMode::Auto,
        },
        json!({"type":"desktop-policy","mode":"auto"}),
    );
    // The former name is refused with a message that names the new one.
    let error = serde_json::from_value::<Request>(json!({"type":"desktop-policy","mode":"niri"}))
        .unwrap_err()
        .to_string();
    assert!(error.contains("renamed to \"auto\""), "{error}");
    exact(
        &Request::SelectPreset {
            outputs: set(&["DP-1", "DP-2"]),
            preset: None,
            mode: ApplyMode::Commit,
        },
        json!({"type":"select-preset","outputs":["DP-1","DP-2"],"preset":null,"mode":"commit"}),
    );
    exact(
        &Request::SetSettings {
            manager: ManagerSettings::default(),
        },
        json!({"type":"set-settings","manager":{}}),
    );
    assert_eq!(
        Request::SetSettings {
            manager: ManagerSettings::default()
        }
        .required_capability(),
        Some(Capability::Settings)
    );
    use wlr_control::protocol::Execution;
    assert_eq!(Request::Status {}.execution(), Execution::ReadOnly);
    assert_eq!(
        Request::Pause { outputs: None }.execution(),
        Execution::Immediate
    );
    assert_eq!(
        Request::Stop { outputs: None }.execution(),
        Execution::Offer
    );
    let preview = Request::SetProperty {
        outputs: set(&["A"]),
        values: BTreeMap::new(),
        mode: ApplyMode::Preview,
    };
    assert_eq!(preview.execution(), Execution::Immediate);
    assert_eq!(preview.required_capability(), Some(Capability::SetProperty));
    assert_eq!(
        Request::Apply {
            config: DesiredConfig {
                assignments: vec![],
                wallpapers: BTreeMap::new(),
                manager: None
            },
            outputs: None
        }
        .required_capability(),
        None
    );
}

#[test]
fn unknown_fields_and_types_are_refused() {
    refused::<Request>(json!({"type":"status","extra":1}));
    refused::<Request>(json!({"type":"stop","outputs":["A"],"force":true}));
    refused::<Request>(json!({"type":"reboot"}));
    refused::<Request>(json!({"output":"A"}));
    refused::<Request>(
        json!({"type":"set-property","outputs":["A"],"target":{"output":"A"},
        "values":{},"mode":"preview"}),
    );
    // Assignments also appear in status, so the manager-side frame parser
    // checks their keys (any depth); a bad value is refused by the type.
    let set = |assignment: Value| json!({"id":1,"request":{"type":"set-assignment","assignments":{"A":assignment}}});
    refused::<ClientFrame>(set(json!({"output":"A","project":"/p","colour":"red"})));
    refused::<ClientFrame>(set(
        json!({"output":"A","project":"/p","audio":{"volume":1}}),
    ));
    refused::<ClientFrame>(set(
        json!({"output":"A","project":"/p","power":{"hidden":{"mode":"off"}}}),
    ));
    refused::<ClientFrame>(
        json!({"id":1,"request":{"type":"apply","config":{"version":DESIRED_VERSION,
        "assignments":[{"output":"A","project":"/p","web":{"gpu":1}}]}}}),
    );
    // Trusted helper paths belong to the installation (decision `packaging/schema-migration-without-alias`): the
    // former assignment keys are unknown fields, in any version.
    for old in [
        json!({"output":"A","project":"/p","shader_worker":"/w"}),
        json!({"output":"A","project":"/p","script_worker":"/w"}),
        json!({"output":"A","project":"/p","web":{"helper":"/h"}}),
        json!({"output":"A","project":"/p","web":{"runtime":"/r"}}),
    ] {
        refused::<ClientFrame>(set(old.clone()));
        refused::<ClientFrame>(json!({"id":1,"request":{"type":"apply",
            "config":{"version":DESIRED_VERSION,"assignments":[old]}}}));
    }
    refused::<ClientFrame>(json!({"id":1,"request":{"type":"set-settings",
        "manager":{"power":{"battery":{"mode":"off","when":"low"}}}}}));
    refused::<ClientFrame>(json!({"id":1,"request":{"type":"status"},"trace":true}));
    refused::<ClientFrame>(json!({"request":{"type":"status"}}));
    refused::<ClientFrame>(json!({"id":1,"hello":{"protocol":4,"client":"c"}}));
    refused::<ClientFrame>(json!({"id":1,"request":{"type":"status"},"accept":3}));
    refused::<ClientFrame>(json!({"hello":{"protocol":4,"client":""}}));
    refused::<ClientFrame>(json!({"hello":{"protocol":4,"client":"c","os":"linux"}}));
    assert!(
        serde_json::from_str::<ClientFrame>(
            r#"{"hello":{"protocol":4,"client":"first"},"hello":{"protocol":4,"client":"second"}}"#,
        )
        .is_err(),
        "duplicate hello must be rejected before object normalization"
    );
    refused::<ServerFrame>(json!({"id":1,"result":{"type":"status"}}));
    refused::<ServerFrame>(json!({"id":1,"error":{"code":"busy","message":"m"},
        "offer":{"token":1,"meaning":"m"}}));
    refused::<ServerFrame>(json!({"result":{"type":"property","outcome":"applied"}}));
    refused::<ServerFrame>(json!({"id":1,"event":{"type":"lagged"}}));
    refused::<ServerFrame>(json!({}));
}

#[test]
fn parse_assignment_refuses_unknown_nested_key() {
    let valid = json!({
        "output":"A","project":"/p","web":{"timezone":"UTC"},
        "power":{"occluded":{"mode":"reduce","fps":8}}
    });
    let assignment = parse_assignment(valid.clone()).unwrap();
    assert_eq!(assignment.web.unwrap().timezone.as_deref(), Some("UTC"));
    assert_eq!(
        assignment.power.unwrap().occluded,
        Some(PowerPolicy::reduce(8))
    );
    for (path, key, value, expected) in [
        (
            "",
            "colour",
            json!("red"),
            "unknown config field \"colour\"",
        ),
        (
            "/web",
            "helper",
            json!("/h"),
            "web: unknown field \"helper\"",
        ),
        ("/power", "idle", json!({}), "power: unknown field \"idle\""),
        (
            "/power/occluded",
            "bogus",
            json!(1),
            "power.occluded: unknown field \"bogus\"",
        ),
    ] {
        let mut invalid = valid.clone();
        invalid.pointer_mut(path).unwrap()[key] = value;
        let error = parse_assignment(invalid).unwrap_err();
        assert_eq!(error.to_string(), expected, "field {path}/{key}");
    }
}

/// Failed events carry the rejection code and committed events carry the application method.
#[test]
fn transaction_carries_code_and_applied() {
    let failed = serde_json::to_value(Event::Transaction {
        output: "DP-1".into(),
        phase: TransactionPhase::Failed,
        revision: 9,
        message: Some("deadline".into()),
        code: Some(RejectedCode::ActivationTimeout),
        applied: None,
    })
    .unwrap();
    assert_eq!(
        failed,
        json!({"type":"transaction","output":"DP-1","phase":"failed","revision":9,
            "message":"deadline","code":"activation-timeout"})
    );
    let committed = serde_json::to_value(Event::Transaction {
        output: "DP-1".into(),
        phase: TransactionPhase::Committed,
        revision: 10,
        message: None,
        code: None,
        applied: Some(Applied::Live),
    })
    .unwrap();
    assert_eq!(
        committed,
        json!({"type":"transaction","output":"DP-1","phase":"committed","revision":10,
            "applied":"live"})
    );
    assert_eq!(
        "transaction-terminal".parse::<Capability>().unwrap(),
        Capability::TransactionTerminal
    );
}

/// Supersession ends the old change's revision on the wire (не запускался).
#[test]
fn superseded_transaction_round_trips() {
    let message = "superseded by a newer change (revision 10)";
    exact(
        &ServerFrame::Event(Event::Transaction {
            output: "DP-1".into(),
            phase: TransactionPhase::Failed,
            revision: 9,
            message: Some(message.into()),
            code: Some(RejectedCode::Superseded),
            applied: None,
        }),
        json!({"event":{"type":"transaction","output":"DP-1","phase":"failed","revision":9,
            "message":message,"code":"superseded"}}),
    );
}

#[test]
fn recovery_required_transaction_round_trips() {
    exact(
        &ServerFrame::Event(Event::Transaction {
            output: "DP-1".into(),
            phase: TransactionPhase::Failed,
            revision: 9,
            message: None,
            code: Some(RejectedCode::RecoveryRequired),
            applied: None,
        }),
        json!({"event":{"type":"transaction","output":"DP-1","phase":"failed","revision":9,
            "code":"recovery-required"}}),
    );
}

/// A transaction with an unrecognized phase fails to parse as a frame (не запускался)
#[test]
fn event_with_unknown_transaction_phase_is_a_parse_error() {
    let error = serde_json::from_str::<ServerFrame>(
        r#"{"event":{"type":"transaction","output":"DP-1","phase":"future","revision":10}}"#,
    )
    .unwrap_err();
    assert!(
        error.to_string().contains("unknown variant `future`"),
        "{error}"
    );
}

#[test]
fn support_keeps_its_wire_form() {
    exact(&Support::Supported {}, json!({"type":"supported"}));
    exact(
        &Support::Unsupported {
            reason: "video".into(),
        },
        json!({"type":"unsupported","reason":"video"}),
    );
}

#[test]
fn frames_round_trip_with_exact_envelopes() {
    exact(
        &ClientFrame::Hello(ClientHello::new("gui/1")),
        json!({"hello":{"protocol":4,"client":"gui/1"}}),
    );
    exact(
        &ClientFrame::Request {
            id: 7,
            request: Request::Status {},
        },
        json!({"id":7,"request":{"type":"status"}}),
    );
    exact(
        &ClientFrame::Accept { id: 7, token: 42 },
        json!({"id":7,"accept":42}),
    );
    exact(
        &ServerFrame::Hello(ServerHello {
            contract: wlr_control::protocol::Contract::PROTOCOL,
            server: "m/1".into(),
            capabilities: vec![Capability::Status, Capability::OutputEvents],
        }),
        json!({"hello":{"protocol":4,"server":"m/1","capabilities":["status","output-events"]}}),
    );
    exact(
        &ServerFrame::Offer {
            id: 7,
            offer: Offer {
                token: 42,
                meaning: "m".into(),
            },
        },
        json!({"id":7,"offer":{"token":42,"meaning":"m"}}),
    );
    exact(
        &ServerFrame::Error {
            id: None,
            error: ErrorBody {
                code: ErrorCode::UnsupportedProtocol,
                message: "no".into(),
                retry: None,
                supported: Some(ProtocolRange { min: 4, max: 4 }),
                rejection: None,
                refused: Box::default(),
                assignment: None,
                audio: None,
            },
        },
        json!({"error":{"code":"unsupported-protocol","message":"no","supported":{"min":4,"max":4}}}),
    );
    // A stale `expected_audio` answers with the wallpaper's current sound.
    let mut conflict = ErrorBody::new(ErrorCode::Conflict, "changed");
    conflict.audio = Some(Box::default());
    exact(
        &ServerFrame::Error {
            id: Some(4),
            error: conflict.clone(),
        },
        json!({"id":4,"error":{"code":"conflict","message":"changed","audio":{}}}),
    );
    conflict.audio = Some(Box::new(WallpaperAudio {
        volume: Some(26),
        ..WallpaperAudio::default()
    }));
    exact(
        &ServerFrame::Error {
            id: Some(4),
            error: conflict,
        },
        json!({"id":4,"error":{"code":"conflict","message":"changed","audio":{"volume":26}}}),
    );
    exact(
        &ServerFrame::Error {
            id: Some(3),
            error: ErrorBody::new(ErrorCode::Busy, "queue full"),
        },
        json!({"id":3,"error":{"code":"busy","message":"queue full","retry":true}}),
    );
    exact(
        &ServerFrame::Event(Event::Lagged {}),
        json!({"event":{"type":"lagged"}}),
    );
}

#[test]
fn process_restart_is_optional_and_exact() {
    let status = sample_status();
    let wire = serde_json::to_value(&status).unwrap();
    assert!(
        wire["outputs"][1]["process"].get("restart").is_none(),
        "absent restart is not serialized"
    );
    assert_eq!(
        wire["outputs"][1]["process"],
        json!({"kind":"shared","id":"shared:desk","peers":["HDMI-A-2"]})
    );
    assert_eq!(
        wire["outputs"][0]["process"],
        json!({"kind":"separate","id":"output:DP-1","reason":"alone"})
    );
    let mut status = sample_status();
    status.outputs[1].process.as_mut().unwrap().restart = Some(ProcessRestart {
        state: RestartState::Exhausted,
        project: "/w/rain".into(),
        failures: 5,
        limit: 5,
        window_failures: 5,
        window_limit: 10,
        retry_delay_ms: None,
        reason: Some(Problem::new(
            ProblemCode::ProcessExited,
            "group process closed",
        )),
    });
    let wire = serde_json::to_value(&status).unwrap();
    assert_eq!(
        wire["outputs"][1]["process"]["restart"],
        json!({"state":"exhausted","project":"/w/rain","failures":5,"limit":5,
            "window_failures":5,"window_limit":10,"retry_delay_ms":null,
            "reason":{"code":"process-exited","message":"group process closed"}})
    );
    round_trip(&status);
    // Every known monitor is an output, connected or not; a disconnected one
    // keeps its assignment and has no process.
    let wire = serde_json::to_value(sample_status()).unwrap();
    assert_eq!(wire["outputs"][2]["connected"], false);
    assert_eq!(wire["outputs"][2]["make"], "LG");
    assert!(wire["outputs"][2].get("process").is_none());
    assert_eq!(wire["outputs"][0]["refresh_mhz"], 60_000);
    assert_eq!(
        wire["settings"],
        json!({"shared_processes":false,"pointer":false})
    );
    assert!(wire["desktop_policy"].get("manager").is_none());
    exact(
        &SeparateReason::RefusedAfterPrepare,
        json!("refused-after-prepare"),
    );
    exact(&SeparateReason::NoDelegation, json!("no-delegation"));
    exact(
        &SeparateReason::SharedProcessFailed,
        json!("shared-process-failed"),
    );
    exact(&SeparateReason::RecipeDiffers, json!("recipe-differs"));
}

#[test]
fn every_reply_and_event_round_trips() {
    let replies = vec![
        Reply::Status(sample_status()),
        Reply::Outputs {
            outputs: vec![sample_output()],
        },
        Reply::Inspect(sample_inspect()),
        Reply::Accepted {
            revision: 13,
            status: sample_status(),
        },
        Reply::Property {
            outcome: PropertyOutcome::Reprepared,
            revisions: BTreeMap::new(),
        },
        Reply::Property {
            outcome: PropertyOutcome::Applied,
            revisions: BTreeMap::from([("speed".to_owned(), 7)]),
        },
        Reply::Property {
            outcome: PropertyOutcome::Superseded,
            revisions: BTreeMap::new(),
        },
        Reply::Quiesced {
            state_present: true,
            from_revision: 12,
            revision: 13,
        },
    ];
    for reply in replies {
        round_trip(&ServerFrame::Result { id: 1, reply });
    }
    let status_wire = serde_json::to_value(Reply::Status(sample_status())).unwrap();
    assert_eq!(status_wire["type"], "status");
    assert_eq!(status_wire["outputs"][0]["stage"], "active");
    assert_eq!(status_wire["outputs"][1]["stage"], "waiting-for-output");
    assert!(status_wire.get("groups").is_none());
    let events = vec![
        Event::Snapshot {
            seq: 1,
            status: sample_status(),
        },
        Event::StatusChanged {
            seq: 2,
            status: common::status(3),
        },
        Event::Transaction {
            output: "DP-1".into(),
            phase: TransactionPhase::Failed,
            revision: 4,
            message: Some("x".into()),
            code: Some(RejectedCode::ActivationTimeout),
            applied: None,
        },
        Event::Transaction {
            output: "DP-1".into(),
            phase: TransactionPhase::Committed,
            revision: 5,
            message: None,
            code: None,
            applied: Some(Applied::Live),
        },
        Event::OutputsChanged {
            outputs: vec![sample_output()],
        },
        Event::PropertyApplied {
            target: Target::Output("DP-1".into()),
            revision: 7,
            name: "speed".into(),
            value: Some(PropertyValue::Number(1.0)),
            preview: true,
            outcome: LiveOutcome::Applied {
                note: Some(AppliedNote::NoConsumer),
            },
        },
        Event::PropertyApplied {
            target: Target::Output("DP-1".into()),
            revision: 8,
            name: "tint".into(),
            value: None,
            preview: false,
            outcome: LiveOutcome::Rejected {
                code: RejectionCode::NotSupported,
                message: "x".into(),
            },
        },
        Event::Lagged {},
    ];
    for event in events {
        round_trip(&ServerFrame::Event(event));
    }
    exact(
        &sample_output(),
        json!({"name":"DP-1","description":"Dell","logical":{"x":-10,"y":0,"width":2560,"height":1440},
            "physical":{"width":3840,"height":2160},"scale":1.5,"refresh_mhz":59997,"transform":"flipped-90"}),
    );
    round_trip(&sample_inspect());
    exact(
        &Verdict::Unsupported {
            code: "application".into(),
            reason: "not executed".into(),
        },
        json!({"type":"unsupported","code":"application","reason":"not executed"}),
    );
}

#[test]
fn error_message_is_truncated_on_a_char_boundary() {
    let long = "я".repeat(2000); // 4000 bytes
    let body = ErrorBody::new(ErrorCode::Internal, long);
    assert!(body.message.len() <= wlr_control::protocol::MAX_ERROR_MESSAGE_BYTES);
    assert_eq!(body.retry, None);
    assert_eq!(body.to_string().split(':').next(), Some("internal"));
}

#[test]
fn power_policies_in_assignments_and_the_manager_section() {
    let absent: Assignment = serde_json::from_value(json!({"output":"A","project":"/p"})).unwrap();
    assert_eq!(absent.power, None, "absent power means the defaults");
    let mut assignment = Assignment::new("A", "/p");
    assignment.power = Some(OutputPower {
        occluded: Some(PowerPolicy {
            mode: PowerMode::Off,
            fps: None,
        }),
        fullscreen: Some(PowerPolicy {
            mode: PowerMode::Reduce,
            fps: Some(5),
        }),
    });
    exact(
        &assignment,
        json!({"output":"A","project":"/p",
            "power":{"occluded":{"mode":"off"},"fullscreen":{"mode":"reduce","fps":5}}}),
    );
    let manager = ManagerSettings {
        power: Some(ManagerPower {
            idle: Some(IdlePolicy {
                mode: PowerMode::Pause,
                fps: None,
                after_s: Some(900),
            }),
            locked: None,
            battery: Some(PowerPolicy {
                mode: PowerMode::Reduce,
                fps: Some(20),
            }),
        }),
        shared_processes: Some(false),
        pointer: None,
        audio: None,
        recent: Some(RecentWallpapers {
            keep: Some(12),
            for_s: None,
        }),
    };
    let config = DesiredConfig {
        assignments: vec![assignment],
        wallpapers: BTreeMap::new(),
        manager: Some(manager),
    };
    let encoded = serde_json::to_value(&config).unwrap();
    assert_eq!(
        encoded["version"], DESIRED_VERSION,
        "the manager section is written with the current version"
    );
    assert_eq!(
        encoded["manager"],
        json!({"power":{"idle":{"mode":"pause","after_s":900},"battery":{"mode":"reduce","fps":20}},
            "shared_processes":false,"recent":{"keep":12}})
    );
    exact(&config, encoded);
    // `{}` is a reset (present, complete); absent leaves settings unchanged.
    let reset: DesiredConfig =
        serde_json::from_value(json!({"version":DESIRED_VERSION,"assignments":[],"manager":{}}))
            .unwrap();
    assert_eq!(reset.manager(), Some(&ManagerSettings::default()));
    let unchanged: DesiredConfig =
        serde_json::from_value(json!({"version":DESIRED_VERSION,"assignments":[]})).unwrap();
    assert_eq!(unchanged.manager(), None);
    // `shared_processes` absent: on (decision `shared/auto-topology`).
    assert!(ManagerSettings::default().shared_processes_or_default());
    refused::<DesiredConfig>(json!({"version":DESIRED_VERSION,
        "assignments":[{"output":"A","project":"/p"},{"output":"B","project":"/p"}],
        "groups":[{"id":"desk","members":["A","B"]}],"manager":{"power":{}}}));
    refused::<ManagerSettings>(json!({"shared_processes":"yes"}));
    refused::<DesiredConfig>(json!({"version":0,"assignments":[],"manager":{}}));
    // The manager section also appears in status: unknown keys are refused
    // by the manager's frame parser, at any depth.
    let apply = |config: Value| json!({"id":1,"request":{"type":"apply","config":config}});
    refused::<ClientFrame>(apply(
        json!({"version":DESIRED_VERSION,"assignments":[],"manager":{"gpu":{}}}),
    ));
    refused::<ClientFrame>(apply(
        json!({"version":DESIRED_VERSION,"assignments":[],"manager":{"power":{"idle":{"mode":"pause","after":5}}}}),
    ));
}

#[test]
fn manager_audio_wire_shape_and_defaults() {
    let defaults = ManagerSettings::default();
    assert!(defaults.automute_or_default());
    exact(&defaults, json!({}));
    let empty = ManagerSettings {
        audio: Some(ManagerAudio::default()),
        ..ManagerSettings::default()
    };
    assert!(empty.automute_or_default());
    exact(&empty, json!({"audio":{}}));
    for automute in [true, false] {
        let manager = ManagerSettings {
            audio: Some(ManagerAudio {
                automute: Some(automute),
            }),
            ..ManagerSettings::default()
        };
        assert_eq!(manager.automute_or_default(), automute);
        exact(&manager, json!({"audio":{"automute":automute}}));
        exact(
            &ClientFrame::Request {
                id: 1,
                request: Request::SetSettings { manager },
            },
            json!({"id":1,"request":{"type":"set-settings","manager":{"audio":{"automute":automute}}}}),
        );
    }
}

#[test]
fn manager_audio_wire_requests_reject_invalid_shapes() {
    for audio in [
        json!({"foo":true}),
        json!({"automute":"false"}),
        json!({"automute":null}),
        json!([false]),
        Value::Null,
    ] {
        refused::<ClientFrame>(json!({"id":1,"request":{"type":"set-settings",
            "manager":{"audio":audio}}}));
        refused::<ClientFrame>(json!({"id":1,"request":{"type":"apply","config":{
            "version":DESIRED_VERSION,"assignments":[],"manager":{"audio":audio}}}}));
    }
}

#[test]
fn manager_wire_requests_reject_null_at_every_field() {
    for (manager, path) in [
        (Value::Null, "manager"),
        (json!({"shared_processes":null}), "manager.shared_processes"),
        (json!({"pointer":null}), "manager.pointer"),
        (json!({"audio":null}), "manager.audio"),
        (json!({"audio":{"automute":null}}), "manager.audio.automute"),
        (json!({"power":null}), "manager.power"),
        (json!({"power":{"idle":null}}), "manager.power.idle"),
        (
            json!({"power":{"idle":{"mode":null}}}),
            "manager.power.idle.mode",
        ),
        (
            json!({"power":{"idle":{"mode":"reduce","fps":null}}}),
            "manager.power.idle.fps",
        ),
        (
            json!({"power":{"idle":{"mode":"pause","after_s":null}}}),
            "manager.power.idle.after_s",
        ),
        (json!({"power":{"locked":null}}), "manager.power.locked"),
        (
            json!({"power":{"locked":{"mode":null}}}),
            "manager.power.locked.mode",
        ),
        (
            json!({"power":{"locked":{"mode":"reduce","fps":null}}}),
            "manager.power.locked.fps",
        ),
        (json!({"power":{"battery":null}}), "manager.power.battery"),
        (
            json!({"power":{"battery":{"mode":null}}}),
            "manager.power.battery.mode",
        ),
        (
            json!({"power":{"battery":{"mode":"reduce","fps":null}}}),
            "manager.power.battery.fps",
        ),
    ] {
        for request in [
            json!({"type":"set-settings","manager":manager}),
            json!({"type":"apply","config":{
                "version":DESIRED_VERSION,"assignments":[],"manager":manager}}),
        ] {
            let raw = json!({"id":1,"request":request}).to_string();
            let error = serde_json::from_str::<ClientFrame>(&raw)
                .expect_err("explicit null must fail before the request is dispatched");
            assert!(
                error.to_string().starts_with(&format!("{path} must be ")),
                "{raw}: {error}"
            );
        }
    }
}

/// Wire shape of an output rejection, with and without a preset.
#[test]
fn last_rejected_wire_shape() {
    use wlr_control::protocol::{RejectedAssignment, RejectedCode};
    let rejected = RejectedAssignment {
        target: Target::Output("DP-1".into()),
        project: "/w/rain".into(),
        preset: None,
        code: RejectedCode::ActivationFailed,
        message: "shared source profile does not support local target copy".into(),
        revision: 15,
        since_ms: 8000,
    };
    exact(
        &rejected,
        json!({"target":{"output":"DP-1"},"project":"/w/rain","code":"activation-failed",
            "message":"shared source profile does not support local target copy",
            "revision":15,"since_ms":8000}),
    );
    // Decision `shared/group-make-before-break`: a candidate that did not get ready in time.
    exact(
        &RejectedCode::ActivationTimeout,
        json!("activation-timeout"),
    );
    // Omitted while there is no rejection.
    let mut status = sample_status();
    assert!(status.outputs[0].last_rejected.is_none());
    let wire = serde_json::to_value(&status).unwrap();
    assert!(wire["outputs"][0].get("last_rejected").is_none(), "{wire}");
    status.outputs[1].last_rejected = Some(rejected.clone());
    round_trip(&status);
    // Include the preset when the rejected assignment selected one.
    let with_preset = RejectedAssignment {
        preset: Some("/w/rain-preset".into()),
        ..rejected
    };
    exact(
        &with_preset,
        json!({"target":{"output":"DP-1"},"project":"/w/rain","preset":"/w/rain-preset",
            "code":"activation-failed",
            "message":"shared source profile does not support local target copy",
            "revision":15,"since_ms":8000}),
    );
}

/// Wire shape of the parked wallpapers of an output: absent without any, in
/// the manager's order, with the preset only when there is one.
#[test]
fn parked_wire_shape() {
    use wlr_control::protocol::ParkedWallpaper;
    let rain = ParkedWallpaper {
        project: "/w/rain".into(),
        preset: None,
        gpu_bytes: 64 << 20,
    };
    let night = ParkedWallpaper {
        preset: Some("/w/rain-night".into()),
        gpu_bytes: 0,
        ..rain.clone()
    };
    let mut status = sample_status();
    let wire = serde_json::to_value(&status).unwrap();
    assert!(wire["outputs"][0].get("parked").is_none(), "{wire}");
    let decoded: wlr_control::protocol::Status = serde_json::from_value(wire).unwrap();
    assert!(decoded.outputs[0].parked.is_empty());

    status.outputs[0].parked = vec![night, rain];
    let wire = serde_json::to_value(&status).unwrap();
    assert_eq!(
        wire["outputs"][0]["parked"],
        json!([{"project":"/w/rain","preset":"/w/rain-night","gpu_bytes":0},
            {"project":"/w/rain","gpu_bytes":67_108_864}])
    );
    round_trip(&status);
}

/// `Stage` derives `Default` only for literals; a status without `stage` must not
/// read as `stopped` (decision `protocol/playback-rate-field`: the UI never invents a stage).
#[test]
fn output_status_without_stage_is_a_parse_error() {
    let mut wire = serde_json::to_value(sample_status()).unwrap();
    wire["outputs"][0].as_object_mut().unwrap().remove("stage");
    assert!(serde_json::from_value::<wlr_control::protocol::Status>(wire).is_err());
}

#[test]
fn output_status_desktop_profile_is_optional() {
    use wlr_control::protocol::{DesktopManager, DesktopStacking, StackingRule, StackingWarning};
    let mut status = sample_status();
    // Wayland (or not reported yet): no key at all, not null.
    let wire = serde_json::to_value(&status).unwrap();
    assert!(wire["outputs"][0].get("desktop").is_none(), "{wire}");
    // X11 behind xfdesktop: codes, not text.
    status.outputs[0].desktop = Some(DesktopStacking {
        manager: Some(DesktopManager::Xfdesktop),
        rule: StackingRule::AboveManager,
        held: true,
        warnings: vec![StackingWarning::DesktopIconsHidden],
    });
    let wire = serde_json::to_value(&status).unwrap();
    assert_eq!(
        wire["outputs"][0]["desktop"],
        json!({"manager":"xfdesktop","rule":"above-manager","held":true,
            "warnings":["desktop-icons-hidden"]})
    );
    round_trip(&status);
    let none = DesktopStacking {
        manager: None,
        rule: StackingRule::Bottom,
        held: false,
        warnings: vec![StackingWarning::StackingNotHeld],
    };
    exact(
        &none,
        json!({"manager":null,"rule":"bottom","held":false,"warnings":["stacking-not-held"]}),
    );
    for manager in [
        DesktopManager::NemoDesktop,
        DesktopManager::Xfdesktop,
        DesktopManager::Caja,
        DesktopManager::Unknown,
    ] {
        exact(&manager, json!(manager.code()));
        assert_eq!(DesktopManager::from_code(manager.code()), Some(manager));
    }
    exact(&DesktopManager::Unknown, json!("unknown"));
    refused::<DesktopManager>(json!("future-manager"));
    refused::<StackingRule>(json!("future-rule"));
    refused::<StackingRule>(json!(7));
    refused::<StackingWarning>(json!("future-warning"));
}

#[test]
fn playback_rate_support_and_applied_rate() {
    let base = serde_json::to_value(sample_inspect()).unwrap();
    let with = |rate: Value| -> Inspect {
        let mut value = base.clone();
        value["capabilities"]["playback_rate"] = rate;
        serde_json::from_value(value).unwrap()
    };
    assert_eq!(
        with(json!({"type":"unsupported","code":"web-unsupported","reason":"page clocks"}))
            .capabilities
            .playback_rate,
        PlaybackRateSupport::Unsupported {
            code: "web-unsupported".into(),
            reason: "page clocks".into(),
        }
    );
    assert_eq!(
        with(json!({"type":"supported","min":0.25,"max":2.0,"step":0.01}))
            .capabilities
            .playback_rate,
        PlaybackRateSupport::Supported {
            min: 0.25,
            max: 2.0,
            step: 0.01
        }
    );

    let output = |rate: Value| -> OutputStatus {
        serde_json::from_value(
            json!({"name":"A","connected":true,"stage":"active","enabled":true,
            "paused":{"manual":false,"automatic":false},"applied_playback_rate":rate}),
        )
        .unwrap()
    };
    assert_eq!(
        output(json!(1.5)).applied_playback_rate,
        PlaybackRate::from_hundredths(150)
    );
    let mut status = output(json!(0.5));
    assert_eq!(
        serde_json::to_value(&status).unwrap()["applied_playback_rate"],
        json!(0.5)
    );
    status.applied_playback_rate = None;
    assert!(
        serde_json::to_value(&status)
            .unwrap()
            .get("applied_playback_rate")
            .is_none()
    );
}

/// `expected_assignment` (capability `assignment-precondition`, decision
/// `protocol/assignment-precondition`): per output, `null` (no assignment
/// expected) or an assignment; absent is no check. The `conflict` refusal
/// carries the current assignment.
#[test]
fn expected_assignment_and_conflict_round_trip() {
    let base = Assignment::new("DP-1", "/p");
    let one = || assignments(vec![Assignment::new("DP-1", "/q")]);
    exact(
        &Request::SetAssignment {
            assignments: one(),
            expected_assignment: Some(BTreeMap::from([("DP-1".to_owned(), Some(base.clone()))])),
            wallpapers: BTreeMap::new(),
        },
        json!({"type":"set-assignment","assignments":{"DP-1":{"output":"DP-1","project":"/q"}},
            "expected_assignment":{"DP-1":{"output":"DP-1","project":"/p"}}}),
    );
    exact(
        &Request::SetAssignment {
            assignments: one(),
            expected_assignment: Some(BTreeMap::from([("DP-1".to_owned(), None)])),
            wallpapers: BTreeMap::new(),
        },
        json!({"type":"set-assignment","assignments":{"DP-1":{"output":"DP-1","project":"/q"}},
            "expected_assignment":{"DP-1":null}}),
    );
    exact(
        &Request::SetAssignment {
            assignments: one(),
            expected_assignment: None,
            wallpapers: BTreeMap::new(),
        },
        json!({"type":"set-assignment","assignments":{"DP-1":{"output":"DP-1","project":"/q"}}}),
    );
    // The precondition is an assignment, strictly parsed like one.
    refused::<Request>(json!({"type":"set-assignment",
        "assignments":{"DP-1":{"output":"DP-1","project":"/p"}},"expected_assignment":{"DP-1":12}}));
    // Unknown keys inside it are refused by the manager's frame parser, as
    // inside `assignment`.
    refused::<ClientFrame>(json!({"id":1,"request":{"type":"set-assignment",
        "assignments":{"DP-1":{"output":"DP-1","project":"/p"}},
        "expected_assignment":{"DP-1":{"output":"DP-1","project":"/p","extra":1}}}}));
    // Only the two whole-assignment replacements take it.
    refused::<Request>(json!({"type":"set-property","outputs":["DP-1"],
        "values":{"speed":{"type":"number","value":1.0}},"mode":"commit",
        "expected_assignment":{"DP-1":null}}));
    refused::<Request>(json!({"type":"reset-properties","outputs":["DP-1"],
        "expected_assignment":{"DP-1":null}}));

    exact(
        &Capability::AssignmentPrecondition,
        json!("assignment-precondition"),
    );
    let mut conflict = ErrorBody::new(ErrorCode::Conflict, "changed");
    conflict.assignment = Some(Box::new(base));
    assert_eq!(conflict.retry, None, "a conflict is not resent unchanged");
    exact(
        &ServerFrame::Error {
            id: Some(5),
            error: conflict,
        },
        json!({"id":5,"error":{"code":"conflict","message":"changed",
            "assignment":{"output":"DP-1","project":"/p"}}}),
    );
}

#[test]
fn pointer_toggle_replaces_policy_and_requires_a_boolean() {
    let old = json!({"id":1,"request":{"type":"set-assignment","assignments":{
        "desk":{"output":"desk","project":"/fixture/scene","pointer_policy":"passthrough"}}}});
    let error = serde_json::from_value::<ClientFrame>(old).unwrap_err();
    assert!(
        error.to_string().contains("unknown field in request"),
        "{error}"
    );
    for invalid in [json!("false"), json!(0), Value::Null] {
        refused::<Assignment>(
            json!({"output":"desk","project":"/fixture/scene","pointer":invalid}),
        );
        refused::<ManagerSettings>(json!({"pointer":invalid}));
    }
}

#[test]
fn pointer_toggle_round_trips_false_and_canonicalizes_assignment_true() {
    assert!(Assignment::new("desk", "/fixture/scene").pointer_or_default());
    assert!(ManagerSettings::default().pointer_or_default());
    let default = json!({"output":"desk","project":"/fixture/scene"});
    let mut wire = default.clone();
    wire["pointer"] = json!(true);
    let assignment: Assignment = serde_json::from_value(wire.clone()).unwrap();
    assert!(assignment.pointer_or_default());
    assert_eq!(
        serde_json::to_value(assignment.canonical()).unwrap(),
        default
    );

    wire["pointer"] = json!(false);
    let assignment: Assignment = serde_json::from_value(wire.clone()).unwrap();
    assert!(!assignment.pointer_or_default());
    exact(&assignment.canonical(), wire);

    let wire = json!({"pointer":false});
    let settings: ManagerSettings = serde_json::from_value(wire.clone()).unwrap();
    assert!(!settings.pointer_or_default());
    exact(&settings, wire);
    for pointer in [true, false] {
        exact(
            &ClientFrame::Request {
                id: 1,
                request: Request::SetSettings {
                    manager: ManagerSettings {
                        pointer: Some(pointer),
                        ..ManagerSettings::default()
                    },
                },
            },
            json!({"id":1,"request":{"type":"set-settings","manager":{"pointer":pointer}}}),
        );
    }
}

/// A newer manager announces more and sends more: this release keeps working
/// with what it knows.
#[test]
fn unknown_capabilities_and_events_are_skipped() {
    let hello = json!({"hello":{"protocol":4,"server":"m/2","later":1,
        "capabilities":["status","mind-reading","subscribe"]}});
    let Ok(ServerFrame::Hello(hello)) = serde_json::from_value(hello) else {
        panic!("hello");
    };
    assert_eq!(
        hello.capabilities,
        [Capability::Status, Capability::Subscribe]
    );
    assert_eq!(
        serde_json::from_value::<ServerFrame>(
            json!({"event":{"type":"weather-changed","sky":{"clouds":3}}})
        )
        .unwrap(),
        ServerFrame::Event(Event::Unknown)
    );
    let damaged = json!({"event":{"type":"wallpaper-shown","output":7}});
    assert!(
        serde_json::from_value::<ServerFrame>(damaged).is_err(),
        "a known event with a wrong shape is an error, not an unknown one"
    );
    for hello in [
        json!({"client":"x"}),
        json!({"client":"x","core":1,"protocol":4}),
    ] {
        assert!(serde_json::from_value::<ClientFrame>(json!({"hello":hello})).is_err());
    }
}

/// `change` names keys as the settings file does; what the application writes
/// itself is not asked of the service.
#[test]
fn a_change_goes_over_the_wire_as_the_file_spells_it() {
    let wire = json!({
        "type":"change",
        "monitors":[{"outputs":["DP-1"],"set":{"wallpaper":3412342109_u64,"fps":null}}],
        "wallpapers":[{"wallpaper":"aurora","set":{"volume":30},"properties":{"city":"Казань"}}],
        "power":{"idle_after":"15 min"}
    });
    // As the service reads it: the whole frame.
    let frame = json!({"id":7,"request":wire}).to_string();
    let ClientFrame::Request { id: 7, request } = serde_json::from_str(&frame).unwrap() else {
        panic!("{frame}");
    };
    assert_eq!(serde_json::to_value(&request).unwrap(), wire);
    let Request::Change(change) = &request else {
        panic!("{request:?}");
    };
    assert_eq!(change.wallpaper_chosen_for().collect::<Vec<_>>(), ["DP-1"]);
    assert!(!change.is_empty());
    assert_eq!(request.kind(), "change");
    assert_eq!(request.execution(), Execution::Offer);
    assert_eq!(request.required_capability(), Some(Capability::Change));
    for refused in [
        json!({"type":"change","window":{"theme":"dark"}}),
        json!({"type":"change","library":{}}),
        json!({"type":"change","monitors":[{"output":"DP-1","set":{}}]}),
    ] {
        let frame = json!({"id":7,"request":refused}).to_string();
        assert!(
            serde_json::from_str::<ClientFrame>(&frame).is_err(),
            "{frame}"
        );
    }
}

#[test]
fn a_refused_change_names_its_keys_and_the_status_the_file() {
    let error = json!({
        "code":"change-refused","message":"m",
        "refused":[{"key":"monitor.DP-1.fsp","code":"unknown-key","similar":"fps"}]
    });
    let body: ErrorBody = serde_json::from_value(error.clone()).unwrap();
    assert_eq!(body.refused[0].similar.as_deref(), Some("fps"));
    assert_eq!(serde_json::to_value(&body).unwrap(), error);

    let config = json!({
        "path":"/home/u/.config/wallarium/config.toml","state":{"state":"waiting"},
        "problems":[{"line":5,"column":9,"key":"window.theme","code":"wrong-value"}]
    });
    let status: wlr_control::protocol::ConfigStatus =
        serde_json::from_value(config.clone()).unwrap();
    assert_eq!(serde_json::to_value(&status).unwrap(), config);
}
