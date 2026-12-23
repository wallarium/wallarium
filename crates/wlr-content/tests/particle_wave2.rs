//! Second wave of Workshop particle fields (compatibility r4): legacy control
//! point fields, live capacity, inert refraction constants, unbound slots.

#[path = "support/particle.rs"]
mod fixture;

use fixture::{Fixture, node};
use serde_json::json;
use wlr_content::{
    ContentError, PARTICLE_MAX_CAPACITY, PARTICLE_MAX_RATE, PARTICLE_MAX_SCENE_SLOTS, load_scene,
};

fn unsupported(fixture: &Fixture) -> String {
    match load_scene(&fixture.0, None) {
        Err(error @ ContentError::Unsupported { .. }) => error.to_string(),
        other => panic!("expected unsupported, got {:?}", other.map(|_| ())),
    }
}

#[test]
fn legacy_lock_to_pointer_links_the_point_and_identity_angles_are_accepted() {
    let fixture = Fixture::new();
    let mut data = node();
    // 1427088854: no flags, only the older `locktopointer`; null/zero angles.
    data["controlpoint"] = json!([
        {"id":0,"angles":null,"locktopointer":false},
        {"id":1,"angles":"0 0 0","locktopointer":true,"offset":"0 0 0"},
        {"id":2,"flags":1,"locktopointer":false}
    ]);
    fixture.node("root", &data);
    let points = load_scene(&fixture.0, None).unwrap().particles[0]
        .control_points
        .points;
    assert!(!points[0].follows_pointer);
    assert!(points[1].follows_pointer);
    // Either spelling links the point (flags bit 1 wins over a stale false).
    assert!(points[2].follows_pointer);
    data["controlpoint"] = json!([{"id":1,"angles":"0 0 1"}]);
    fixture.node("root", &data);
    assert!(unsupported(&fixture).contains("controlpoint angles"));
    data["controlpoint"] = json!([{"id":1,"parent":0}]);
    fixture.node("root", &data);
    assert!(unsupported(&fixture).contains("controlpoint field parent"));
    data["controlpoint"] = json!([{"id":1,"locktopointer":"yes"}]);
    fixture.node("root", &data);
    assert!(matches!(
        load_scene(&fixture.0, None),
        Err(ContentError::Invalid { .. })
    ));
}

#[test]
fn authored_capacity_reduces_to_the_steady_state_emission_bound() {
    let fixture = Fixture::new();
    let mut data = node();
    let capacity = |data: &serde_json::Value| {
        fixture.node("root", data);
        load_scene(&fixture.0, None).unwrap().particles[0].max_count
    };
    // 2292746477: 100000 slots, 25/s for 20 s -> ceil(500 * (1 + 1e-6)) + 2.
    data["maxcount"] = json!(100_000);
    data["emitter"] = json!([{"name":"sphererandom","rate":25}]);
    data["initializer"] = json!([{"name":"lifetimerandom","min":5,"max":20}]);
    assert_eq!(capacity(&data), 503);
    // Capacities the renderer already admits stay authored, even above the bound.
    data["maxcount"] = json!(300);
    assert_eq!(capacity(&data), 300);
    data["maxcount"] = json!(PARTICLE_MAX_CAPACITY);
    assert_eq!(capacity(&data), PARTICLE_MAX_CAPACITY);
    // Instance lifetime/count multipliers are part of the bound.
    data["maxcount"] = json!(100_000);
    fixture.scene(json!([{"particle":"particles/root.json",
        "instanceoverride":{"count":2,"lifetime":0.5}}]));
    assert_eq!(capacity(&data), 503);
    fixture.scene(json!([{"particle":"particles/root.json"}]));
    // A silent emitter keeps one slot.
    data["emitter"] = json!([{"name":"sphererandom","rate":0}]);
    assert_eq!(capacity(&data), 1);
    // A live capacity above the renderer budget is unsupported, not invalid.
    data["emitter"] = json!([{"name":"sphererandom","rate":5000}]);
    data["maxcount"] = json!(PARTICLE_MAX_CAPACITY + 1);
    fixture.node("root", &data);
    let message = unsupported(&fixture);
    assert!(
        message.contains(&format!("above {PARTICLE_MAX_CAPACITY}")),
        "{message}"
    );
    data["maxcount"] = json!(0);
    fixture.node("root", &data);
    assert!(matches!(
        load_scene(&fixture.0, None),
        Err(ContentError::Invalid { .. })
    ));
}

#[test]
fn finite_burst_child_capacity_is_its_burst() {
    let fixture = Fixture::new();
    let mut root = node();
    root["children"] = json!([{"name":"particles/hit.json","type":"eventdeath","maxcount":2}]);
    root["initializer"] = json!([{"name":"lifetimerandom","min":1,"max":1}]);
    fixture.node("root", &root);
    let mut hit = node();
    hit["maxcount"] = json!(100_000);
    hit["emitter"] = json!([{"name":"sphererandom","rate":0,"instantaneous":40}]);
    hit["starttime"] = json!(0);
    fixture.node("hit", &hit);
    let scene = load_scene(&fixture.0, None).unwrap();
    let child = &scene.particles[0].event_children[0].systems[0];
    assert_eq!((child.max_count, child.emission_burst), (40, Some(40)));
}

#[test]
fn refract_amount_is_inert_without_refract_and_trailing_unbound_slots_select_nothing() {
    let fixture = Fixture::new();
    // 1427088854 torch / 2292746477 coat splash: REFRACT 0 with an amount.
    fixture.write(
        "materials/original.json",
        br#"{"passes":[{"shader":"genericparticle","blending":"translucent","cullmode":"nocull","depthtest":"disabled","depthwrite":"disabled","combos":{"REFRACT":0},"constantshadervalues":{"ui_editor_properties_refract_amount":0.13},"textures":["original",null]}]}"#,
    );
    let scene = load_scene(&fixture.0, None).unwrap();
    assert!(scene.particles[0].refraction.is_none());
    // Still bounded like the active constant.
    fixture.write(
        "materials/original.json",
        br#"{"passes":[{"shader":"genericparticle","blending":"translucent","cullmode":"nocull","depthtest":"disabled","depthwrite":"disabled","constantshadervalues":{"ui_editor_properties_refract_amount":9},"textures":["original"]}]}"#,
    );
    assert!(matches!(
        load_scene(&fixture.0, None),
        Err(ContentError::Invalid { .. })
    ));
    // An unbound slot between bound ones is not trailing: still refused.
    fixture.write(
        "materials/original.json",
        br#"{"passes":[{"shader":"genericparticle","blending":"translucent","cullmode":"nocull","depthtest":"disabled","depthwrite":"disabled","textures":["original",null,"original"]}]}"#,
    );
    assert!(unsupported(&fixture).contains("exactly one source texture"));
}

#[test]
fn shared_rate_and_scene_slot_limits_are_capabilities() {
    let fixture = Fixture::new();
    let mut data = node();
    // 946001349: 15000/s into 10000 slots is within the shared limits.
    data["maxcount"] = json!(10_000);
    data["emitter"] = json!([{"name":"sphererandom","rate":15000}]);
    data["initializer"] = json!([{"name":"lifetimerandom","min":0.5,"max":5}]);
    fixture.node("root", &data);
    let scene = load_scene(&fixture.0, None).unwrap();
    assert_eq!(scene.particles[0].rate, 15_000.);
    assert_eq!(scene.particles[0].max_count, 10_000);
    data["emitter"] = json!([{"name":"sphererandom","rate":PARTICLE_MAX_RATE * 2.}]);
    fixture.node("root", &data);
    assert!(unsupported(&fixture).contains("effective rate"));
    data["emitter"] = json!([{"name":"sphererandom","rate":-1}]);
    fixture.node("root", &data);
    assert!(matches!(
        load_scene(&fixture.0, None),
        Err(ContentError::Invalid { .. })
    ));
    // Nine layers of 32768 slots exceed the scene aggregate of eight.
    data["maxcount"] = json!(PARTICLE_MAX_CAPACITY);
    data["emitter"] = json!([{"name":"sphererandom","rate":20000}]);
    data["initializer"] = json!([{"name":"lifetimerandom","min":5,"max":5}]);
    fixture.node("root", &data);
    let layers = (0..9)
        .map(|_| json!({"particle":"particles/root.json"}))
        .collect::<Vec<_>>();
    fixture.scene(json!(layers[..8]));
    assert!(load_scene(&fixture.0, None).is_ok());
    fixture.scene(json!(layers));
    assert!(unsupported(&fixture).contains(&format!("above {PARTICLE_MAX_SCENE_SLOTS}")));
}

#[test]
fn default_alpha_writing_is_inert_and_singular_worldspace_is_admitted() {
    let fixture = Fixture::new();
    // 2889673058 dust_motes_0: the editor writes the default explicitly.
    fixture.write(
        "materials/original.json",
        br#"{"passes":[{"shader":"genericparticle","blending":"translucent","cullmode":"nocull","depthtest":"disabled","depthwrite":"disabled","alphawriting":"default","textures":["original"]}]}"#,
    );
    assert!(load_scene(&fixture.0, None).is_ok());
    fixture.write(
        "materials/original.json",
        br#"{"passes":[{"shader":"genericparticle","blending":"translucent","cullmode":"nocull","depthtest":"disabled","depthwrite":"disabled","alphawriting":"disabled","textures":["original"]}]}"#,
    );
    assert!(unsupported(&fixture).contains("alphawriting"));
    fixture.write(
        "materials/original.json",
        br#"{"passes":[{"shader":"genericparticle","blending":"additive","textures":["original"]}]}"#,
    );
    // 946001349: worldspace emitter on a layer scaled `0 3 1`.
    let mut data = node();
    data["flags"] = json!(1);
    fixture.node("root", &data);
    fixture.scene(json!([{"particle":"particles/root.json","scale":"0 3 1"}]));
    let scene = load_scene(&fixture.0, None).expect("worldspace admits a zero-scale emitter");
    let placement = &scene.particles[0].placement;
    assert!(placement.worldspace, "the emitter still uses worldspace");
    assert_eq!(
        placement.model[0], [0.; 4],
        "the spawn basis keeps zero X scale"
    );
    data["flags"] = json!(0);
    fixture.node("root", &data);
    assert!(
        load_scene(&fixture.0, None).is_ok(),
        "plain sprites may collapse"
    );
}

#[test]
fn continuous_children_are_follow_only_without_prewarm_or_records() {
    let fixture = Fixture::new();
    let mut root = node();
    // 1894587105 poweruptrails: a 6/s trail follows each power-up.
    root["children"] = json!([{"name":"particles/trail.json","type":"eventfollow","maxcount":32}]);
    fixture.node("root", &root);
    let mut trail = node();
    trail["flags"] = json!(1);
    trail["maxcount"] = json!(32);
    trail["emitter"] = json!([{"name":"sphererandom","rate":6}]);
    trail["initializer"] = json!([{"name":"lifetimerandom","min":1,"max":1}]);
    trail["starttime"] = json!(0);
    fixture.node("trail", &trail);
    let scene = load_scene(&fixture.0, None).unwrap();
    let child = &scene.particles[0].event_children[0].systems[0];
    assert_eq!((child.rate, child.emission_burst), (6., None));
    assert!(child.placement.worldspace);
    trail["starttime"] = json!(0.5);
    fixture.node("trail", &trail);
    assert!(unsupported(&fixture).contains("prewarm"));
    trail["starttime"] = json!(0);
    trail["children"] = json!([{"name":"particles/hit.json","type":"eventdeath"}]);
    fixture.node("trail", &trail);
    assert!(unsupported(&fixture).contains("continuous event child"));
    trail["children"] = json!(null);
    fixture.node("trail", &trail);
    // Decision `particles/eventspawn-continuous-child`: a continuous eventspawn child (3047405322 Rain_Splash_Drops,
    // rate 1, prewarm 0.01) loads; its prewarm is bounded by one second.
    root["children"][0]["type"] = json!("eventspawn");
    fixture.node("root", &root);
    trail["starttime"] = json!(0.01);
    fixture.node("trail", &trail);
    let scene = load_scene(&fixture.0, None).unwrap();
    let child = &scene.particles[0].event_children[0].systems[0];
    assert_eq!((child.rate, child.emission_burst), (6., None));
    assert_eq!(child.start_time, 0.01);
    trail["starttime"] = json!(2);
    fixture.node("trail", &trail);
    assert!(unsupported(&fixture).contains("prewarm"));
    root["children"][0]["type"] = json!("eventdeath");
    trail["starttime"] = json!(0);
    fixture.node("root", &root);
    fixture.node("trail", &trail);
    assert!(unsupported(&fixture).contains("instantaneous burst"));
}
