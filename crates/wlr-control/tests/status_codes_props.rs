//! Stable problem codes in status (decision `protocol/status-error-codes`)
//! and the property schema fields of `inspect` (decision
//! `protocol/inspect-property-schema`): exact JSON, unknown values kept.

use std::collections::BTreeSet;

use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use wlr_control::protocol::{
    DesktopMode, DesktopPolicyStatus, ManagerSettings, OutputStatus, Problem, ProblemCode,
    ProcessId, ProcessKind, ProcessRestart, ProcessStatus, PropertyKind, PropertySchema,
    PropertyValue, RestartState, Stage, Status,
};

/// Serializes, checks the exact JSON, and decodes back to an equal value.
fn exact<T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug>(value: &T, wire: Value) {
    let encoded = serde_json::to_value(value).unwrap();
    assert_eq!(encoded, wire, "encoding of {value:?}");
    let decoded: T = serde_json::from_value(wire).unwrap();
    assert_eq!(&decoded, value);
}

#[test]
fn problem_is_a_code_with_an_optional_message() {
    exact(
        &Problem::new(ProblemCode::ProcessExited, "exit=signal 11"),
        json!({"code":"process-exited","message":"exit=signal 11"}),
    );
    exact(
        &Problem::new(ProblemCode::ResourceExhausted, "memory limit reached"),
        json!({"code":"resource-exhausted","message":"memory limit reached"}),
    );
    exact(
        &Problem::bare(ProblemCode::CleanupUnconfirmed),
        json!({"code":"cleanup-unconfirmed"}),
    );
    // The problem record ignores extra fields.
    let newer: Problem =
        serde_json::from_value(json!({"code":"restart-blocked","hint":"fix"})).unwrap();
    assert_eq!(newer, Problem::bare(ProblemCode::RestartBlocked));
    // The code is required: a bare string (the protocol 2 draft form) is not
    // a problem.
    assert!(serde_json::from_value::<Problem>(json!("boom")).is_err());
    assert!(serde_json::from_value::<Problem>(json!({"message":"boom"})).is_err());
}

#[test]
fn problem_codes_are_kebab_case_and_distinct() {
    let expected = [
        "process-exited",
        "resource-exhausted",
        "gpu-lost",
        "gpu-out-of-memory",
        "launch-failed",
        "activation-failed",
        "activation-timeout",
        "script-worker-missing",
        "observation-failed",
        "cleanup-unconfirmed",
        "previous-manager-unconfirmed",
        "desktop-ended",
        "restart-exhausted",
        "restart-blocked",
        "audio-disabled-after-failures",
        "audio-failed",
        "restore-failed",
        "desktop-policy-failed",
        "shutdown-incomplete",
        "internal-error",
    ];
    let codes: Vec<&str> = ProblemCode::KNOWN.iter().map(ProblemCode::code).collect();
    assert_eq!(codes, expected);
    assert_eq!(
        codes.iter().collect::<BTreeSet<_>>().len(),
        codes.len(),
        "codes are distinct"
    );
    for code in ProblemCode::KNOWN {
        exact(&code, json!(code.code()));
    }
}

fn status_with_problems() -> Status {
    Status {
        revision: 3,
        durability_unknown: false,
        previous_owner_unconfirmed: false,
        last_error: Some(Problem::new(
            ProblemCode::RestoreFailed,
            "saved intent unreadable",
        )),
        desktop_policy: DesktopPolicyStatus {
            mode: DesktopMode::Auto,
        },
        outputs: vec![OutputStatus {
            name: "DP-1".into(),
            connected: true,
            stage: Stage::RecoveryRequired,
            enabled: true,
            last_failure: Some(Problem::new(ProblemCode::ProcessExited, "exit=signal 11")),
            recovery: Some(Problem::new(ProblemCode::RestartExhausted, "5 failures")),
            process: Some(ProcessStatus {
                kind: ProcessKind::Shared,
                id: ProcessId("shared:1".into()),
                peers: vec!["DP-2".into()],
                reason: None,
                restart: Some(ProcessRestart {
                    state: RestartState::Exhausted,
                    project: "/w/rain".into(),
                    failures: 5,
                    limit: 5,
                    window_failures: 5,
                    window_limit: 10,
                    retry_delay_ms: None,
                    reason: Some(Problem::bare(ProblemCode::ProcessExited)),
                }),
            }),
            ..OutputStatus::default()
        }],
        settings: ManagerSettings::default(),
        wallpapers: Vec::new(),
        config: None,
        installation: wlr_control::protocol::InstallationStatus::default(),
        diagnostics: None,
    }
}

#[test]
fn status_problem_fields_carry_codes() {
    let status = status_with_problems();
    let wire = serde_json::to_value(&status).unwrap();
    assert_eq!(
        wire["last_error"],
        json!({"code":"restore-failed","message":"saved intent unreadable"})
    );
    let output = &wire["outputs"][0];
    assert_eq!(
        output["last_failure"],
        json!({"code":"process-exited","message":"exit=signal 11"})
    );
    assert_eq!(
        output["recovery"],
        json!({"code":"restart-exhausted","message":"5 failures"})
    );
    assert_eq!(
        output["process"]["restart"]["reason"],
        json!({"code":"process-exited"})
    );
    let decoded: Status = serde_json::from_value(wire.clone()).unwrap();
    assert_eq!(decoded, status);
    // The warning of a process running without sound is a code, not a
    // prefix of a text.
    let mut warned = wire.clone();
    warned["outputs"][0]["last_failure"] = json!({"code":"audio-disabled-after-failures",
        "message":"the sound of project /w/rain failed 3 times in a row"});
    let decoded: Status = serde_json::from_value(warned).unwrap();
    assert_eq!(
        decoded.outputs[0].last_failure.as_ref().unwrap().code,
        ProblemCode::AudioDisabledAfterFailures
    );
    // A text where a problem belongs is a parse error, not a silent loss.
    let mut text = wire;
    text["outputs"][0]["recovery"] = json!("run `manager recover`");
    assert!(serde_json::from_value::<Status>(text).is_err());
}

fn schema(name: &str, kind: PropertyKind) -> PropertySchema {
    PropertySchema {
        name: name.into(),
        kind,
        text: None,
        default: None,
        raw_default: None,
        min: None,
        max: None,
        step: None,
        precision: None,
        fraction: None,
        editable: None,
        file_type: None,
        mode: None,
        authored: None,
        options: Vec::new(),
        condition: None,
        order: None,
        value: None,
        source: None,
    }
}

/// The JSON of [`schema`] with every always-written field `null`.
fn schema_wire(name: &str, kind: Value) -> Value {
    json!({"name":name,"kind":kind,"text":null,"default":null,"raw_default":null,
        "min":null,"max":null,"step":null,"precision":null,"fraction":null,
        "editable":null,"file_type":null,"mode":null,"options":[],
        "condition":null,"order":null})
}

#[test]
fn property_schema_carries_file_directory_and_slider_details() {
    let mut file = schema("video", PropertyKind::File);
    file.file_type = Some("video".into());
    let mut wire = schema_wire("video", json!("file"));
    wire["file_type"] = json!("video");
    exact(&file, wire);

    let mut directory = schema("photos", PropertyKind::Directory);
    directory.mode = Some("fetchall".into());
    let mut wire = schema_wire("photos", json!("directory"));
    wire["mode"] = json!("fetchall");
    exact(&directory, wire);

    let mut slider = schema("speed", PropertyKind::Slider);
    slider.min = Some(0.0);
    slider.max = Some(10.0);
    slider.editable = Some(true);
    slider.default = Some(PropertyValue::Number(1.0));
    slider.raw_default = Some(json!(1));
    slider.condition = Some("show.value".into());
    slider.order = Some(4);
    let mut wire = schema_wire("speed", json!("slider"));
    wire["min"] = json!(0.0);
    wire["max"] = json!(10.0);
    wire["editable"] = json!(true);
    wire["default"] = json!({"type":"number","value":1.0});
    wire["raw_default"] = json!(1);
    wire["condition"] = json!("show.value");
    wire["order"] = json!(4);
    exact(&slider, wire);
}

#[test]
fn property_schema_of_an_unknown_kind_keeps_the_authored_definition() {
    let authored = json!({"type":"usershortcut","text":"Open","value":"ctrl+o","extra":[1,2]});
    let mut unknown = schema("open", PropertyKind::Unknown("usershortcut".into()));
    unknown.raw_default = Some(json!("ctrl+o"));
    unknown.authored = Some(authored.clone());
    let mut wire = schema_wire("open", json!({"unknown":"usershortcut"}));
    wire["raw_default"] = json!("ctrl+o");
    wire["authored"] = authored;
    exact(&unknown, wire);
}
