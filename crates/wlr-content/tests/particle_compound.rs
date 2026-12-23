//! Bounded static graphs use the public loader, without proprietary assets or a GPU.
#[path = "support/shader_host.rs"]
mod shader_host;

#[path = "support/particle.rs"]
mod fixture;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use fixture::{Fixture, node};
use serde_json::json;
use wlr_content::{ContentError, ParticleEmitterShape};

impl Fixture {
    fn load(&self) -> Result<wlr_content::Scene, ContentError> {
        wlr_content::load_scene(&self.0, None)
    }
}

#[test]
fn static_children_flatten_in_authored_dfs_order_with_independent_prewarm() {
    let fixture = Fixture::new();
    let mut root = node();
    root["children"] = json!([{"particle":"particles/first.json"},{"name":"particles/second.json","origin":"5 7 11"}]);
    fixture.node("root", &root);
    let mut first = node();
    first["starttime"] = json!(2);
    first["children"] = json!([{"name":"particles/grandchild.json"}]);
    fixture.node("first", &first);
    let mut second = node();
    second["starttime"] = json!(3);
    fixture.node("second", &second);
    let mut grandchild = node();
    grandchild["starttime"] = json!(4);
    fixture.node("grandchild", &grandchild);
    let scene = fixture.load().unwrap();
    assert_eq!(
        scene
            .particles
            .iter()
            .map(|particle| particle.start_time)
            .collect::<Vec<_>>(),
        [1., 2., 4., 3.]
    );
    assert_eq!(scene.particles[0].placement, scene.particles[1].placement);
    assert_eq!(scene.particles[0].placement, scene.particles[2].placement);
    assert_eq!(scene.particles[3].placement.model[3], [5., -7., 11., 1.]);
}

#[test]
fn expanded_node_limit_is_shared_across_roots_and_sibling_reuse_is_valid() {
    let fixture = Fixture::new();
    let mut root = node();
    root["children"] = json!([{"name":"particles/leaf.json"}]);
    fixture.node("root", &root);
    fixture.node("leaf", &node());
    fixture.scene(json!(vec![json!({"particle":"particles/root.json"}); 32]));
    assert_eq!(fixture.load().unwrap().particles.len(), 64);
    fixture.scene(json!(vec![json!({"particle":"particles/root.json"}); 33]));
    assert!(
        matches!(fixture.load(),Err(ContentError::Invalid{reason,..}) if reason.contains("count exceeds 64"))
    );
}

#[test]
fn depth_limit_counts_edges_and_active_path_cycles_fail_atomically() {
    let fixture = Fixture::new();
    for index in 0..=8 {
        let mut value = node();
        if index < 8 {
            value["children"] = json!([{"name":format!("particles/level{}.json",index+1)}]);
        }
        fixture.node(&format!("level{index}"), &value);
    }
    fixture.scene(json!([{"particle":"particles/level0.json"}]));
    assert_eq!(fixture.load().unwrap().particles.len(), 9);
    let mut ninth = node();
    ninth["children"] = json!([{"name":"particles/level9.json"}]);
    fixture.node("level8", &ninth);
    assert!(
        matches!(fixture.load(),Err(ContentError::Invalid{reason,..}) if reason.contains("depth exceeds 8"))
    );
    let mut root = node();
    root["children"] = json!([{"name":"particles/leaf.json"},{"name":"particles/root.json"}]);
    fixture.node("root", &root);
    fixture.node("leaf", &node());
    fixture.scene(json!([{"particle":"particles/root.json"}]));
    assert!(
        matches!(fixture.load(),Err(ContentError::Invalid{reason,..}) if reason.contains("cycle")),
        "late child failure must never publish a partial scene"
    );
}

#[test]
fn static_child_selectors_and_admission_are_explicit() {
    let fixture = Fixture::new();
    fixture.node("leaf", &node());
    for child in [
        json!({}),
        json!({"particle":7}),
        json!({"name":"../outside.json"}),
        json!({"particle":"particles/leaf.json","name":"particles/root.json"}),
        json!({"name":"particles/missing.json"}),
        json!({"name":"particles/leaf.json","type":"eventcustom"}),
        json!({"name":"particles/leaf.json","probability":0.5}),
        json!({"name":"particles/leaf.json","setcontrolpoints":true}),
        json!({"name":"particles/leaf.json","controlpointstartindex":1}),
        json!({"name":"particles/leaf.json","unknown":1}),
    ] {
        let mut root = node();
        root["children"] = json!([child]);
        fixture.node("root", &root);
        assert!(fixture.load().is_err(), "child {root}");
    }
    let mut root = node();
    root["children"] = json!([]);
    fixture.node("root", &root);
    assert_eq!(
        fixture.load().unwrap().particles.len(),
        1,
        "empty children is a leaf"
    );
}

#[test]
fn static_layer_modifiers_apply_once_and_unsupported_fields_remain_explicit() {
    let fixture = Fixture::new();
    let mut root = node();
    root["children"] = json!([{"name":"particles/leaf.json"}]);
    fixture.node("root", &root);
    fixture.node("leaf", &node());
    let defaults = json!({"enabled":true,"alpha":1,"lifetime":1,"count":1,"rate":1,"speed":1,"size":1,"color":[1,1,1],"colorn":[1,1,1]});
    fixture.scene(json!([{"particle":"particles/root.json","instanceoverride":defaults}]));
    let scene = fixture.load().unwrap();
    assert_eq!(scene.particles.len(), 2);
    for particle in &scene.particles {
        assert_eq!(particle.alpha_multiplier, 1.);
        assert_eq!(particle.lifetime, [10.; 2]);
    }
    fixture.scene(json!([{"particle":"particles/root.json","instanceoverride":{"alpha":0.5,"lifetime":2,"count":2,"rate":0.43,"speed":0.5,"size":2,"colorn":[0,1,1]}}]));
    let scene = fixture.load().unwrap();
    assert_eq!(scene.particles.len(), 2);
    for particle in &scene.particles {
        assert_eq!(particle.alpha_multiplier, 0.5);
        assert_eq!(particle.lifetime, [20.; 2]);
        assert_eq!(particle.max_count, 16);
        assert_eq!((particle.rate, particle.playback_rate), (2., 0.43));
        assert_eq!(particle.speed, 0.5);
        assert_eq!(particle.size_multiplier, 2.);
        assert_eq!(particle.color_multiplier, [0., 1., 1.]);
    }
    fixture.scene(json!([{"particle":"particles/root.json","instanceoverride":{"enabled":false}}, {"image":"models/base.json"}]));
    let disabled = fixture.load().unwrap();
    assert!(disabled.particles.is_empty());
    assert_eq!(disabled.images.len(), 1);
    let mut modifiers = defaults.clone();
    modifiers["unknown"] = json!(1);
    fixture.scene(json!([{"particle":"particles/root.json","instanceoverride":modifiers}]));
    assert!(
        matches!(fixture.load(), Err(ContentError::Unsupported { feature, .. }) if feature == "particle instance modifier unknown")
    );
}

#[test]
fn box_alpha_and_leaf_rate_preserve_authored_data_and_limits() {
    let fixture = Fixture::new();
    let mut root = node();
    root["emitter"] = json!([{"name":"boxrandom","rate":10,"distancemin":[3,2,0],"distancemax":[1,4,0],"directions":[1,0.5,0]}]);
    root["initializer"] = json!([{"name":"alpharandom","min":0.2,"max":0.1,"exponent":2}]);
    fixture.node("root", &root);
    for (multiplier, rate) in [(0., 0.), (0.43, 4.3), (2., 20.)] {
        fixture.scene(json!([{"particle":"particles/root.json","instanceoverride":{"count":multiplier,"speed":0.5}}]));
        let scene = fixture.load().unwrap();
        let particle = &scene.particles[0];
        assert!((particle.rate - rate).abs() < 1e-5);
        assert_eq!(particle.max_count, 16);
        assert_eq!(
            particle.emitter_shape,
            ParticleEmitterShape::Box {
                distance_min: [3., 2., 0.],
                distance_max: [1., 4., 0.]
            }
        );
        assert_eq!(particle.alpha.unwrap().exponent, 2.);
    }
    for (component, key, value) in [
        ("emitter", "distancemin", json!([-1, 0, 0])),
        ("emitter", "sign", json!([1, 0, 0])),
        ("emitter", "delay", json!(1)),
        ("emitter", "controlpoint", json!(8)),
        ("initializer", "exponent", json!(0)),
        ("initializer", "min", json!(-0.1)),
        ("initializer", "max", json!(1.1)),
    ] {
        let mut bad = root.clone();
        bad[component][0][key] = value;
        fixture.node("root", &bad);
        assert!(fixture.load().is_err(), "invalid {component}.{key}");
    }
    fixture.node("root", &root);
    // Rate 10 x 10001 exceeds the shared 100000/s limit: unsupported, not invalid.
    fixture.scene(json!([{"particle":"particles/root.json","instanceoverride":{"rate":10001}}]));
    assert!(
        matches!(
            fixture.load(),
            Err(wlr_content::ContentError::Unsupported { .. })
        ),
        "effective rate cannot exceed PARTICLE_MAX_RATE"
    );
}

#[test]
fn cancellation_and_deadline_remain_bound_to_the_same_scene_preparation() {
    let fixture = Fixture::new();
    let mut root = node();
    root["children"] = json!([{"name":"particles/leaf.json"}]);
    fixture.node("root", &root);
    fixture.node("leaf", &node());
    let metadata = wlr_content::load_project(&fixture.0).unwrap();
    let checkpoints = AtomicUsize::new(0);
    let observe = || {
        checkpoints.fetch_add(1, Ordering::Relaxed);
        false
    };
    let options = wlr_content::SceneLoadOptions {
        shader_host: &shader_host::NoCompile,
        deadline: Instant::now() + Duration::from_secs(30),
        cancel: &observe,
    };
    assert_eq!(
        wlr_content::load_scene_with_options(&fixture.0, None, &metadata, &options)
            .unwrap()
            .particles
            .len(),
        2,
        "observe all preparation checkpoints on a successful compound load"
    );
    // Exercise every observed checkpoint instead of tying the child boundary to
    // an ordinal that changes when unrelated preparation work adds checks.
    let mut cancelled_in_child = false;
    for checkpoint in 1..=checkpoints.load(Ordering::Relaxed) {
        let calls = AtomicUsize::new(0);
        let cancel = || calls.fetch_add(1, Ordering::Relaxed) + 1 >= checkpoint;
        let cancelled = wlr_content::SceneLoadOptions {
            cancel: &cancel,
            ..options
        };
        let result = wlr_content::load_scene_with_options(&fixture.0, None, &metadata, &cancelled);
        match result {
            Err(ContentError::Invalid { asset, reason }) if reason.contains("cancelled") => {
                cancelled_in_child |= asset == "particles/leaf.json";
            }
            other => panic!("checkpoint {checkpoint} must cancel preparation, got {other:?}"),
        }
        assert_eq!(
            calls.load(Ordering::Relaxed),
            checkpoint,
            "preparation must stop at the first observed cancellation"
        );
    }
    assert!(
        cancelled_in_child,
        "cancellation checkpoint must run inside the child traversal"
    );
    let expired = wlr_content::SceneLoadOptions {
        deadline: Instant::now() - Duration::from_secs(1),
        cancel: &(|| false),
        ..options
    };
    assert!(
        matches!(wlr_content::load_scene_with_options(&fixture.0,None,&metadata,&expired),Err(ContentError::Invalid{reason,..}) if reason.contains("deadline"))
    );
    assert_eq!(
        fixture.load().unwrap().particles.len(),
        2,
        "a cancelled load must not persist traversal state"
    );
}
