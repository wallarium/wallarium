//! Parsing and validating `fit` and `position` in desired configs.

use super::*;
use wlr_control::protocol::{Fit, Position};

fn parse(value: Value) -> Result<Config> {
    Config::parse(&serde_json::to_vec(&value).unwrap())
}

fn one(fields: Value) -> Result<Assignment> {
    let mut assignment = json!({"output":"A","project":"/fixture"});
    for (key, value) in fields.as_object().unwrap() {
        assignment[key] = value.clone();
    }
    parse(json!({"version":11,"assignments":[assignment]}))
        .map(|mut config| config.assignments.remove(0))
}

fn at(x: u16, y: u16) -> Position {
    Position::from_units(x, y).unwrap()
}

#[test]
fn reads_and_writes_fit_and_position_only_when_chosen() {
    let config = parse(json!({"version":11,"assignments":[
        {"output":"A","project":"/fixture"},
        {"output":"B","project":"/fixture","fit":"contain"},
        {"output":"C","project":"/fixture","fit":"stretch","position":[0.5,0.5]},
        {"output":"D","project":"/fixture","fit":"cover","position":[0,0.75]}]}))
    .unwrap();
    let placements: Vec<_> = config
        .assignments
        .iter()
        .map(|assignment| (assignment.fit.clone(), assignment.position))
        .collect();
    assert_eq!(
        placements,
        [
            (Fit::Cover, Position::CENTER),
            (Fit::Contain, Position::CENTER),
            (Fit::Stretch, Position::CENTER),
            (Fit::Cover, at(0, 7500)),
        ]
    );
    let encoded: Value = serde_json::from_slice(&config.encode().unwrap()).unwrap();
    assert_eq!(encoded["version"], crate::config::CURRENT_VERSION);
    let written: Vec<_> = encoded["assignments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|assignment| (assignment.get("fit"), assignment.get("position")))
        .collect();
    assert_eq!(
        written,
        [
            (None, None),
            (Some(&json!("contain")), None),
            (Some(&json!("stretch")), None),
            (None, Some(&json!([0.0, 0.75]))),
        ]
    );
    assert_eq!(parse(encoded).unwrap(), config, "round trip");
}

#[test]
fn position_only_with_cover_and_inside_0_to_1() {
    for fit in ["contain", "stretch"] {
        let error = one(json!({"fit":fit,"position":[0,0]})).unwrap_err();
        assert!(
            format!("{error:#}").contains("position is valid only with fit \"cover\""),
            "{fit}: {error:#}"
        );
    }
    for position in [
        json!([-0.01, 0.5]),
        json!([0.5, 1.01]),
        json!([0.5]),
        json!("top"),
        json!(null),
    ] {
        assert!(
            one(json!({"position":position.clone()})).is_err(),
            "{position}"
        );
    }
    for fit in [json!("fill"), json!("Cover"), json!(1)] {
        assert!(one(json!({"fit":fit.clone()})).is_err(), "{fit}");
    }
    assert_eq!(
        one(json!({"position":[0.333_33, 1]})).unwrap().position,
        at(3333, 10_000),
        "rounded to ten-thousandths, the ends included"
    );
}
