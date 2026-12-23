//! Declared static-layer compatibility policy; WE propagation remains unverified.

#[path = "support/particle.rs"]
mod fixture;

use fixture::{Fixture, node};
use serde_json::{Value, json};
use wlr_content::{ContentError, Scene, load_scene};

fn graph() -> Fixture {
    let fixture = Fixture::new();
    for (name, capacity, rate, lifetime, prewarm, children) in [
        (
            "root",
            2,
            4.,
            2.,
            0.,
            json!([{"name":"particles/child.json","origin":"10 20 0"}]),
        ),
        (
            "child",
            3,
            2.,
            4.,
            1.,
            json!([{"name":"particles/grand.json","origin":"7 11 0"}]),
        ),
        ("grand", 4, 1., 6., 3., json!([])),
        ("untreated", 2, 4., 2., 0., json!([])),
    ] {
        let mut data = node();
        data["maxcount"] = json!(capacity);
        data["starttime"] = json!(prewarm);
        data["emitter"][0]["rate"] = json!(rate);
        data["initializer"] = json!([
            {"name":"lifetimerandom","min":lifetime,"max":lifetime},
            {"name":"alpharandom","min":0.2,"max":0.2},
            {"name":"sizerandom","min":40,"max":40},
            {"name":"colorrandom","min":"204 153 102","max":"204 153 102"},
            {"name":"velocityrandom","min":"8 0 0","max":"8 0 0"}
        ]);
        data["children"] = children;
        fixture.node(name, &data);
    }
    fixture
}

fn load(fixture: &Fixture, modifiers: Value) -> Result<Scene, ContentError> {
    fixture.scene(json!([
        {"particle":"particles/root.json","origin":"100 100 0","instanceoverride":modifiers},
        {"particle":"particles/untreated.json","origin":"100 100 0"}
    ]));
    load_scene(&fixture.0, None)
}

#[test]
fn layer_factors_apply_once_at_all_depths_without_changing_placement_or_other_layers() {
    let fixture = graph();
    let baseline = load(&fixture, json!({})).unwrap();
    let scene = load(&fixture, json!({"alpha":{"value":0.5},"lifetime":1.5,"count":1.5,"rate":0.5,"size":2,"speed":0.5,"colorn":"0.25 0.5 0.75"})).unwrap();
    assert_eq!(scene.particles.len(), 4);
    for (index, (capacity, rate, lifetime, prewarm)) in
        [(2, 6., 3., 0.), (3, 3., 6., 0.5), (4, 1.5, 9., 1.5)]
            .into_iter()
            .enumerate()
    {
        let particle = &scene.particles[index];
        assert_eq!(particle.max_count, capacity);
        assert_eq!(particle.rate, rate);
        assert_eq!(particle.lifetime, [lifetime; 2]);
        assert_eq!(
            particle.start_time, prewarm,
            "prewarmed at the playback rate"
        );
        assert_eq!(particle.playback_rate, 0.5);
        assert_eq!(particle.alpha_multiplier, 0.5);
        assert_eq!(particle.size_multiplier, 2.);
        assert_eq!(particle.speed, 0.5);
        assert_eq!(particle.color_multiplier, [0.25, 0.5, 0.75]);
        assert_eq!(
            particle.placement, baseline.particles[index].placement,
            "size factor does not move child origin"
        );
    }
    assert_eq!(scene.particles[1].placement.model[3], [10., -20., 0., 1.]);
    assert_eq!(scene.particles[2].placement.model[3], [17., -31., 0., 1.]);
    let untreated = &scene.particles[3];
    assert_eq!(untreated.max_count, 2);
    assert_eq!(untreated.rate, 4.);
    assert_eq!(untreated.playback_rate, 1.);
    assert_eq!(untreated.lifetime, [2.; 2]);
    assert_eq!(untreated.alpha_multiplier, 1.);
    assert_eq!(untreated.size_multiplier, 1.);
    assert_eq!(untreated.speed, 1.);
    assert_eq!(untreated.color_multiplier, [1.; 3]);
}

#[test]
fn zero_opacity_and_zero_count_remain_distinct_and_descendant_limits_are_atomic() {
    let fixture = graph();
    for modifiers in [json!({"alpha":0}), json!({"count":0})] {
        let scene = load(&fixture, modifiers.clone()).unwrap();
        for (index, particle) in scene.particles[..3].iter().enumerate() {
            assert_eq!(particle.max_count, [2, 3, 4][index]);
            assert_eq!(
                particle.alpha_multiplier,
                if modifiers.get("alpha").is_some() {
                    0.
                } else {
                    1.
                }
            );
            assert_eq!(particle.rate == 0., modifiers.get("count").is_some());
        }
        assert_eq!(scene.particles[3].rate, 4.);
        assert_eq!(scene.particles[3].alpha_multiplier, 1.);
    }
    for (field, value, expected) in [
        (
            // Above 16384 a capacity reduces to the live bound (decision `particles/capacity-clamp-to-live`);
            // an empty one stays invalid.
            "maxcount",
            json!(0),
            "particle capacity below 1",
        ),
        (
            "initializer",
            json!([{"name":"lifetimerandom","min":3000,"max":3000}]),
            "particle effective lifetime outside (0,3600] seconds",
        ),
    ] {
        let mut grand = node();
        grand[field] = value;
        fixture.node("grand", &grand);
        assert!(
            matches!(load(&fixture, json!({"lifetime":2})), Err(ContentError::Invalid { reason, .. }) if reason == expected)
        );
    }
}

#[test]
fn unsupported_descendants_are_not_admitted_by_the_new_layer_policy() {
    let fixture = graph();
    for (field, value, expected) in [
        (
            "flags",
            json!(8),
            "particle flags other than worldspace/no frame blending/perspective",
        ),
        (
            "sequencemultiplier",
            json!(1025),
            "particle sequencemultiplier requires finite0..1024",
        ),
        (
            "children",
            json!([{"name":"particles/missing.json","type":"eventcustom"}]),
            "particle child type eventcustom",
        ),
        (
            "children",
            json!([{"name":"particles/missing.json","probability":0.5}]),
            "particle static child probability",
        ),
    ] {
        let mut grand = node();
        grand[field] = value;
        fixture.node("grand", &grand);
        assert!(
            matches!(load(&fixture,json!({"alpha":0.5,"rate":0.5})),Err(ContentError::Unsupported{feature,..}) if feature == expected)
        );
    }
    let disabled = load(&fixture, json!({"enabled":false})).unwrap();
    assert_eq!(
        disabled.particles.len(),
        1,
        "only the untreated layer remains"
    );
    for (modifiers, expected) in [
        (json!({"tint":"1 0 0"}), "particle instance modifier tint"),
        (
            json!({"controlpoint8":"1 0 0"}),
            "particle instance modifier controlpoint8",
        ),
    ] {
        assert!(matches!(
            load(&fixture, modifiers),
            Err(ContentError::Unsupported { feature,.. }) if feature == expected
        ));
    }
    let mut grand = node();
    grand["children"] = json!([{"name":"particles/root.json"}]);
    fixture.node("grand", &grand);
    assert!(
        matches!(load(&fixture,json!({"rate":0.5})),Err(ContentError::Invalid{reason,..}) if reason.contains("cycle"))
    );
}

#[test]
fn sibling_asset_reuse_and_a_second_layer_keep_independent_modifier_values() {
    let fixture = Fixture::new();
    let mut root = node();
    root["children"] = json!([
        {"name":"particles/leaf.json","origin":"3 5 0"},
        {"name":"particles/leaf.json","origin":"7 11 0"}
    ]);
    fixture.node("root", &root);
    fixture.node("leaf", &node());
    fixture.scene(json!([
        {"particle":"particles/root.json","origin":"100 100 0","instanceoverride":{"alpha":0.5,"lifetime":0.5,"count":2}},
        {"particle":"particles/leaf.json","origin":"100 100 0"}
    ]));
    let scene = load_scene(&fixture.0, None).unwrap();
    assert_eq!(scene.particles.len(), 4);
    for particle in &scene.particles[..3] {
        assert_eq!(particle.alpha_multiplier, 0.5);
        assert_eq!(particle.lifetime, [5.; 2]);
        assert_eq!(particle.rate, 2.);
    }
    assert_eq!(scene.particles[1].placement.model[3], [3., -5., 0., 1.]);
    assert_eq!(scene.particles[2].placement.model[3], [7., -11., 0., 1.]);
    assert_eq!(scene.particles[3].alpha_multiplier, 1.);
    assert_eq!(scene.particles[3].lifetime, [10.; 2]);
    assert_eq!(scene.particles[3].rate, 1.);
}

#[test]
fn invisible_or_zero_rate_layers_still_obey_whole_graph_limits_and_strict_child_schema() {
    let fixture = graph();
    let mut root = node();
    root["children"] = json!(vec![json!({"name":"particles/leaf.json"}); 64]);
    fixture.node("root", &root);
    fixture.node("leaf", &node());
    assert!(
        matches!(load(&fixture,json!({"alpha":0,"rate":0})),Err(ContentError::Invalid{reason,..}) if reason == "scene expanded particle count exceeds 64")
    );
    for index in 0..=9 {
        let mut data = node();
        if index < 9 {
            data["children"] = json!([{"name":format!("particles/level{}.json",index+1)}]);
        }
        fixture.node(&format!("level{index}"), &data);
    }
    fixture.scene(json!([{"particle":"particles/level0.json","instanceoverride":{"size":2}}]));
    assert!(
        matches!(load_scene(&fixture.0,None),Err(ContentError::Invalid{reason,..}) if reason == "particle child depth exceeds 8 edges")
    );
    root["children"] = json!([{"name":"particles/leaf.json","instanceoverride":{"alpha":0.5}}]);
    fixture.node("root", &root);
    assert!(
        matches!(load(&fixture,json!({"alpha":0.5})),Err(ContentError::Unsupported{feature,..}) if feature == "particle child field instanceoverride")
    );
    root["children"] = json!([{"name":"../outside.json"}]);
    fixture.node("root", &root);
    assert!(matches!(
        load(&fixture, json!({"alpha":0.5})),
        Err(ContentError::Invalid { .. })
    ));
    // Perspective bit4 remains an admitted definition, not an override opt-out.
    root["children"] = json!([{"name":"particles/leaf.json"}]);
    fixture.node("root", &root);
    let mut leaf = node();
    leaf["flags"] = json!(4);
    fixture.node("leaf", &leaf);
    let scene = load(&fixture, json!({"alpha":0.5})).unwrap();
    assert!(scene.particles[1].perspective);
    assert_eq!(scene.particles[1].alpha_multiplier, 0.5);
}
