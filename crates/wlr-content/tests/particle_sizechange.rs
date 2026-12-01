//! Pinned Almamu assignment law; original-WE size composition unverified.
#[path = "support/particle.rs"]
mod fixture;

use fixture::{Fixture, node};
use serde_json::{Value, json};
use wlr_content::{ContentError, ParticleSizeChange, load_scene};

fn load(fixture: &Fixture, operators: Value) -> Result<wlr_content::Scene, ContentError> {
    let mut data = node();
    data["operator"] = operators;
    fixture.node("root", &data);
    load_scene(&fixture.0, None)
}

#[test]
fn ordered_repeated_sizechanges_preserve_all_fields_defaults_and_wrappers() {
    let fixture = Fixture::new();
    let first = json!({"name":"sizechange","endtime":{"value":0.5},"startvalue":0,"endvalue":1});
    let second = json!({"name":"sizechange","starttime":0.5});
    let expected = [
        ParticleSizeChange {
            start_time: 0.,
            end_time: 0.5,
            start_value: 0.,
            end_value: 1.,
        },
        ParticleSizeChange {
            start_time: 0.5,
            end_time: 1.,
            start_value: 1.,
            end_value: 0.,
        },
    ];
    let scene = load(&fixture, json!([first, second])).unwrap();
    assert_eq!(scene.particles[0].size_changes, expected);
    assert_eq!(scene.particles[0].size_exponent, 1.);
    let scene = load(&fixture, json!([second, first])).unwrap();
    assert_eq!(scene.particles[0].size_changes, [expected[1], expected[0]]);
    assert_eq!(
        load(&fixture, json!([{"name":"sizechange"}]))
            .unwrap()
            .particles[0]
            .size_changes,
        [ParticleSizeChange {
            start_time: 0.,
            end_time: 1.,
            start_value: 1.,
            end_value: 0.
        }]
    );
    assert_eq!(
        load(
            &fixture,
            json!([{"name":"sizechange","starttime":0.5,"endtime":0.5,"startvalue":0,"endvalue":1}])
        )
        .unwrap()
        .particles[0]
            .size_changes[0]
            .start_value,
        0.
    );
    assert!(
        load(&fixture, json!([])).unwrap().particles[0]
            .size_changes
            .is_empty()
    );
}

#[test]
fn sizechange_list_time_value_and_unknown_behavior_limits_are_explicit() {
    let fixture = Fixture::new();
    assert_eq!(
        load(&fixture, json!(vec![json!({"name":"sizechange"}); 64]))
            .unwrap()
            .particles[0]
            .size_changes
            .len(),
        64
    );
    assert!(
        matches!(load(&fixture,json!(vec![json!({"name":"sizechange"});65])),Err(ContentError::Invalid{reason,..}) if reason=="particle sizechange count exceeds 64")
    );
    for patch in [
        json!({"starttime":-0.1}),
        json!({"endtime":1.1}),
        json!({"starttime":0.8,"endtime":0.2}),
        json!({"startvalue":-1}),
        json!({"endvalue":1_000_001}),
        json!({"endvalue":1e39}),
    ] {
        let mut op = json!({"name":"sizechange"});
        op.as_object_mut()
            .unwrap()
            .extend(patch.as_object().unwrap().clone());
        assert!(matches!(
            load(&fixture, json!([op])),
            Err(ContentError::Invalid { .. })
        ));
    }
    for key in [
        "easing",
        "exponent",
        "blendinstart",
        "blendoutend",
        "inputsource",
    ] {
        let mut op = json!({"name":"sizechange"});
        op[key] = json!(1);
        assert!(
            matches!(load(&fixture,json!([op])),Err(ContentError::Unsupported{feature,..}) if feature==format!("particle sizechange {key}"))
        );
    }
}

#[test]
fn biased_size_initializer_is_separate_and_uniform_reversed_endpoints_remain_legacy() {
    let fixture = Fixture::new();
    for (min, max, exponent, accepted) in [
        (50., 450., 5., true),
        (50., 450., 1_000_000., true),
        (50., 450., 0.000_001, true),
        (450., 50., 1., true),
        (450., 50., 5., false),
        (50., 450., 0., false),
        (50., 450., 1_000_001., false),
    ] {
        let mut data = node();
        data["initializer"] =
            json!([{"name":"sizerandom","min":min,"max":max,"exponent":exponent}]);
        fixture.node("root", &data);
        let result = load_scene(&fixture.0, None);
        if accepted {
            let scene = result.unwrap();
            assert_eq!(scene.particles[0].size, [min, max]);
            assert_eq!(scene.particles[0].size_exponent, exponent);
        } else {
            assert!(matches!(result, Err(ContentError::Invalid { .. })));
        }
    }
}

#[test]
fn every_size_initializer_is_validated_before_valid_last_wins_assignment() {
    let fixture = Fixture::new();
    for first in [
        json!({"name":"sizerandom","min":450,"max":50,"exponent":5}),
        json!({"name":"sizerandom","min":50,"max":450,"exponent":0}),
        json!({"name":"sizerandom","min":0,"max":450}),
        json!({"name":"sizerandom","min":50,"max":1_000_001}),
    ] {
        let mut data = node();
        data["initializer"] = json!([first, {"name":"sizerandom","min":50,"max":450}]);
        fixture.node("root", &data);
        assert!(matches!(
            load_scene(&fixture.0, None),
            Err(ContentError::Invalid { reason, .. })
                if reason == "particle size endpoints, multiplier or exponent outside limits"
        ));
    }

    // Valid overwritten initializers still keep authored last-wins behavior,
    // including the legacy uniform reversed range.
    let mut data = node();
    data["initializer"] = json!([
        {"name":"sizerandom","min":50,"max":450,"exponent":5},
        {"name":"sizerandom","min":450,"max":50}
    ]);
    fixture.node("root", &data);
    let scene = load_scene(&fixture.0, None).unwrap();
    assert_eq!(scene.particles[0].size, [450., 50.]);
    assert_eq!(scene.particles[0].size_exponent, 1.);
}

#[test]
fn identity_envelope_preserves_legacy_half_size_bound_and_every_endpoint_is_checked() {
    let fixture = Fixture::new();
    fixture
        .scene(json!([{"particle":"particles/root.json","instanceoverride":{"size":1_000_000}}]));
    let mut data = node();
    data["initializer"] = json!([{"name":"sizerandom","min":1_000_000,"max":1_000_000}]);
    data["operator"] = json!([{"name":"sizechange","startvalue":1,"endvalue":1}]);
    fixture.node("root", &data);
    let scene = load_scene(&fixture.0, None).unwrap();
    assert_eq!(scene.particles[0].size_multiplier, 1_000_000.);
    for field in ["startvalue", "endvalue"] {
        data["operator"][0][field] = json!(2);
        fixture.node("root", &data);
        assert!(
            matches!(load_scene(&fixture.0,None),Err(ContentError::Invalid{reason,..}) if reason=="particle sizechange times, values or effective half-size outside limits")
        );
        data["operator"][0][field] = json!(1);
    }
    // An invalid earlier operator is not hidden by a later identity assignment.
    data["operator"] = json!([{"name":"sizechange","endvalue":2},{"name":"sizechange","startvalue":1,"endvalue":1}]);
    fixture.node("root", &data);
    assert!(matches!(
        load_scene(&fixture.0, None),
        Err(ContentError::Invalid { .. })
    ));
}

#[test]
fn invalid_descendant_sizechange_is_atomic_and_compound_guards_are_retained() {
    let fixture = Fixture::new();
    let mut root = node();
    root["children"] = json!([{"name":"particles/child.json"}]);
    fixture.node("root", &root);
    let mut child = node();
    child["operator"] = json!([{"name":"sizechange","startvalue":-1}]);
    fixture.node("child", &child);
    assert!(
        matches!(load_scene(&fixture.0,None),Err(ContentError::Invalid{asset,..}) if asset=="particles/child.json")
    );
    child["operator"] = json!([{"name":"sizechange"}]);
    child["flags"] = json!(8);
    fixture.node("child", &child);
    assert!(
        matches!(load_scene(&fixture.0,None),Err(ContentError::Unsupported{feature,..}) if feature=="particle flags other than worldspace/no frame blending/perspective")
    );
    root["children"][0]["type"] = json!("eventcustom");
    fixture.node("root", &root);
    assert!(
        matches!(load_scene(&fixture.0,None),Err(ContentError::Unsupported{feature,..}) if feature=="particle child type eventcustom")
    );
}
