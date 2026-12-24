//! Wire form of `fit` and `position` of an assignment and of
//! `capabilities.fit` in inspect.

use serde_json::{Value, json};
use wlr_control::protocol::{Assignment, Fit, FitSupport, Inspect, Position};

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
}

#[test]
fn fit_and_position_round_trip() {
    for (index, (wire, written)) in [
        (
            json!({"output":"A","project":"/p","fit":"cover","position":[0.25,1]}),
            json!({"output":"A","project":"/p","position":[0.25,1.0]}),
        ),
        (
            json!({"output":"B","project":"/p","fit":"contain"}),
            json!({"output":"B","project":"/p","fit":"contain"}),
        ),
        (
            json!({"output":"C","project":"/p","fit":"stretch"}),
            json!({"output":"C","project":"/p","fit":"stretch"}),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let assignment: Assignment = serde_json::from_value(wire).unwrap();
        assert_eq!(assignment.fit, Fit::ALL[index]);
        let corner = Position::from_units(2500, 10_000).unwrap();
        let expected = if index == 0 { corner } else { Position::CENTER };
        assert_eq!(assignment.position, expected);
        assert_eq!(
            serde_json::to_value(&assignment).unwrap(),
            written,
            "cover and the centre are not written"
        );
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

fn inspect_with(fit: Value) -> Inspect {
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
