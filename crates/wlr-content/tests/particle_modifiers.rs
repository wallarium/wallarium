//! Leaf instance modifiers resolve without a GPU or proprietary assets.

#[path = "support/particle.rs"]
mod fixture;

use fixture::{Fixture, node};
use serde_json::json;
use wlr_content::{ContentError, ParticleAlpha, load_scene};

#[test]
fn leaf_modifiers_preserve_distribution_and_resolve_effective_seconds_once() {
    let fixture = Fixture::new();
    let mut data = node();
    data["initializer"] = json!([
        {"name":"lifetimerandom","min":3,"max":5},
        {"name":"alpharandom","min":0.15,"max":0.2,"exponent":2}
    ]);
    fixture.node("root", &data);
    fixture.scene(
        json!([{"particle":"particles/root.json","instanceoverride":{
            "alpha":0.5,"lifetime":1.5,"count":1.5,"rate":2,"size":2.5,"speed":0.1
        }}]),
    );
    let scene = load_scene(&fixture.0, None).unwrap();
    let particle = &scene.particles[0];
    assert_eq!(particle.alpha_multiplier, 0.5);
    assert_eq!(
        particle.alpha,
        Some(ParticleAlpha {
            min: 0.15,
            max: 0.2,
            exponent: 2.
        })
    );
    assert_eq!(particle.lifetime, [4.5, 7.5]);
    assert_eq!(particle.max_count, 16);
    assert_eq!((particle.rate, particle.playback_rate), (1.5, 2.));
    assert_eq!(particle.start_time, 2.);
    assert_eq!(particle.speed, 0.1);
    assert_eq!(particle.size_multiplier, 2.5);
    // The independently specified quarter-range control is 5.25 seconds.
    assert_eq!(
        particle.lifetime[0] + 0.25 * (particle.lifetime[1] - particle.lifetime[0]),
        5.25
    );
}

#[test]
fn absent_initializers_keep_default_lifetime_and_alpha_distribution() {
    let fixture = Fixture::new();
    let mut data = node();
    data["initializer"] = json!([]);
    fixture.node("root", &data);
    for (overrides, expected_alpha, expected_lifetime) in [
        (json!({}), 1., 1.),
        (json!({"alpha":0.3,"lifetime":2}), 0.3, 2.),
        (json!({"alpha":0,"lifetime":3600}), 0., 3600.),
    ] {
        fixture.scene(json!([{"particle":"particles/root.json","instanceoverride":overrides}]));
        let scene = load_scene(&fixture.0, None).unwrap();
        assert_eq!(scene.particles[0].alpha, None);
        assert_eq!(scene.particles[0].alpha_multiplier, expected_alpha);
        assert_eq!(scene.particles[0].lifetime, [expected_lifetime; 2]);
    }
}

#[test]
fn invalid_modifiers_or_effective_endpoints_fail_even_for_invisible_particles() {
    let fixture = Fixture::new();
    for overrides in [
        json!({"alpha":-0.1}),
        json!({"alpha":"NaN"}),
        json!({"alpha":"Infinity"}),
        json!({"alpha":true}),
        json!({"lifetime":0}),
        json!({"lifetime":-1}),
        json!({"lifetime":1e39}),
        json!({"alpha":0,"lifetime":361}),
    ] {
        fixture.node("root", &node()); // Authored lifetime10, so361 exceeds3600.
        fixture.scene(json!([{"particle":"particles/root.json","instanceoverride":overrides}]));
        assert!(matches!(
            load_scene(&fixture.0, None),
            Err(ContentError::Invalid { .. })
        ));
    }
    let mut data = node();
    data["initializer"] = json!([{"name":"lifetimerandom","min":1e-30,"max":1e-30}]);
    fixture.node("root", &data);
    fixture
        .scene(json!([{"particle":"particles/root.json","instanceoverride":{"lifetime":1e-30}}]));
    assert!(
        matches!(
            load_scene(&fixture.0, None),
            Err(ContentError::Invalid { .. })
        ),
        "effective f32 seconds must not underflow to zero"
    );
}

#[test]
fn supported_compound_modifiers_preserve_sequence_and_future_operator_guards() {
    let fixture = Fixture::new();
    // Authored opacity above one is legal; the UNORM target clamps fragments.
    for alpha in [1.01, 5.] {
        fixture
            .scene(json!([{"particle":"particles/root.json","instanceoverride":{"alpha":alpha}}]));
        let scene = load_scene(&fixture.0, None).unwrap();
        assert_eq!(scene.particles[0].alpha_multiplier, alpha as f32);
    }
    for alpha in [1e9, 1e39] {
        fixture
            .scene(json!([{"particle":"particles/root.json","instanceoverride":{"alpha":alpha}}]));
        assert!(matches!(
            load_scene(&fixture.0, None),
            Err(ContentError::Invalid { .. })
        ));
    }
    let mut data = node();
    data["children"] = json!([{"name":"particles/child.json"}]);
    fixture.node("root", &data);
    fixture.node("child", &node());
    for key in ["alpha", "lifetime"] {
        fixture.scene(json!([{"particle":"particles/root.json","instanceoverride":{(key):0.5}}]));
        let scene = load_scene(&fixture.0, None).unwrap();
        assert_eq!(scene.particles.len(), 2);
        for particle in &scene.particles {
            assert_eq!(
                particle.alpha_multiplier,
                if key == "alpha" { 0.5 } else { 1. }
            );
            assert_eq!(
                particle.lifetime,
                [if key == "lifetime" { 5. } else { 10. }; 2]
            );
        }
    }
    fixture.scene(json!([{"particle":"particles/root.json","instanceoverride":{"alpha":0.5}}]));
    for (field, value, expected) in [
        (
            "animationmode",
            json!("once"),
            "particle animationmode once",
        ),
        (
            "operator",
            json!([{"name":"movement"},{"name":"vortex","flags":4}]),
            "particle vortex flags 4",
        ),
    ] {
        let mut data = node();
        data[field] = value;
        fixture.node("root", &data);
        assert!(
            matches!(load_scene(&fixture.0, None), Err(ContentError::Unsupported { ref feature, .. }) if feature == expected)
        );
    }
}
