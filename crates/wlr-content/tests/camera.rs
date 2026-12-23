//! Camera metadata admission through the public CPU scene loader.

#[path = "support/particle.rs"]
mod fixture;

use fixture::Fixture;
use serde_json::{Value, json};
use wlr_content::{
    CameraParallax, CameraZoom, ContentError, SceneScriptPlan, load_scene, resolve_project,
};

fn scene(fixture: &Fixture, settings: Value, objects: Value) {
    let mut general = json!({"orthogonalprojection":{"width":200,"height":100}});
    let Value::Object(settings) = settings else {
        panic!("test settings must be an object")
    };
    general.as_object_mut().unwrap().extend(settings);
    fixture.write(
        "scene.json",
        &serde_json::to_vec(&json!({"general":general,"objects":objects})).unwrap(),
    );
}

#[test]
fn nested_camera_parallax_script_is_rejected() {
    let fixture = Fixture::new();
    fixture.write(
        "project.json",
        br#"{"type":"scene","file":"scene.json","general":{"properties":{
            "enabled":{"type":"bool","value":true}
        }}}"#,
    );
    let settings = |outer| {
        json!({"cameraparallax":{"user":outer,"value":{
            "user":"enabled","value":false,"script":"export function update(v) { return v; }"
        }}})
    };
    scene(&fixture, settings("missing"), json!([]));
    let resolved = resolve_project(&fixture.0, &Default::default()).unwrap();
    assert!(matches!(
        load_scene(&fixture.0, None),
        Err(ContentError::Unsupported { feature, .. }) if feature == "script outside supported tint color"
    ));
    assert!(matches!(
        wlr_content::scene_reads_pointer(&resolved, None),
        Err(ContentError::Unsupported { feature, .. }) if feature == "script outside supported tint color"
    ));

    scene(
        &fixture,
        settings("enabled"),
        json!([{"image":"models/base.json"}]),
    );
    assert!(load_scene(&fixture.0, None).unwrap().parallax.is_some());
    assert!(wlr_content::scene_reads_pointer(&resolved, None).unwrap());
}

#[test]
fn nested_null_parallax_matches_script() {
    let fixture = Fixture::new();
    scene(
        &fixture,
        json!({"cameraparallax": true}),
        json!([{
            "image": "models/base.json",
            "alpha": {"script": "export function update(v) { return v; }", "value": 1.0},
            "parallaxDepth": {"user": "outer", "value": {"user": "inner", "value": null}},
        }]),
    );
    let resolved = resolve_project(&fixture.0, &Default::default()).unwrap();
    let plan = SceneScriptPlan::read(&resolved, None).unwrap().unwrap();
    let live = plan
        .load_live(
            &resolved,
            None,
            &plan.authored_outcome(),
            Default::default(),
            None,
        )
        .unwrap();
    let image_depth = live.scene.images[0].parallax_depth;
    assert!(live.scene.parallax.is_some());
    assert_eq!(image_depth, [0.0; 2]);
    assert_eq!(
        plan.setup(0).layers[0].parallax_depth,
        image_depth.map(f64::from)
    );
}

#[test]
fn camera_defaults_and_inactive_fields_do_not_change_existing_images() {
    let fixture = Fixture::new();
    scene(&fixture, json!({}), json!([{"image":"models/base.json"}]));
    let loaded = load_scene(&fixture.0, None).unwrap();
    assert_eq!(loaded.parallax, None);
    assert_eq!(loaded.images[0].parallax_depth, [0.; 2]);
    scene(
        &fixture,
        json!({"cameraparallax":true}),
        json!([
            {"image":"models/base.json"},
            {"image":"models/base.json","parallaxDepth":null}
        ]),
    );
    let loaded = load_scene(&fixture.0, None).unwrap();
    assert_eq!(
        loaded.parallax,
        Some(CameraParallax {
            amount: 1.,
            delay: 0.,
            mouse_influence: 1.
        })
    );
    assert!(
        loaded
            .images
            .iter()
            .all(|image| image.parallax_depth == [0.; 2])
    );
    scene(
        &fixture,
        json!({"cameraparallax":false,"cameraparallaxamount":"invalid","cameraparallaxdelay":{"script":"never execute"}}),
        json!([
            {"image":"models/base.json","parallaxDepth":{"script":"never execute"}}
        ]),
    );
    let loaded = load_scene(&fixture.0, None).unwrap();
    assert_eq!(loaded.parallax, None);
    assert_eq!(loaded.images[0].parallax_depth, [0.; 2]);
}

#[test]
fn camera_wrappers_resolve_once_for_image_and_static_text_depths() {
    let fixture = Fixture::new();
    fixture.write(
        "font.ttf",
        include_bytes!("../../../fixtures/fonts/dejavu-sans/DejaVuSans.ttf"),
    );
    fixture.write("project.json", &serde_json::to_vec(&json!({
        "type":"scene","file":"scene.json","general":{"properties":{
            "enabled":{"value":true},"amount":{"value":0.5},"rate":{"value":0.1},
            "influence":{"value":0.15},"image_depth":{"value":"1 0"},"text_depth":{"value":"0 10"}
        }}
    })).unwrap());
    scene(
        &fixture,
        json!({
            "cameraparallax":{"user":"enabled","value":false},
            "cameraparallaxamount":{"user":"amount","value":1},
            "cameraparallaxdelay":{"user":"rate","value":0},
            "cameraparallaxmouseinfluence":{"user":"influence","value":1}
        }),
        json!([
            {"image":"models/base.json","origin":"40 50 0","angles":"0 0 1.5707963","parallaxDepth":{"user":"image_depth","value":[0,0]}},
            {"text":"AБ","font":"font.ttf","pointsize":24,"parallaxDepth":{"user":"text_depth","value":[0,0]}}
        ]),
    );
    let loaded = load_scene(&fixture.0, None).unwrap();
    assert_eq!(
        loaded.parallax,
        Some(CameraParallax {
            amount: 0.5,
            delay: 0.1,
            mouse_influence: 0.15
        })
    );
    assert_eq!(loaded.images[0].parallax_depth, [1., 0.]);
    assert_eq!(loaded.images[1].parallax_depth, [0., 10.]);
    assert_eq!(
        loaded.images[0].origin,
        [40., 50., 0.],
        "camera metadata must not pretranslate the base origin"
    );
    assert!((loaded.images[0].angles[2] - std::f32::consts::FRAC_PI_2).abs() < 1e-6);
}

/// Parallax measures the layer's own origin, not the quad centre that its
/// alignment or text offset produces.
#[test]
fn pivot_is_the_authored_origin_of_aligned_images_and_text() {
    let fixture = Fixture::new();
    fixture.write(
        "font.ttf",
        include_bytes!("../../../fixtures/fonts/dejavu-sans/DejaVuSans.ttf"),
    );
    scene(
        &fixture,
        json!({"cameraparallax":true}),
        json!([
            {"image":"models/base.json","origin":"40 50 0","size":"20 10","alignment":"left","parallaxDepth":"1 1"},
            {"text":"AB","font":"font.ttf","pointsize":24,"origin":"60 30 0","horizontalalign":"left","parallaxDepth":"1 1"}
        ]),
    );
    let loaded = load_scene(&fixture.0, None).unwrap();
    for (image, pivot) in loaded.images.iter().zip([[40., 50.], [60., 30.]]) {
        assert_eq!(image.pivot, pivot);
        assert!(image.origin[0] > pivot[0] + 5., "the quad is to the right");
    }
}

/// Attached layers move with their topmost parent, whatever they author.
#[test]
fn attached_layers_take_depth_and_position_from_their_topmost_parent() {
    let fixture = Fixture::new();
    fixture.write(
        "font.ttf",
        include_bytes!("../../../fixtures/fonts/dejavu-sans/DejaVuSans.ttf"),
    );
    scene(
        &fixture,
        json!({"cameraparallax":true}),
        json!([
            {"id":1,"image":"models/base.json","origin":"40 50 0","size":"20 10","parallaxDepth":"0.5 2"},
            {"id":2,"parent":1,"image":"models/base.json","origin":"30 10 0","size":"4 4","parallaxDepth":"1 1"},
            {"id":3,"parent":2,"text":"AB","font":"font.ttf","pointsize":24,"origin":"5 5 0"}
        ]),
    );
    let loaded = load_scene(&fixture.0, None).unwrap();
    assert_eq!(loaded.images.len(), 3);
    for image in &loaded.images {
        assert_eq!(image.parallax_depth, [0.5, 2.]);
        assert_eq!(image.pivot, [40., 50.]);
    }
    assert_eq!(loaded.images[1].origin, [70., 60., 0.]);
}

#[test]
fn the_depth_of_an_object_that_is_not_drawn_is_not_read() {
    let fixture = Fixture::new();
    scene(
        &fixture,
        json!({"cameraparallax":true}),
        json!([
            {"image":"models/base.json","size":"4 4"},
            {"light":"point","origin":"0 0 0","color":"1 1 1","radius":10,"intensity":1,"parallaxDepth":"999 0"}
        ]),
    );
    assert_eq!(load_scene(&fixture.0, None).unwrap().images.len(), 1);
}

#[test]
fn active_camera_and_depth_scripts_types_and_budgets_refuse_precisely() {
    let fixture = Fixture::new();
    for (field, value) in [
        (
            "cameraparallax",
            json!({"script":"return true","value":true}),
        ),
        ("cameraparallaxamount", json!(-1)),
        ("cameraparallaxdelay", json!(64.01)),
        ("cameraparallaxmouseinfluence", json!(1e100)),
        (
            "cameraparallaxdelay",
            json!({"script":"return 1","value":1}),
        ),
    ] {
        let mut general = json!({"cameraparallax":true});
        general[field] = value;
        scene(&fixture, general, json!([{"image":"models/base.json"}]));
        assert!(load_scene(&fixture.0, None).is_err(), "{field}");
    }
    for depth in [
        json!([65, 0]),
        json!([-65, 0]),
        json!([0, 1e100]),
        json!(true),
        json!({"script":"return [1,0]","value":[1,0]}),
    ] {
        scene(
            &fixture,
            json!({"cameraparallax":true}),
            json!([{"image":"missing-before-depth-validation","parallaxDepth":depth}]),
        );
        assert!(
            matches!(load_scene(&fixture.0,None),
                Err(ContentError::Invalid{asset,..}|ContentError::Unsupported{asset,..}) if asset=="scene.json"
            ),
            "depth must refuse before model lookup: {depth}"
        );
    }
    scene(
        &fixture,
        json!({"cameraparallax":true}),
        json!([{
            "text":"A","font":"missing-before-depth-validation.ttf",
            "parallaxDepth":{"script":"return [1,0]","value":[1,0]}
        }]),
    );
    assert!(
        matches!(load_scene(&fixture.0,None),Err(ContentError::Unsupported{asset,feature})
        if asset=="scene.json" && feature=="vector script outside supported tint color")
    );
    scene(
        &fixture,
        json!({"cameraparallax":true,"camerashake":true}),
        json!([{"image":"models/base.json"}]),
    );
    let loaded = load_scene(&fixture.0, None).unwrap();
    assert_eq!(
        loaded.shake,
        Some(wlr_content::CameraShake {
            amplitude: 0.,
            roughness: 0.,
            speed: 0.
        })
    );
}

#[test]
fn camera_shake_public_loader_preserves_origins_and_validates_active_settings() {
    let fixture = Fixture::new();
    for settings in [
        json!({"camerashake":false,"camerashakeamplitude":{"script":"unused"}}),
        json!({"camerashake":true,"camerashakeamplitude":0.,"camerashakeroughness":1.,"camerashakespeed":64.}),
        json!({"camerashake":{"value":true},"camerashakeamplitude":{"value":0.5},"camerashakeroughness":0.1,"camerashakespeed":1.}),
    ] {
        scene(
            &fixture,
            settings.clone(),
            json!([{"image":"models/base.json","origin":"40 50 0"}]),
        );
        let loaded = load_scene(&fixture.0, None).unwrap();
        assert_eq!(loaded.images[0].origin, [40., 50., 0.]);
        if settings["camerashake"] == false {
            assert_eq!(loaded.shake, None);
        } else {
            assert!(loaded.shake.is_some());
        }
    }
    for (field, value) in [
        ("camerashakeamplitude", json!(-0.1)),
        ("camerashakeroughness", json!(1.01)),
        ("camerashakespeed", json!(64.01)),
        ("camerashakeamplitude", json!({"value":0.5,"script":"x"})),
        ("camerashake", json!({"value":true,"script":"x"})),
    ] {
        let mut settings = json!({"camerashake":true});
        settings[field] = value;
        scene(
            &fixture,
            settings,
            json!([{"image":"missing-after-shake-validation"}]),
        );
        assert!(
            matches!(load_scene(&fixture.0,None),Err(ContentError::Invalid{asset,..}|ContentError::Unsupported{asset,..}) if asset=="scene.json"),
            "{field}"
        );
    }
}

#[test]
fn particle_layer_depth_is_retained_for_templates_but_child_metadata_stays_strict() {
    let fixture = Fixture::new();
    for depth in [None, Some(json!(null)), Some(json!([0, 0]))] {
        let mut object = json!({"particle":"particles/root.json"});
        if let Some(depth) = depth {
            object["parallaxDepth"] = depth;
        }
        scene(&fixture, json!({"cameraparallax":true}), json!([object]));
        assert_eq!(load_scene(&fixture.0, None).unwrap().particles.len(), 1);
    }
    let mut layered = fixture::node();
    layered["children"] = json!([{"name":"particles/leaf.json"}]);
    fixture.node("root", &layered);
    fixture.node("leaf", &fixture::node());
    scene(
        &fixture,
        json!({"cameraparallax":true}),
        json!([{"particle":"particles/root.json","parallaxDepth":{"value":[0.5,-0.25]}}]),
    );
    let loaded = load_scene(&fixture.0, None).unwrap();
    assert_eq!(loaded.particles.len(), 2);
    assert!(
        loaded
            .particles
            .iter()
            .all(|system| system.placement.parallax_depth == [0.5, -0.25])
    );
    let mut finite = fixture::node();
    finite["starttime"] = json!(0);
    finite["emitter"][0]["rate"] = json!(0);
    finite["emitter"][0]["instantaneous"] = json!(1);
    fixture.node("leaf", &finite);
    layered["children"] = json!([{"name":"particles/leaf.json","type":"eventdeath"}]);
    fixture.node("root", &layered);
    let loaded = load_scene(&fixture.0, None).unwrap();
    assert_eq!(
        loaded.particles[0].event_children[0].systems[0]
            .placement
            .parallax_depth,
        [0.5, -0.25]
    );
    for depth in [
        json!([65, 0]),
        json!({"value":[1,0],"script":"return [1,0];"}),
    ] {
        scene(
            &fixture,
            json!({"cameraparallax":true}),
            json!([{"particle":"particles/missing.json","parallaxDepth":depth}]),
        );
        let error = load_scene(&fixture.0, None).unwrap_err();
        assert!(
            matches!(&error,ContentError::Invalid{reason,..} if reason=="camera parallax depth outside -64..64")
                || matches!(error,ContentError::Unsupported{feature,..} if feature=="vector script outside supported tint color")
        );
    }
    // A child system has no depth of its own: the field is unknown there.
    let mut root = fixture::node();
    root["children"] = json!([{"name":"particles/missing.json","parallaxDepth":[0,1]}]);
    scene(
        &fixture,
        json!({"cameraparallax":true}),
        json!([{"particle":"particles/root.json"}]),
    );
    fixture.node("root", &root);
    assert!(
        matches!(load_scene(&fixture.0,None),Err(ContentError::Unsupported{feature,..})if feature=="particle child field parallaxDepth")
    );
    fixture.node("root", &fixture::node());
    scene(
        &fixture,
        json!({"cameraparallax":false}),
        json!([{"particle":"particles/root.json","parallaxDepth":{"script":"ignored while inactive"}}]),
    );
    assert_eq!(load_scene(&fixture.0, None).unwrap().particles.len(), 1);
}

fn zoom_scene(fixture: &Fixture, zoom: Value) -> Result<wlr_content::Scene, ContentError> {
    scene(
        fixture,
        json!({ "zoom": zoom }),
        json!([{"image":"models/base.json"}]),
    );
    load_scene(&fixture.0, None)
}

#[test]
fn camera_zoom_is_read() {
    let fixture = Fixture::new();
    let loaded = zoom_scene(&fixture, json!(1.02)).unwrap();
    assert_eq!(loaded.camera_zoom, CameraZoom::new(1.02).unwrap());
    assert_eq!(loaded.camera_zoom.get(), 1.02);

    fixture.write(
        "project.json",
        br#"{"type":"scene","file":"scene.json","general":{"properties":{
            "zoom":{"type":"slider","value":1.5,"min":1,"max":4}
        }}}"#,
    );
    let loaded = zoom_scene(&fixture, json!({"user":"zoom","value":1.0})).unwrap();
    assert_eq!(loaded.camera_zoom.get(), 1.5);
    let error = zoom_scene(&fixture, json!(16.5)).unwrap_err();
    assert!(
        matches!(&error, ContentError::Invalid { reason, .. } if reason == "camera zoom above 16"),
        "{error:?}"
    );
}

#[test]
fn camera_zoom_absent_is_one() {
    let fixture = Fixture::new();
    scene(&fixture, json!({}), json!([{"image":"models/base.json"}]));
    let loaded = load_scene(&fixture.0, None).unwrap();
    assert_eq!(loaded.camera_zoom, CameraZoom::ONE);
    assert_eq!(loaded.camera_zoom.get(), 1.0);
}

#[test]
fn camera_zoom_below_one_is_refused() {
    let fixture = Fixture::new();
    let error = zoom_scene(&fixture, json!(0.5)).unwrap_err();
    assert!(
        matches!(&error, ContentError::Unsupported { feature, .. } if feature == "camera zoom below 1"),
        "{error:?}"
    );
    assert_eq!(CameraZoom::new(0.99), None);
    assert_eq!(CameraZoom::new(f32::NAN), None);
    assert_eq!(CameraZoom::new(f32::INFINITY), None);
}

#[test]
fn animated_camera_zoom_is_refused() {
    let fixture = Fixture::new();
    let keys = json!({"c0":[{"frame":0,"value":1.0},{"frame":30,"value":2.0}],
        "options":{"fps":30,"length":30,"mode":"loop"}});
    let error = zoom_scene(&fixture, json!({"animation":keys,"value":1.05})).unwrap_err();
    assert!(
        matches!(&error, ContentError::Unsupported { feature, .. } if feature == "animated camera zoom"),
        "{error:?}"
    );
    // A null animation slot is a plain value.
    let loaded = zoom_scene(&fixture, json!({"animation":null,"value":1.05})).unwrap();
    assert_eq!(loaded.camera_zoom.get(), 1.05);
}
