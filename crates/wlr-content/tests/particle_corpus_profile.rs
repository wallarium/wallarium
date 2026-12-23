//! Particle fields seen in the Workshop corpus: layer color/brightness/opacity,
//! overbright, lifetime bias, randomframe, emitter speed and control points.

#[path = "support/particle.rs"]
mod fixture;

use fixture::{Fixture, node};
use serde_json::json;
use wlr_content::{ContentError, ParticleControlPointAttract, load_scene};

#[test]
fn layer_color_brightness_and_overbright_fold_into_one_rgb_multiplier() {
    let fixture = Fixture::new();
    fixture.write(
        "materials/original.json",
        br#"{"passes":[{"shader":"genericparticle","blending":"additive","textures":["original"],"constantshadervalues":{"ui_editor_properties_overbright":2}}]}"#,
    );
    for (overrides, expected) in [
        // Legacy 0..255 color, normalized like colorrandom.
        (json!({"color":"255 0 51"}), [2., 0., 0.4]),
        // colorn wins over color; brightness scales RGB.
        (
            json!({"color":"0 0 0","colorn":"0.5 1 1","brightness":1.5}),
            [1.5, 3., 3.],
        ),
        (json!({}), [2.; 3]),
    ] {
        fixture.scene(json!([{"particle":"particles/root.json","instanceoverride":overrides}]));
        let scene = load_scene(&fixture.0, None).unwrap();
        let rgb = scene.particles[0].color_multiplier;
        for (actual, expected) in rgb.into_iter().zip(expected) {
            assert!((actual - expected).abs() < 1e-6, "{rgb:?} vs {expected:?}");
        }
    }
    // An instance colour replaces the drawn range; brightness alone keeps it.
    let mut data = node();
    data["initializer"] = json!([{"name":"colorrandom","min":"110 92 20","max":"170 110 40"}]);
    fixture.node("root", &data);
    for (overrides, replaced) in [
        (json!({"colorn":"0 1 1"}), true),
        (json!({"color":"0 221 255"}), true),
        (json!({"brightness":2}), false),
        (json!({"colorn":null}), false),
    ] {
        fixture.scene(json!([{"particle":"particles/root.json","instanceoverride":overrides}]));
        let scene = load_scene(&fixture.0, None).unwrap();
        let system = &scene.particles[0];
        assert_eq!(system.color_min == [1.; 3], replaced, "{overrides}");
        assert_eq!(system.color_max == [1.; 3], replaced, "{overrides}");
    }
    for overrides in [json!({"brightness":-1}), json!({"brightness":1e9})] {
        fixture.scene(json!([{"particle":"particles/root.json","instanceoverride":overrides}]));
        assert!(matches!(
            load_scene(&fixture.0, None),
            Err(ContentError::Invalid { .. })
        ));
    }
}

#[test]
fn fractional_count_keeps_one_slot_and_lifetime_bias_is_explicit() {
    let fixture = Fixture::new();
    let mut data = node();
    data["maxcount"] = json!(1);
    data["initializer"] = json!([{"name":"lifetimerandom","min":1,"max":3,"exponent":2}]);
    fixture.node("root", &data);
    fixture.scene(json!([{"particle":"particles/root.json","instanceoverride":{"count":0.99}}]));
    let scene = load_scene(&fixture.0, None).unwrap();
    assert_eq!(scene.particles[0].max_count, 1);
    assert_eq!(scene.particles[0].lifetime, [1., 3.]);
    assert_eq!(scene.particles[0].lifetime_exponent, 2.);
    // A biased draw needs ordered endpoints, like sizerandom.
    data["initializer"] = json!([{"name":"lifetimerandom","min":3,"max":1,"exponent":2}]);
    fixture.node("root", &data);
    assert!(matches!(
        load_scene(&fixture.0, None),
        Err(ContentError::Invalid { .. })
    ));
    // Other initializers still refuse an unknown bias.
    data["initializer"] = json!([{"name":"velocityrandom","exponent":2}]);
    fixture.node("root", &data);
    assert!(matches!(
        load_scene(&fixture.0, None),
        Err(ContentError::Unsupported { .. })
    ));
}

#[test]
fn randomframe_no_frame_blending_and_emitter_speed_are_parsed() {
    let fixture = Fixture::new();
    let mut data = node();
    data["flags"] = json!(6);
    data["animationmode"] = json!("randomframe");
    data["emitter"] =
        json!([{"name":"sphererandom","rate":1,"speedmin":500,"speedmax":1100,"sign":"0 0 1"}]);
    fixture.node("root", &data);
    let scene = load_scene(&fixture.0, None).unwrap();
    let system = &scene.particles[0];
    assert!(system.random_frame);
    assert!(system.perspective);
    assert_eq!(system.emitter_speed, [500., 1100.]);
    data["emitter"] = json!([{"name":"boxrandom","rate":1,"speedmax":5}]);
    fixture.node("root", &data);
    assert!(matches!(
        load_scene(&fixture.0, None),
        Err(ContentError::Unsupported { .. })
    ));
}

#[test]
fn control_points_resolve_offsets_overrides_and_resting_pointer() {
    let fixture = Fixture::new();
    let mut data = node();
    data["controlpoint"] = json!([
        {"id":0,"flags":1,"offset":"5 5 0"},
        {"id":1,"flags":0,"offset":"10 20 0"},
        {"id":2,"flags":2,"offset":"300 400 0"}
    ]);
    data["emitter"] = json!([{"name":"sphererandom","rate":1,"origin":"1 2 3"}]);
    fixture.node("root", &data);
    // A pointer-linked CP0 leaves the authored emitter origin in effect.
    let scene = load_scene(&fixture.0, None).unwrap();
    let system = &scene.particles[0];
    assert_eq!(system.emitter_origin, [1., 2., 3.]);
    assert!(system.control_points.points[0].follows_pointer);
    assert_eq!(system.control_points.points[1].offset, [10., 20., 0.]);
    assert!(system.control_points.points[2].worldspace);
    // An explicit local control point shifts every spawn.
    data["emitter"] = json!([{"name":"sphererandom","rate":1,"origin":"1 2 3","controlpoint":1}]);
    fixture.node("root", &data);
    fixture.scene(
        json!([{"particle":"particles/root.json","instanceoverride":{"controlpoint1":"7 8 9"}}]),
    );
    let scene = load_scene(&fixture.0, None).unwrap();
    assert_eq!(scene.particles[0].emitter_origin, [8., 10., 12.]);
    assert_eq!(
        scene.particles[0].control_points.points[1].offset,
        [7., 8., 9.]
    );
    for (point, emitter) in [
        (
            json!({"id":1,"flags":4}),
            json!({"name":"sphererandom","rate":1}),
        ),
        (json!({"id":9}), json!({"name":"sphererandom","rate":1})),
        (
            json!({"id":2,"flags":2}),
            json!({"name":"sphererandom","rate":1,"controlpoint":2}),
        ),
        (
            json!({"id":1}),
            json!({"name":"sphererandom","rate":1,"flags":4}),
        ),
    ] {
        data["controlpoint"] = json!([point]);
        data["emitter"] = json!([emitter]);
        fixture.node("root", &data);
        fixture.scene(json!([{"particle":"particles/root.json"}]));
        assert!(load_scene(&fixture.0, None).is_err(), "{point} {emitter}");
    }
    // Emitter flag 2 caps rate emission at one per 60 Hz frame.
    data["controlpoint"] = json!(null);
    data["emitter"] = json!([{"name":"sphererandom","rate":100,"flags":2}]);
    fixture.node("root", &data);
    assert_eq!(load_scene(&fixture.0, None).unwrap().particles[0].rate, 60.);
}

#[test]
fn later_alpha_assignment_overwrites_an_earlier_one() {
    let fixture = Fixture::new();
    let mut data = node();
    data["operator"] = json!([
        {"name":"alphafade","fadeintime":0.1,"fadeouttime":0.1},
        {"name":"alphachange","starttime":0.1}
    ]);
    fixture.node("root", &data);
    let system = &load_scene(&fixture.0, None).unwrap().particles[0];
    assert!(system.alpha_change.is_some());
    assert_eq!([system.fade_in, system.fade_out], [0., 1.]);
    data["operator"] = json!([
        {"name":"alphachange","starttime":0.1},
        {"name":"alphafade","fadeintime":0.2,"fadeouttime":0.5}
    ]);
    fixture.node("root", &data);
    let system = &load_scene(&fixture.0, None).unwrap().particles[0];
    assert!(system.alpha_change.is_none());
    assert_eq!([system.fade_in, system.fade_out], [0.2, 0.5]);
    data["operator"] = json!([
        {"name":"alphafade"},
        {"name":"oscillatealpha"},
        {"name":"alphachange"}
    ]);
    fixture.node("root", &data);
    assert!(matches!(
        load_scene(&fixture.0, None),
        Err(ContentError::Unsupported { .. })
    ));
}

/// 1599437830 shape (`smoke1`: only `fadeintime`): an omitted alphafade time
/// is the engine default 0.5 of normalized life (decision `scene/alphafade-default-half-life`), not "no fade".
#[test]
fn omitted_alphafade_times_are_half_of_life() {
    let fixture = Fixture::new();
    let mut data = node();
    for (operator, expected) in [
        (json!({"name":"alphafade","fadeintime":0.1}), [0.1, 0.5]),
        (json!({"name":"alphafade","fadeouttime":0.9}), [0.5, 0.9]),
        (json!({"name":"alphafade"}), [0.5, 0.5]),
    ] {
        data["operator"] = json!([operator]);
        fixture.node("root", &data);
        let scene = load_scene(&fixture.0, None).unwrap();
        let system = &scene.particles[0];
        assert_eq!([system.fade_in, system.fade_out], expected);
    }
}

#[test]
fn particle_pointer_attract_retains_authored_operators_and_refuses_static_points() {
    let fixture = Fixture::new();
    let mut data = node();
    data["controlpoint"] = json!([{"id":1,"flags":1,"locktopointer":true,"offset":"0 0 0"}]);
    data["operator"] = json!([{"name":"movement"},
        {"name":"controlpointattract","controlpoint":1,"origin":"2 -3 4","scale":-1024,"threshold":32},
        {"name":"controlpointattract","controlpoint":1,"scale":120,"threshold":64}]);
    fixture.node("root", &data);
    let scene = load_scene(&fixture.0, None).unwrap();
    assert_eq!(
        scene.particles[0].control_points.attractions,
        [
            ParticleControlPointAttract {
                control_point: 1,
                origin: [2., -3., 4.],
                scale: -1024.,
                threshold: 32.,
                before_movement: false,
            },
            ParticleControlPointAttract {
                control_point: 1,
                origin: [0.; 3],
                scale: 120.,
                threshold: 64.,
                before_movement: false,
            },
        ]
    );
    data["controlpoint"] = json!([{"id":1,"flags":0,"offset":"4 0 0"}]);
    fixture.node("root", &data);
    assert!(matches!(
        load_scene(&fixture.0, None),
        Err(ContentError::Unsupported { .. })
    ));
}

#[test]
fn control_point_sequence_resolves_worldspace_points_through_the_placement() {
    let fixture = Fixture::new();
    let mut data = node();
    data["controlpoint"] = json!([
        {"id":0,"flags":0,"offset":"0 0 0"},
        {"id":1,"flags":2,"offset":"512 512 0"}
    ]);
    data["initializer"] = json!([{"name":"lifetimerandom","min":1,"max":1},
        {"name":"mapsequencebetweencontrolpoints","count":10,"limitbehavior":"mirror"}]);
    fixture.node("root", &data);
    // Scene 200x200, object at (100,100): world (150,60) is 50 right, 40 up.
    fixture.scene(
        json!([{"particle":"particles/root.json","origin":"100 100 0",
        "instanceoverride":{"controlpoint1":"150 60 0"}}]),
    );
    let scene = load_scene(&fixture.0, None).unwrap();
    let sequence = scene.particles[0].sequence.unwrap();
    assert_eq!(sequence.start, [0.; 3]);
    for (actual, expected) in sequence.end.into_iter().zip([50., -40., 0.]) {
        assert!((actual - expected).abs() < 1e-4, "{:?}", sequence.end);
    }
    assert!(sequence.mirror);
    let steps: Vec<f32> = (0..20).map(|n| sequence.fraction(n) * 9.).collect();
    let expected = [
        0., 1., 2., 3., 4., 5., 6., 7., 8., 9., 8., 7., 6., 5., 4., 3., 2., 1., 0., 1.,
    ];
    for (step, expected) in steps.into_iter().zip(expected) {
        assert!((step - expected).abs() < 1e-4);
    }
    data["initializer"][1]["limitbehavior"] = json!("bounce");
    fixture.node("root", &data);
    assert!(matches!(
        load_scene(&fixture.0, None),
        Err(ContentError::Unsupported { .. })
    ));
}
