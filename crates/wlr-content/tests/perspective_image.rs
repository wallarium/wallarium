//! Planar `perspective` image and text layers through the public CPU scene loader
//! (decision `scene/perspective-planar-as-ortho`). Planar placement matches the
//! orthographic projection and retains the camera choice for shake.

#[path = "support/particle.rs"]
mod fixture;

use fixture::Fixture;
use serde_json::{Value, json};
use wlr_content::{ContentError, Scene, SceneImage, load_scene};

fn scene(fixture: &Fixture, settings: Value, objects: Value) {
    let mut general = json!({"orthogonalprojection":{"width":200,"height":100}});
    let Value::Object(settings) = settings else {
        panic!("test settings must be an object")
    };
    general
        .as_object_mut()
        .expect("general is an object")
        .extend(settings);
    fixture.write(
        "scene.json",
        &serde_json::to_vec(&json!({"general":general,"objects":objects}))
            .expect("scene serializes"),
    );
}

fn load(fixture: &Fixture, settings: Value, objects: Value) -> Result<Scene, ContentError> {
    scene(fixture, settings, objects);
    load_scene(&fixture.0, None)
}

fn refusal(result: Result<Scene, ContentError>) -> String {
    match result {
        Err(ContentError::Unsupported { feature, .. }) => feature,
        other => panic!("expected an unsupported refusal, got {other:?}"),
    }
}

/// The renderer builds the layer's model/view/projection only from these
/// prepared fields; equal fields mean an equal matrix and quad.
fn assert_same_image(ortho: &SceneImage, perspective: &SceneImage) {
    assert_eq!(ortho.origin, perspective.origin);
    assert_eq!(ortho.size, perspective.size);
    assert_eq!(ortho.scale, perspective.scale);
    assert_eq!(ortho.angles, perspective.angles);
    assert_eq!(ortho.parallax_depth, perspective.parallax_depth);
    assert_eq!(ortho.color, perspective.color);
    assert_eq!(
        format!("{:?}", ortho.blend_mode),
        format!("{:?}", perspective.blend_mode)
    );
    assert_eq!(
        format!("{:?}", ortho.source),
        format!("{:?}", perspective.source)
    );
    assert_eq!(ortho.effects.len(), perspective.effects.len());
    assert!(ortho.puppet.is_none() && perspective.puppet.is_none());
}

#[test]
fn planar_perspective_image_prepares_the_orthographic_layer() {
    let fixture = Fixture::new();
    let layer = json!({
        "image":"models/base.json",
        "origin":"40 30 0",
        "size":"64 32",
        "scale":"2 0.5 1",
        "angles":"0 0 0.5",
        "alignment":"topleft",
        "parallaxDepth":"1 0.5",
        "color":"0.5 0.25 1",
        "alpha":0.75
    });
    let mut perspective = layer.clone();
    perspective["perspective"] = json!(true);
    // Camera parallax on: the per-layer shift is a z = 0 translation, the same
    // for both cameras on that plane.
    let parallax = json!({"cameraparallax":true,"cameraparallaxamount":0.5});
    let ortho = load(&fixture, parallax.clone(), json!([layer])).expect("orthographic layer");
    let flat = load(&fixture, parallax, json!([perspective])).expect("planar perspective layer");
    assert_eq!(ortho.parallax, flat.parallax);
    assert_eq!((ortho.width, ortho.height), (flat.width, flat.height));
    assert_eq!(flat.images.len(), 1);
    assert_same_image(&ortho.images[0], &flat.images[0]);

    // Default origin (scene centre, z = 0) and an explicit `false` are planar too.
    let centred =
        load(&fixture, json!({}), json!([{"image":"models/base.json"}])).expect("default layer");
    for flag in [json!(true), json!(false)] {
        let loaded = load(
            &fixture,
            json!({}),
            json!([{"image":"models/base.json","perspective":flag}]),
        )
        .expect("planar default layer");
        assert_same_image(&centred.images[0], &loaded.images[0]);
    }
}

#[test]
fn perspective_image_out_of_the_plane_refuses() {
    let fixture = Fixture::new();
    for (object, feature) in [
        (
            json!({"image":"models/base.json","perspective":true,"origin":"40 30 5"}),
            "perspective image with depth",
        ),
        (
            json!({"image":"models/base.json","perspective":true,"origin":"40 30 -0.5"}),
            "perspective image with depth",
        ),
        (
            json!({"image":"models/base.json","perspective":true,"angles":"0.1 0 0"}),
            "perspective image with 3D rotation",
        ),
        (
            json!({"image":"models/base.json","perspective":true,"angles":"0 0.1 0"}),
            "perspective image with 3D rotation",
        ),
    ] {
        assert_eq!(
            refusal(load(&fixture, json!({}), json!([object.clone()]))),
            feature,
            "{object}"
        );
    }
}

#[test]
fn perspective_image_inherits_parent_depth() {
    let fixture = Fixture::new();
    // The orthographic parent ignores its own depth; the perspective child at
    // local z = 0 lies at world z = 7 and leaves the plane.
    let loaded = load(
        &fixture,
        json!({}),
        json!([
            {"id":1,"image":"models/base.json","origin":"100 50 7"},
            {"id":2,"parent":1,"image":"models/base.json","perspective":true}
        ]),
    );
    assert_eq!(refusal(loaded), "perspective image with depth");
    let loaded = load(
        &fixture,
        json!({}),
        json!([
            {"id":1,"image":"models/base.json","origin":"100 50 0","angles":"0.2 0 0"},
            {"id":2,"parent":1,"image":"models/base.json","perspective":true}
        ]),
    );
    // The orthographic parent refuses first on its own 3D rotation.
    assert_eq!(refusal(loaded), "3D image rotation");
}

#[test]
fn camera_shake_preserves_the_camera_choice_for_images_and_text() {
    let fixture = Fixture::new();
    fixture.write(
        "font.ttf",
        include_bytes!("../../../fixtures/fonts/dejavu-sans/DejaVuSans.ttf"),
    );
    let loaded = load(
        &fixture,
        json!({"camerashake":true,"camerashakeamplitude":8,"camerashakespeed":1}),
        json!([
            {"image":"models/base.json","perspective":true},
            {"image":"models/base.json"},
            {"text":"A","font":"font.ttf","pointsize":24,"perspective":true},
            {"text":"A","font":"font.ttf","pointsize":24}
        ]),
    )
    .expect("planar images and text load with camera shake enabled");
    assert!(loaded.shake.is_some());
    let perspective: Vec<_> = loaded
        .images
        .iter()
        .map(|image| image.perspective)
        .collect();
    assert_eq!(perspective, [true, false, true, false]);
}

#[test]
fn lit_perspective_image_refuses() {
    let fixture = Fixture::new();
    // A lit perspective shader is compiled with SCENE_ORTHO 0 upstream.
    fixture.write("models/lit.json", br#"{"material":"materials/lit.json"}"#);
    fixture.write(
        "materials/lit.json",
        br#"{"passes":[{"shader":"genericimage2","combos":{"LIGHTING":1},"textures":["original"]}]}"#,
    );
    assert_eq!(
        refusal(load(
            &fixture,
            json!({}),
            json!([{"image":"models/lit.json","perspective":true}])
        )),
        "lit perspective image"
    );
}
