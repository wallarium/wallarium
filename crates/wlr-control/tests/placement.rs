//! Wire form of `fit` and `position` (desired config version 7) and of
//! `capabilities.fit` in inspect.

use serde_json::{Value, json};
use wlr_control::protocol::{
    Assignment, ClientFrame, DESIRED_VERSION, DesiredConfig, Fit, FitSupport, InspectV1, Position,
};

fn refused<T: serde::de::DeserializeOwned + std::fmt::Debug>(wire: Value) {
    let result = serde_json::from_value::<T>(wire.clone());
    assert!(result.is_err(), "{wire} decoded as {result:?}");
}

#[test]
fn defaults_are_not_written() {
    let wire = serde_json::to_value(Assignment::new("A", "/p")).unwrap();
    assert_eq!(wire, json!({"output":"A","project":"/p"}));
    let explicit: Assignment = serde_json::from_value(
        json!({"output":"A","project":"/p","fit":"cover","position":[0.5,0.5]}),
    )
    .unwrap();
    assert_eq!(
        explicit,
        Assignment::new("A", "/p"),
        "explicit defaults are the defaults"
    );
    assert!(!explicit.needs_v7());
}

#[test]
fn fit_and_position_round_trip_in_the_current_version() {
    let wire = json!({"version":DESIRED_VERSION,"assignments":[
        {"output":"A","project":"/p","fit":"cover","position":[0.25,1]},
        {"output":"B","project":"/p","fit":"contain"},
        {"output":"C","project":"/p","fit":"stretch"}]});
    let config: DesiredConfig = serde_json::from_value(wire).unwrap();
    let assignments = config.assignments();
    assert_eq!(
        assignments
            .iter()
            .map(|assignment| assignment.fit.clone())
            .collect::<Vec<_>>(),
        Fit::ALL
    );
    assert_eq!(
        assignments[0].position,
        Position::from_units(2500, 10_000).unwrap()
    );
    assert!(assignments.iter().all(Assignment::needs_v7));
    assert_eq!(
        serde_json::to_value(&config).unwrap(),
        json!({"version":DESIRED_VERSION,"assignments":[
            {"output":"A","project":"/p","position":[0.25,1.0]},
            {"output":"B","project":"/p","fit":"contain"},
            {"output":"C","project":"/p","fit":"stretch"}]}),
        "cover and the centre are not written"
    );
}

#[test]
fn fields_in_an_older_version_are_shape_errors() {
    for version in 0..7 {
        for assignment in [
            json!({"output":"A","project":"/p","fit":"contain"}),
            json!({"output":"A","project":"/p","position":[0,0]}),
        ] {
            refused::<DesiredConfig>(json!({"version":version,"assignments":[assignment]}));
            refused::<DesiredConfig>(json!({"version":version,
                "assignments":[assignment,{"output":"B","project":"/p"}],
                "groups":[{"id":"g","members":["A","B"]}]}));
        }
    }
}

#[test]
fn position_is_two_numbers_in_0_to_1() {
    for position in [
        json!([1.0001, 0.5]),
        json!([0.5, -0.0001]),
        json!([2, 0]),
        json!([0.5]),
        json!([0.5, 0.5, 0.5]),
        json!("top"),
        json!({"x":0.5,"y":0.5}),
        json!(["0.5", 0.5]),
    ] {
        refused::<Assignment>(json!({"output":"A","project":"/p","position":position}));
    }
    refused::<Assignment>(json!({"output":"A","project":"/p","fit":1}));
    // The ends are inside; a value is rounded to ten-thousandths.
    let at = |position: Value| {
        serde_json::from_value::<Assignment>(
            json!({"output":"A","project":"/p","position":position}),
        )
        .unwrap()
        .position
    };
    assert_eq!(at(json!([0, 1])), Position::from_units(0, 10_000).unwrap());
    assert_eq!(
        at(json!([0.123_456, 0.999_96])),
        Position::from_units(1235, 10_000).unwrap()
    );
    assert_eq!(
        Position::new(f64::NAN, 0.5),
        Err(wlr_control::protocol::PositionError)
    );
}

#[test]
fn worker_spelling_uses_a_dot_and_no_padding() {
    for (position, text) in [
        (Position::from_units(0, 10_000).unwrap(), "0,1"),
        (Position::from_units(2500, 3333).unwrap(), "0.25,0.3333"),
        (Position::CENTER, "0.5,0.5"),
    ] {
        assert_eq!(position.to_string(), text);
    }
    assert_eq!(Fit::Contain.to_string(), "contain");
}

/// The fields pass the strict request parser; a position outside 0..1
/// refuses the frame.
#[test]
fn set_assignment_request_carries_the_fields() {
    let set = |position: Value| {
        json!({"id":1,"request":{"type":"set-assignment",
            "assignments":{"A":{"output":"A","project":"/p","fit":"cover","position":position}}}})
    };
    refused::<ClientFrame>(set(json!([1.5, 0])));
    let frame: ClientFrame = serde_json::from_value(set(json!([0, 0]))).unwrap();
    let ClientFrame::Request { request, .. } = frame else {
        panic!("not a request: {frame:?}");
    };
    let wlr_control::protocol::Request::SetAssignment { assignments, .. } = request else {
        panic!("not set-assignment: {request:?}");
    };
    assert_eq!(
        assignments.get("A").unwrap().position,
        Position::from_units(0, 0).unwrap()
    );
}

fn inspect_with(fit: Value) -> InspectV1 {
    let mut wire = json!({"kind":"scene","title":null,"verdict":{"type":"supported"},
        "properties":[],"capabilities":{
            "playback_rate":{"type":"unsupported","code":"kind-unsupported","reason":"r"},
            "audio":{"type":"supported"},"audio_reactive":{"type":"supported"},
            "pointer":{"type":"supported"},"shared":{"type":"supported"}}});
    wire["capabilities"]["fit"] = fit;
    serde_json::from_value(wire).expect("inspect decodes")
}

#[test]
fn inspect_fit_capability() {
    let supported = FitSupport::Supported {
        modes: Fit::ALL.to_vec(),
    };
    assert_eq!(
        serde_json::to_value(&supported).unwrap(),
        json!({"type":"supported","modes":["cover","contain","stretch"]})
    );
    assert_eq!(
        inspect_with(json!({"type":"supported","modes":["cover","contain","stretch"]}))
            .capabilities
            .fit,
        supported
    );
    let web = json!({"type":"unsupported","code":"web-unsupported","reason":"page layout"});
    assert_eq!(
        inspect_with(web).capabilities.fit,
        FitSupport::Unsupported {
            code: "web-unsupported".into(),
            reason: "page layout".into(),
        }
    );
}

/// Only `cover` takes a position; the others accept only the centre. The
/// wire assignment and the manager's validator ask the same method.
#[test]
fn only_cover_takes_a_position() {
    let corner = Position::new(0.0, 0.0).unwrap();
    for fit in Fit::ALL {
        let takes = fit == Fit::Cover;
        assert_eq!(fit.takes_position(), takes, "{fit}");
        assert!(fit.accepts_position(Position::CENTER), "{fit}");
        assert_eq!(fit.accepts_position(corner), takes, "{fit}");
        let mut assignment = Assignment::new("A", "/p");
        assignment.fit = fit.clone();
        assignment.position = corner;
        assert_eq!(assignment.placement_is_valid(), takes, "{fit}");
    }
}

/// `fit` in a manager's hello is the typed capability, not an unknown string.
#[test]
fn fit_capability_is_typed() {
    use wlr_control::protocol::Capability;
    let parsed: Capability = serde_json::from_value(json!("fit")).unwrap();
    assert_eq!(parsed, Capability::Fit);
    assert_eq!(
        serde_json::to_value(&Capability::Fit).unwrap(),
        json!("fit")
    );
}
