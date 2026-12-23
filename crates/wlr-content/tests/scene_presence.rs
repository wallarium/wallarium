//! The static analyses of a scene (pointer, sound spectrum) read the objects the loader reads.

#[path = "support/particle.rs"]
mod fixture;

use std::path::Path;

use fixture::Fixture;
use serde_json::{Value, json};
use wlr_content::{audio_reactivity, load_scene, resolve_project, scene_reads_pointer};

const POINTER_SHADER: &[u8] = b"uniform vec2 g_PointerPosition;\nvoid main() {}\n";
const AUDIO_SHADER: &[u8] = b"uniform float g_AudioSpectrum16Left[16];\nvoid main() {}\n";

/// A scene of `objects` with the property `off` (false), and one image model and one effect of
/// each kind: `pointer` and `audio` by their shaders.
fn scene(objects: Value) -> Fixture {
    let fixture = Fixture::new();
    fixture.write(
        "project.json",
        br#"{"type":"scene","file":"scene.json","general":{"properties":{
            "off":{"type":"bool","value":false}}}}"#,
    );
    std::fs::create_dir_all(fixture.0.join("effects")).unwrap();
    for (name, shader) in [("pointer", POINTER_SHADER), ("audio", AUDIO_SHADER)] {
        fixture.write(
            &format!("models/{name}.json"),
            format!(r#"{{"material":"materials/{name}.json"}}"#).as_bytes(),
        );
        fixture.write(
            &format!("materials/{name}.json"),
            format!(r#"{{"passes":[{{"shader":"{name}"}}]}}"#).as_bytes(),
        );
        fixture.write(
            &format!("effects/{name}.json"),
            format!(r#"{{"passes":[{{"material":"materials/{name}.json"}}]}}"#).as_bytes(),
        );
        fixture.write(&format!("shaders/{name}.frag"), shader);
    }
    // A composition layer without `copybackground` draws its descendants: a group.
    fixture.write(
        "models/group.json",
        br#"{"material":"materials/group.json","passthrough":true}"#,
    );
    fixture.write(
        "materials/group.json",
        br#"{"passes":[{"shader":"genericimage2","textures":["_rt_FullFrameBuffer"]}]}"#,
    );
    fixture.scene(objects);
    fixture
}

/// (reads the pointer, reads the spectrum)
fn reads(root: &Path) -> (bool, bool) {
    let resolved = resolve_project(root, &Default::default()).unwrap();
    (
        scene_reads_pointer(&resolved, None).unwrap(),
        audio_reactivity(&resolved, None).unwrap().is_reactive(),
    )
}

#[test]
fn a_property_hidden_layer_with_a_missing_model_is_not_read() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/scenes/layered-anchors");
    assert!(load_scene(&root, None).is_ok());
    assert_eq!(reads(&root), (false, false));
}

#[test]
fn an_object_counts_only_while_it_is_shown() {
    let base = json!({"image": "models/base.json"});
    let hidden = json!({"user": "off", "value": true});
    for kind in ["pointer", "audio"] {
        let expected = (kind == "pointer", kind == "audio");
        let model = format!("models/{kind}.json");
        let effect = format!("effects/{kind}.json");
        let shown = [
            json!([base, {"image": model}]),
            json!([{"image": "models/base.json", "effects": [{"file": effect}]}]),
            json!([base, {"id": 1, "image": "models/group.json"},
                   {"id": 2, "parent": 1, "image": model}]),
        ];
        for objects in shown {
            assert_eq!(reads(&scene(objects.clone()).0), expected, "{objects}");
        }
        let absent = [
            json!([base, {"image": model, "visible": hidden}]),
            json!([base, {"image": model, "visible": false}]),
            // Hidden with an ancestor.
            json!([base, {"id": 1, "image": "models/base.json", "visible": hidden},
                   {"id": 2, "parent": 1, "image": model}]),
            // Hidden with its composition group.
            json!([base, {"id": 1, "image": "models/group.json", "visible": hidden},
                   {"id": 2, "parent": 1, "image": model}]),
            json!([{"image": "models/base.json", "effects": [{"file": effect, "visible": hidden}]}]),
        ];
        for objects in absent {
            assert_eq!(
                reads(&scene(objects.clone()).0),
                (false, false),
                "{objects}"
            );
        }
    }
}

#[test]
fn a_hidden_layer_counts_when_a_shown_one_samples_it() {
    let fixture = scene(json!([
        {"id": 7, "image": "models/pointer.json", "visible": false},
        {"image": "models/base.json", "effects": [{"file": "effects/plain.json",
            "passes": [{"textures": [null, "_rt_imageLayerComposite_7_a"]}]}]},
    ]));
    fixture.write(
        "effects/plain.json",
        br#"{"passes":[{"material":"materials/base.json"}]}"#,
    );
    assert_eq!(reads(&fixture.0), (true, false));
}

/// What a script shows later is not known before it runs.
#[test]
fn a_hidden_object_of_a_scripted_scene_counts_unless_it_cannot_be_read() {
    let scripted = json!({"image": "models/base.json", "alpha": {
        "script": "export function update(v) { return v; }", "value": 1.0}});
    let hidden = |image: &str| json!({"image": image, "visible": false});
    let read = scene(json!([scripted, hidden("models/pointer.json")]));
    assert_eq!(reads(&read.0), (true, false));
    let missing = scene(json!([scripted, hidden("models/missing.json")]));
    assert_eq!(reads(&missing.0), (false, false));
}

/// The same for an effect: a script can switch it on.
#[test]
fn a_hidden_effect_of_a_scripted_scene_counts_unless_it_cannot_be_read() {
    let with_effect = |file: &str| {
        json!([{"image": "models/base.json",
            "alpha": {"script": "export function update(v) { return v; }", "value": 1.0},
            "effects": [{"file": file, "visible": false}]}])
    };
    for (file, expected) in [
        ("effects/pointer.json", (true, false)),
        ("effects/audio.json", (false, true)),
        ("effects/missing.json", (false, false)),
    ] {
        assert_eq!(reads(&scene(with_effect(file)).0), expected, "{file}");
    }
}

#[test]
fn a_shown_object_that_cannot_be_read_is_an_error() {
    let fixture = scene(json!([{"image": "models/base.json"}, {"image": "models/missing.json"}]));
    let resolved = resolve_project(&fixture.0, &Default::default()).unwrap();
    assert!(scene_reads_pointer(&resolved, None).is_err());
    assert!(audio_reactivity(&resolved, None).is_err());
}
