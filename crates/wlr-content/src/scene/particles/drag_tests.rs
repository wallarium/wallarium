use super::*;
use serde_json::json;

use super::tests::fixture;

#[test]
fn parser_retains_signed_authored_drag_and_zero_defaults() {
    let fixture = fixture::Fixture::new();
    for value in [-0.1, 0., 0.25] {
        let mut node = fixture::node();
        node["operator"] = json!([
            {"name":"movement","drag":{"value":value},"gravity":"1 2 3"},
            {"name":"angularmovement","drag":value,"force":"0.1 -0.2 0.3"}
        ]);
        fixture.node("root", &node);
        let scene = crate::load_scene(&fixture.0, None).unwrap();
        let system = &scene.particles[0];
        assert_eq!(system.linear_drag, value as f32);
        assert_eq!(system.gravity, [1., 2., 3.]);
        let angular = system.angular_motion.unwrap();
        assert_eq!(angular.drag, value as f32);
        assert_eq!(angular.acceleration, [0.1, -0.2, 0.3]);
    }
    let mut node = fixture::node();
    node["operator"] = json!([{"name":"movement"},{"name":"angularmovement"}]);
    fixture.node("root", &node);
    let scene = crate::load_scene(&fixture.0, None).unwrap();
    assert_eq!(scene.particles[0].linear_drag, 0.);
    assert_eq!(scene.particles[0].angular_motion.unwrap().drag, 0.);
}

#[test]
fn nonzero_drag_does_not_collapse_order_or_ignore_unsupported_fields() {
    let fixture = fixture::Fixture::new();
    for operators in [
        json!([{"name":"movement","drag":0.5},{"name":"movement"}]),
        json!([{"name":"movement"},{"name":"movement","drag":-0.5}]),
        json!([{"name":"movement","drag":0.5,"worldspace":true}]),
        json!([{"name":"movement","drag":0.5,"blendinstart":0.2}]),
        json!([{"name":"movement","drag":0.5,"mystery":1}]),
        json!([{"name":"angularmovement","drag":0.5,"blendinstart":0.2}]),
        json!([{"name":"angularmovement","drag":0.5},{"name":"angularmovement"}]),
    ] {
        let mut node = fixture::node();
        node["operator"] = operators;
        fixture.node("root", &node);
        assert!(matches!(
            crate::load_scene(&fixture.0, None),
            Err(ContentError::Unsupported { .. })
        ));
    }
    // Existing zero-drag last-gravity behavior is preserved, not reinterpreted.
    let mut node = fixture::node();
    node["operator"] =
        json!([{"name":"movement","gravity":"1 0 0"},{"name":"movement","gravity":"2 0 0"}]);
    fixture.node("root", &node);
    assert_eq!(
        crate::load_scene(&fixture.0, None).unwrap().particles[0].gravity,
        [2., 0., 0.]
    );
}

#[test]
fn invalid_drag_and_finite_lifetime_growth_fail_atomically_then_recover() {
    let fixture = fixture::Fixture::new();
    for name in ["movement", "angularmovement"] {
        for value in [
            json!(1_000_001.),
            json!(-1_000_001.),
            json!(1e300),
            json!("bad"),
            json!({"value":1,"script":"return 1;"}),
        ] {
            let mut node = fixture::node();
            node["operator"] = json!([{"name":name,"drag":value}]);
            fixture.node("root", &node);
            assert!(crate::load_scene(&fixture.0, None).is_err());
        }
        let mut node = fixture::node();
        node["operator"] = if name == "movement" {
            json!([{"name":name,"drag":-100,"gravity":"1 0 0"}])
        } else {
            json!([{"name":name,"drag":-100,"force":"1 0 0"}])
        };
        fixture.node("root", &node);
        let error = crate::load_scene(&fixture.0, None).unwrap_err();
        assert!(matches!(error, ContentError::Invalid { .. }));
        assert!(
            error
                .to_string()
                .contains("finite lifetime motion envelope")
        );
    }
    fixture.node("root", &fixture::node());
    assert_eq!(
        crate::load_scene(&fixture.0, None).unwrap().particles.len(),
        1
    );
}
