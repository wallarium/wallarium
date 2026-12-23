use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
};

use serde_json::{Value, json};
use wlr_script_protocol::{
    Binding, CreatedLayer, EffectChange, LayerChanges, LayerKind, LayerOutcome, SceneOutcome,
    ScriptValue, SoundPlayState, SoundState,
};

use super::{ConstantTarget, SceneScriptPlan};
use crate::{ContentError, ResolvedProject};

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct Fixture(PathBuf);
impl Fixture {
    fn new(objects: Value) -> Self {
        let root = std::env::temp_dir().join(format!(
            "wlr-scene-script-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(root.join("models/workshop/42")).unwrap();
        std::fs::write(
            root.join("project.json"),
            br#"{"type":"scene","file":"scene.json","general":{"properties":{"show":{"type":"bool","value":true},"speed":{"type":"slider","value":3}}}}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("scene.json"),
            serde_json::to_vec(&json!({
                "general": {"orthogonalprojection": {"width": 320, "height": 180}},
                "objects": objects
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            root.join("models/workshop/42/bar.json"),
            br#"{"material":"m.json"}"#,
        )
        .unwrap();
        std::fs::write(root.join("models/plain.json"), br#"{"material":"m.json"}"#).unwrap();
        Self(root)
    }
    fn resolved(&self) -> ResolvedProject {
        crate::resolve_project(&self.0, &BTreeMap::new()).unwrap()
    }
    fn plan(&self) -> Result<Option<SceneScriptPlan>, ContentError> {
        SceneScriptPlan::read(&self.resolved(), None)
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn exists(plan: &SceneScriptPlan) -> impl Fn(&str) -> bool + '_ {
    let _ = plan;
    |asset: &str| asset == "models/workshop/42/bar.json" || asset == "models/plain.json"
}

fn unchanged(plan: &SceneScriptPlan) -> SceneOutcome {
    plan.authored_outcome()
}

const IDENTITY: &str = "export function update(v){return v}";

#[test]
fn no_scripts_or_only_tint_colour_needs_no_scene_runtime() {
    let fixture = Fixture::new(json!([{"image":"models/plain.json","origin":"1 2 3"}]));
    assert!(fixture.plan().unwrap().is_none());
    let tint = json!([{"image":"models/plain.json","effects":[{"file":"effects/tint/effect.json",
        "passes":[{"constantshadervalues":{"color":{"value":"1 0 0","script":IDENTITY}}}]}]}]);
    assert!(Fixture::new(tint).plan().unwrap().is_none());
}

#[test]
fn reads_layer_bound_and_detached_programs_with_resolved_values() {
    let fixture = Fixture::new(json!([
        {"name":"bg","image":"models/plain.json","origin":"10 20 0",
         "visible":{"user":"show","value":false,"script":IDENTITY,
                    "scriptproperties":{"rate":{"user":"speed","value":1},"label":"x"}}},
        {"name":"clock","text":{"value":"12:00","script":IDENTITY},"origin":[1,2,3]},
        {"sound":["a.mp3"],"volume":{"value":0.5,"script":IDENTITY}},
        {"image":"models/plain.json","effects":[{"file":"effects/x/effect.json",
            "passes":[{"constantshadervalues":{"color":{"value":"0.1 0.2 0.3","script":IDENTITY}}}]}]}
    ]));
    let plan = fixture.plan().unwrap().expect("programs");
    let setup = plan.setup(1234);
    assert_eq!(setup.epoch_millis, 1234);
    assert_eq!(setup.canvas, [320.0, 180.0]);
    assert_eq!(setup.layers.len(), 4);
    assert_eq!(setup.layers[0].name, "bg");
    assert!(
        setup.layers[0].visible,
        "user binding wins over authored value"
    );
    assert_eq!(setup.layers[1].kind, LayerKind::Text);
    assert_eq!(setup.layers[1].origin, [1.0, 2.0, 3.0]);
    let programs = &setup.programs;
    assert_eq!(programs.len(), 4);
    assert_eq!(programs[0].binding, Binding::Visible);
    assert_eq!(programs[0].value, ScriptValue::Bool(true));
    assert_eq!(programs[0].properties["rate"], json!(3));
    assert_eq!(programs[0].properties["label"], json!("x"));
    assert_eq!(programs[1].binding, Binding::Text);
    assert_eq!(programs[1].value, ScriptValue::Text("12:00".into()));
    // A sound object's volume is shared with thisLayer.volume (decision `audio/isoundlayer-api`).
    assert_eq!(programs[2].binding, Binding::Volume);
    assert_eq!(programs[2].value, ScriptValue::Number(0.5));
    assert_eq!(programs[2].property, "objects/2/volume");
    assert_eq!(programs[3].value, ScriptValue::Vec3([0.1, 0.2, 0.3]));
    assert_eq!(
        programs[3].property,
        "objects/3/effects/0/passes/0/constantshadervalues/color"
    );
    assert_eq!(setup.user_properties["speed"], json!(3));
}

#[test]
fn nested_user_binding_falls_back_to_the_inner_value() {
    let fixture = Fixture::new(json!([
        {"image":"models/plain.json","visible":{"value":true,"script":IDENTITY,
            "scriptproperties":{
                "isMovable":{"user":"missing_outer","value":{"user":"missing_inner","value":true}},
                "rate":{"user":"missing_outer","value":{"user":"speed","value":1}},
                "outerWins":{"user":"show","value":{"user":"missing_inner","value":false}},
                "condition":{"user":"missing_outer","value":{
                    "user":{"name":"speed","condition":"0"},"value":true
                }}
            }
        }}
    ]));
    let setup = fixture.plan().unwrap().unwrap().setup(0);
    let properties = &setup.programs[0].properties;
    assert_eq!(properties["isMovable"], json!(true));
    assert_eq!(properties["rate"], json!(3));
    assert_eq!(properties["outerWins"], json!(true));
    assert_eq!(properties["condition"], json!(false));
}

#[test]
fn script_property_bindings_beyond_the_depth_limit_are_omitted() {
    let at_limit = (0..8).fold(
        json!(true),
        |value, _| json!({"user":"missing","value":value}),
    );
    let over_limit = json!({"user":"missing","value":at_limit});
    let fixture = Fixture::new(json!([
        {"image":"models/plain.json","visible":{"value":true,"script":IDENTITY,
            "scriptproperties":{"atLimit":at_limit,"overLimit":over_limit}}}
    ]));
    let setup = fixture.plan().unwrap().unwrap().setup(0);
    let properties = &setup.programs[0].properties;
    assert!(!properties.contains_key("overLimit"));
    assert_eq!(properties["atLimit"], json!(true));
}

#[test]
fn layers_without_parallax_depth_start_at_zero_like_the_renderer() {
    let fixture = Fixture::new(json!([
        {"image":"models/plain.json","visible":{"value":true,"script":IDENTITY}},
        {"image":"models/plain.json","parallaxDepth":null},
        {"image":"models/plain.json","parallaxDepth":"0.5 2"}
    ]));
    let setup = fixture.plan().unwrap().unwrap().setup(0);
    assert_eq!(setup.layers[0].parallax_depth, [0.0, 0.0]);
    assert_eq!(setup.layers[1].parallax_depth, [0.0, 0.0]);
    assert_eq!(setup.layers[2].parallax_depth, [0.5, 2.0]);
}

#[test]
fn property_animation_payloads_do_not_create_scene_programs() {
    let fixture = Fixture::new(json!([
        {"image":"models/plain.json",
         "alpha":{"value":1,"animation":{"c0":[],"bogus":{"value":1,"script":IDENTITY}}},
         "settings":{"animation":{"value":0,"script":IDENTITY}}}
    ]));
    let plan = fixture.plan().unwrap().expect("programs");
    let setup = plan.setup(0);
    assert_eq!(setup.programs.len(), 1);
    assert_eq!(setup.programs[0].property, "objects/0/settings/animation");
}

#[test]
fn object_level_layer_script_is_an_explicit_refusal() {
    let fixture = Fixture::new(json!([{"image":"models/plain.json","script":IDENTITY}]));
    let error = fixture.plan().unwrap_err();
    assert!(
        error.to_string().contains("object-level SceneScript"),
        "{error}"
    );
}

#[test]
fn apply_removes_scripts_and_writes_results_without_touching_unchanged_values() {
    let fixture = Fixture::new(json!([
        {"image":"models/plain.json","visible":{"value":true,"script":IDENTITY},"origin":"1 2 3"},
        {"sound":["a.mp3"],"volume":{"user":"speed","value":0.5,"script":IDENTITY}}
    ]));
    let plan = fixture.plan().unwrap().unwrap();
    let mut outcome = unchanged(&plan);
    outcome.layers[0].changes.origin = Some([4.0, 5.5, 0.0]);
    outcome.layers[0].changes.color = Some([2.0, -1.0, 0.5]);
    let data = plan.apply(&outcome, exists(&plan)).unwrap();
    let objects = data["objects"].as_array().unwrap();
    assert_eq!(objects[0]["visible"], json!({"value":true}));
    assert_eq!(objects[0]["origin"], json!("4 5.5 0"));
    assert_eq!(
        objects[0]["color"],
        json!("1 0 0.5"),
        "colour clamped to 0..1"
    );
    // Script sound state reaches playback as commands, not the scene JSON
    // (decision `audio/isoundlayer-api`): the authored binding stays, only its script goes.
    assert_eq!(objects[1]["volume"], json!({"user":"speed","value":0.5}));
    assert!(!serde_json::to_string(&data).unwrap().contains("script"));
}

#[test]
fn pointsize_scripts_bind_only_to_text_layers() {
    let fixture = Fixture::new(json!([
        {"text":"12:00","font":"font.ttf","pointsize":{"value":16,"script":IDENTITY}},
        {"image":"models/plain.json","pointsize":{"value":20,"script":IDENTITY}}
    ]));
    let plan = fixture.plan().unwrap().unwrap();
    let setup = plan.setup(0);
    let [text, image] = setup.programs.as_slice() else {
        panic!("expected one pointsize program per layer");
    };
    assert_eq!(text.binding, Binding::Pointsize);
    assert_eq!(text.value, ScriptValue::Number(16.0));
    assert_eq!(image.binding, Binding::Detached);
    assert_eq!(image.value, ScriptValue::Number(20.0));
}

#[test]
fn apply_writes_pointsize_over_the_authored_value_and_user_binding() {
    let fixture = Fixture::new(json!([
        {"text":"Title","pointsize":{"user":"speed","value":16,"script":IDENTITY,
                                     "scriptproperties":{"rate":2}}},
        {"text":"Artist"},
        {"image":"models/plain.json","pointsize":16}
    ]));
    let plan = fixture.plan().unwrap().unwrap();
    let setup = plan.setup(0);
    assert_eq!(setup.layers[0].pointsize, Some(3.0));
    assert_eq!(setup.layers[1].pointsize, Some(32.0));
    assert_eq!(setup.layers[2].pointsize, None);

    let mut outcome = unchanged(&plan);
    outcome.layers[0].changes.pointsize = Some(20.0);
    outcome.layers[1].changes.pointsize = Some(25.0);
    let data = plan.apply(&outcome, exists(&plan)).unwrap();
    assert_eq!(data["objects"][0]["pointsize"], json!({"value":20.0}));
    assert_eq!(data["objects"][1]["pointsize"], json!(25.0));
}

#[test]
fn created_layers_resolve_workshop_models_and_follow_the_final_order() {
    let fixture = Fixture::new(json!([
        {"id":7,"image":"models/plain.json","visible":{"value":true,"script":IDENTITY}},
        {"id":9,"image":"models/plain.json"}
    ]));
    let plan = fixture.plan().unwrap().unwrap();
    let mut outcome = unchanged(&plan);
    let created = |asset: &str, workshop: Option<&str>| LayerOutcome {
        created: Some(CreatedLayer {
            asset: asset.into(),
            workshop: workshop.map(Into::into),
            template: None,
        }),
        destroyed: false,
        changes: LayerChanges {
            scale: Some([6.0, 0.0, 6.0]),
            alignment: Some("bottom".into()),
            ..Default::default()
        },
    };
    outcome.layers.push(created("models/bar.json", Some("42")));
    outcome
        .layers
        .push(created("models/plain.json", Some("42")));
    let mut destroyed = created("models/bar.json", Some("42"));
    destroyed.destroyed = true;
    outcome.layers.push(destroyed);
    outcome.order = vec![0, 2, 3, 1];
    let data = plan.apply(&outcome, exists(&plan)).unwrap();
    let objects = data["objects"].as_array().unwrap();
    assert_eq!(objects.len(), 4);
    assert_eq!(objects[0]["id"], json!(7));
    assert_eq!(objects[1]["image"], json!("models/workshop/42/bar.json"));
    assert_eq!(objects[1]["id"], json!(10));
    assert_eq!(objects[1]["scale"], json!("6 0 6"));
    assert_eq!(objects[1]["alignment"], json!("bottom"));
    assert_eq!(objects[1]["origin"], json!("160 90 0"));
    assert_eq!(
        objects[2]["image"],
        json!("models/plain.json"),
        "unscoped fallback"
    );
    assert_eq!(objects[3]["id"], json!(9));
}

#[test]
fn apply_rejects_mismatched_outcomes_and_unsafe_models() {
    let fixture = Fixture::new(json!([
        {"image":"models/plain.json","visible":{"value":true,"script":IDENTITY}}
    ]));
    let plan = fixture.plan().unwrap().unwrap();
    let mut outcome = unchanged(&plan);
    outcome.programs.clear();
    assert!(plan.apply(&outcome, exists(&plan)).is_err());
    let mut outcome = unchanged(&plan);
    outcome.order.clear();
    assert!(plan.apply(&outcome, exists(&plan)).is_err());
    for asset in ["../models/plain.json", "/models/plain.json", "models/x.tex"] {
        let mut outcome = unchanged(&plan);
        outcome.layers.push(LayerOutcome {
            created: Some(CreatedLayer {
                asset: asset.into(),
                workshop: None,
                template: None,
            }),
            destroyed: false,
            changes: LayerChanges::default(),
        });
        outcome.order.push(1);
        assert!(plan.apply(&outcome, exists(&plan)).is_err(), "{asset}");
    }
    let mut outcome = unchanged(&plan);
    outcome.layers.push(LayerOutcome {
        created: Some(CreatedLayer {
            asset: "models/missing.json".into(),
            workshop: None,
            template: None,
        }),
        destroyed: false,
        changes: LayerChanges::default(),
    });
    outcome.order.push(1);
    let data = plan.apply(&outcome, exists(&plan)).unwrap();
    assert_eq!(
        data["objects"].as_array().unwrap().len(),
        1,
        "missing model is skipped"
    );
    let mut outcome = unchanged(&plan);
    outcome.programs[0].value = Some(ScriptValue::Bool(false));
    assert!(
        plan.apply(&outcome, exists(&plan)).is_err(),
        "layer-bound program values travel as layer changes"
    );
}

#[test]
fn missing_created_models_warn_once_per_asset() {
    let fixture = Fixture::new(json!([
        {"image":"models/plain.json","visible":{"value":true,"script":IDENTITY}}
    ]));
    let plan = fixture.plan().unwrap().unwrap();
    let mut outcome = unchanged(&plan);
    for asset in ["models/bar1.json", "models/bar1.json", "models/bar.json"] {
        outcome.layers.push(LayerOutcome {
            created: Some(CreatedLayer {
                asset: asset.into(),
                workshop: Some("42".into()),
                template: None,
            }),
            destroyed: false,
            changes: LayerChanges::default(),
        });
    }
    outcome.order = vec![0, 1, 2, 3];
    let (data, warnings) = crate::collect_warnings(|| plan.apply(&outcome, exists(&plan)));
    assert_eq!(data.unwrap()["objects"].as_array().unwrap().len(), 2);
    let messages: Vec<_> = warnings.iter().map(|w| w.message.as_str()).collect();
    assert_eq!(
        messages,
        ["thisScene.createLayer model models/bar1.json missing; 2 layers skipped"]
    );
}

#[test]
fn reads_effects_parents_and_effect_visibility_bindings() {
    let fixture = Fixture::new(json!([
        {"id":3,"image":"models/plain.json","effects":[
            {"file":"effects/tint/effect.json","name":"","visible":{"value":true,"script":IDENTITY}},
            {"file":"effects/blur/effect.json","name":"blur","visible":{"user":"show","value":false}},
            {"file":"effects/x/effect.json"}]},
        {"id":5,"parent":3,"text":{"value":"a","script":IDENTITY}},
        {"id":6,"parent":99,"image":"models/plain.json"}
    ]));
    let plan = fixture.plan().unwrap().unwrap();
    let setup = plan.setup(0);
    let effects: Vec<_> = setup.layers[0]
        .effects
        .iter()
        .map(|e| (e.name.as_str(), e.visible))
        .collect();
    assert_eq!(effects, [("", true), ("blur", true), ("", true)]);
    assert_eq!(setup.layers[1].parent, Some(0));
    assert_eq!(setup.layers[2].parent, None, "unknown parent id");
    assert_eq!(setup.programs[0].property, "objects/0/effects/0/visible");
    assert_eq!(setup.programs[0].effect, Some(0));
    assert_eq!(setup.programs[1].effect, None);
}

#[test]
fn apply_writes_effect_visibility_and_rejects_unknown_effects() {
    let fixture = Fixture::new(json!([
        {"image":"models/plain.json","visible":{"value":true,"script":IDENTITY},"effects":[
            {"file":"effects/a/effect.json","visible":{"user":"show","value":true}},
            {"file":"effects/b/effect.json"}]}
    ]));
    let plan = fixture.plan().unwrap().unwrap();
    let mut outcome = unchanged(&plan);
    outcome.layers[0].changes.effects = vec![
        EffectChange {
            index: 0,
            visible: false,
        },
        EffectChange {
            index: 1,
            visible: false,
        },
    ];
    let data = plan.apply(&outcome, exists(&plan)).unwrap();
    let effects = &data["objects"][0]["effects"];
    assert_eq!(effects[0]["visible"], json!({"value":false}));
    assert_eq!(effects[1]["visible"], json!(false));
    outcome.layers[0].changes.effects = vec![EffectChange {
        index: 2,
        visible: false,
    }];
    assert!(plan.apply(&outcome, exists(&plan)).is_err());
}

#[test]
fn effect_constant_named_animation_has_an_instance_program() {
    let fixture = Fixture::new(json!([
        {"image":"models/plain.json","effects":[{"file":"effects/x/effect.json",
            "passes":[{"constantshadervalues":{
                "animation":{"value":0,"script":IDENTITY},"value":0.5}}]}]}
    ]));
    let plan = fixture.plan().unwrap().expect("programs");
    let setup = plan.setup(0);
    assert_eq!(setup.programs.len(), 1);
    assert_eq!(
        setup.programs[0].property,
        "objects/0/effects/0/passes/0/constantshadervalues/animation"
    );
    assert_eq!(
        plan.constant_target(0),
        Some(ConstantTarget::Instance {
            object: 0,
            effect: 0,
            pass: 0,
            key: "animation"
        })
    );

    let mut outcome = unchanged(&plan);
    outcome.programs[0].value = Some(ScriptValue::Number(1.0));
    let data = plan.apply(&outcome, exists(&plan)).unwrap();
    let animation =
        &data["objects"][0]["effects"][0]["passes"][0]["constantshadervalues"]["animation"];
    assert_eq!(animation["value"], json!(1.0));
}

#[test]
fn material_constant_scripts_become_one_shared_program_per_material_and_key() {
    let fixture = Fixture::new(json!([
        {"name":"a","image":"models/plain.json"},
        {"name":"b","image":"models/workshop/42/bar.json"},
        {"image":"models/plain.json","effects":[{"file":"effects/x/effect.json",
            "passes":[{"constantshadervalues":{"multiply":{"value":0,"script":IDENTITY}}}]}]}
    ]));
    std::fs::write(
        fixture.0.join("m.json"),
        serde_json::to_vec(&json!({"passes":[{"shader":"s","constantshadervalues":{
            "Alpha":0.5,
            "color":{"value":"1 1 1","user":null,"script":IDENTITY,
                "scriptproperties":[
                    {"key":"rate","value":2,"type":"slider"},
                    {"key":"audio","value":false,"user":"show","type":"checkbox"}]}}}]}))
        .unwrap(),
    )
    .unwrap();
    let plan = fixture.plan().unwrap().expect("programs");
    let setup = plan.setup(0);
    assert_eq!(setup.programs.len(), 2, "one program per material and key");
    assert_eq!(
        plan.constant_target(0),
        Some(ConstantTarget::Instance {
            object: 2,
            effect: 0,
            pass: 0,
            key: "multiply"
        })
    );
    assert_eq!(setup.programs[0].value, ScriptValue::Number(0.0));
    let material = &setup.programs[1];
    assert_eq!(material.layer, 0, "first authored layer drawing it owns it");
    assert_eq!(material.binding, Binding::Detached);
    assert_eq!(material.value, ScriptValue::Vec3([1.0, 1.0, 1.0]));
    assert_eq!(material.properties["rate"], json!(2));
    assert_eq!(
        material.properties["audio"],
        json!(true),
        "list-form records resolve user bindings"
    );
    assert_eq!(
        plan.constant_target(1),
        Some(ConstantTarget::Material {
            material: "m.json",
            key: "color"
        })
    );
    // A shader constant keeps its script marker for preparation; the
    // material file is untouched by the scene copy.
    let mut outcome = unchanged(&plan);
    outcome.programs[0].value = Some(ScriptValue::Number(1.0));
    let data = plan.apply(&outcome, exists(&plan)).unwrap();
    let multiply =
        &data["objects"][2]["effects"][0]["passes"][0]["constantshadervalues"]["multiply"];
    assert_eq!(multiply["value"], json!(1.0));
    assert!(multiply["script"].is_string());
}

#[test]
fn sound_layers_carry_their_state_and_share_volume_with_its_program() {
    let select =
        "export function update(v){ if (!thisLayer.isPlaying()) thisLayer.play(); return v; }";
    let fixture = Fixture::new(json!([
        {"id":41,"name":"Track Alpha","sound":["a.mp3"],"playbackmode":"loop",
         "volume":{"script":select,"value":0.5}},
        {"id":178,"name":"Track :1","sound":["b.mp3"],"startsilent":true,"volume":5.0},
        {"id":7,"name":"bg","image":"models/plain.json","origin":{"script":IDENTITY,"value":"1 2 3"}}
    ]));
    let plan = fixture.plan().unwrap().unwrap();
    let setup = plan.setup(0);
    assert_eq!(
        setup.layers[0].sound,
        Some(SoundState::authored(0.5, false))
    );
    // Authored gain is clamped into the script range.
    assert_eq!(setup.layers[1].sound, Some(SoundState::authored(4.0, true)));
    assert_eq!(setup.layers[2].sound, None);
    assert_eq!(setup.programs[0].binding, Binding::Volume);
    assert_eq!(setup.programs[0].value, ScriptValue::Number(0.5));
    assert_eq!(setup.programs[1].binding, Binding::Origin);
    assert_eq!(plan.sound_ids(), [Some(41), Some(178), None]);

    // Script sound state is never baked into the scene JSON (decision `audio/isoundlayer-api`),
    // and a program's own sound value cannot come back detached.
    let mut outcome = unchanged(&plan);
    outcome.layers[0].changes.sound = Some(SoundState {
        state: SoundPlayState::Stopped,
        volume: 0.0,
        starts: 0,
    });
    let data = plan.apply(&outcome, exists(&plan)).unwrap();
    assert_eq!(data["objects"][0]["volume"], json!({"value": 0.5}));
    assert_eq!(data["objects"][0].get("startsilent"), None);
    outcome.programs[0].value = Some(ScriptValue::Number(1.0));
    assert!(plan.apply(&outcome, exists(&plan)).is_err());
}

/// Decision `scene/one-rule-of-object-presence`: the sound loader has no sound below a hidden
/// object, so there is nothing to warn about and nothing that plays.
#[test]
fn a_sound_with_a_hidden_ancestor_is_neither_deferred_nor_playing() {
    let sound = |id: u64, parent: u64| json!({"id":id,"parent":parent,"sound":["a.mp3","b.mp3"]});
    let fixture = Fixture::new(json!([
        {"id":1,"image":"models/plain.json","visible":false,
         "alpha":{"value":1.0,"script":IDENTITY}},
        {"id":2,"image":"models/plain.json"},
        sound(11, 1),
        sound(12, 2),
        {"id":13,"sound":["a.mp3","b.mp3"],"visible":false},
    ]));
    let plan = fixture.plan().unwrap().unwrap();
    assert_eq!(
        plan.deferred_sounds(),
        [(12, crate::SoundDeferral::Playlist)]
    );
    let setup = plan.setup(0);
    let states: Vec<_> = setup.layers[2..]
        .iter()
        .map(|layer| layer.sound.unwrap().state)
        .collect();
    assert_eq!(
        states,
        [
            SoundPlayState::Stopped,
            SoundPlayState::Playing,
            SoundPlayState::Stopped
        ]
    );
}

#[test]
fn template_created_layers_clone_the_authored_object_without_its_scripts() {
    // Decision `particles/initial-layer-config-clone`: createLayer(getInitialLayerConfig(layer)).
    let fixture = Fixture::new(json!([
        {"id":7,"image":"models/plain.json","size":"256 256","origin":"10 20 0",
         "visible":{"value":false,"script":IDENTITY},
         "effects":[{"file":"effects/x/effect.json","passes":[{"constantshadervalues":
            {"color":{"value":"0 1 0","script":IDENTITY}}}]}]}
    ]));
    let plan = fixture.plan().unwrap().unwrap();
    let mut outcome = unchanged(&plan);
    outcome.layers.push(LayerOutcome {
        created: Some(CreatedLayer {
            asset: String::new(),
            workshop: None,
            template: Some(0),
        }),
        destroyed: false,
        changes: LayerChanges {
            origin: Some([22.0, 20.0, 0.0]),
            alpha: Some(0.5),
            ..LayerChanges::default()
        },
    });
    outcome.order = vec![0, 1];
    let data = plan.apply(&outcome, exists(&plan)).unwrap();
    let objects = data["objects"].as_array().unwrap();
    assert_eq!(objects.len(), 2);
    let clone = &objects[1];
    assert_eq!(
        clone["id"],
        json!(8),
        "a fresh id after the authored maximum"
    );
    assert_eq!(clone["image"], json!("models/plain.json"));
    assert_eq!(clone["size"], json!("256 256"));
    assert_eq!(clone["origin"], json!("22 20 0"));
    assert_eq!(clone["alpha"], json!(0.5));
    assert_eq!(clone["visible"], json!({"value": false}));
    let constant = &clone["effects"][0]["passes"][0]["constantshadervalues"]["color"];
    assert_eq!(constant, &json!({"value": "0 1 0"}));
    let mut bad = unchanged(&plan);
    bad.layers.push(LayerOutcome {
        created: Some(CreatedLayer {
            asset: String::new(),
            workshop: None,
            template: Some(5),
        }),
        destroyed: false,
        changes: LayerChanges::default(),
    });
    bad.order = vec![0, 1];
    assert!(plan.apply(&bad, exists(&plan)).is_err());
}

#[test]
fn conditional_script_property_bindings_follow_the_combo() {
    // Track selection: each track's `play` script property is bound to a
    // combo with its own condition; the cached `value` (true for every track)
    // must not start every track (decision `audio/conditional-user-binding`).
    let fixture = Fixture::new(json!([
        {"id":41,"sound":["a.mp3"],"volume":{"script":IDENTITY,"value":1.0,
            "scriptproperties":{"play":{"user":{"condition":"0","name":"speed"},"value":true}}}},
        {"id":17,"sound":["b.mp3"],"volume":{"script":IDENTITY,"value":1.0,
            "scriptproperties":{"play":{"user":{"condition":"3","name":"speed"},"value":true}}}}
    ]));
    let plan = fixture.plan().unwrap().unwrap();
    let setup = plan.setup(0);
    // The fixture's slider `speed` is 3.
    assert_eq!(setup.programs[0].properties["play"], json!(false));
    assert_eq!(setup.programs[1].properties["play"], json!(true));
}

#[test]
fn script_setup_starts_conditionally_switched_off_tracks_stopped() {
    // Decision `audio/script-disabled-layer-starts-silent`: the script sees the same start state as the actor, so
    // it sends no stop for tracks that never started.
    let gated = |condition: &str| {
        json!({"sound":["a.mp3"],"playbackmode":"loop","volume":{"script":IDENTITY,"value":1.0,
            "scriptproperties":{"play":{"user":{"condition":condition,"name":"speed"},"value":true}}}})
    };
    let fixture = Fixture::new(json!([gated("3"), gated("1")]));
    let plan = fixture.plan().unwrap().unwrap();
    let setup = plan.setup(0);
    // The fixture's slider `speed` is 3.
    assert_eq!(
        setup.layers[0].sound,
        Some(SoundState::authored(1.0, false))
    );
    assert_eq!(setup.layers[1].sound, Some(SoundState::authored(1.0, true)));
}

/// Decision `shared/auto-topology` (N22): a scene whose scripts name the
/// cursor reads the pointer; one that does not, does not.
#[test]
fn a_script_naming_the_cursor_reads_the_pointer() {
    let plain = Fixture::new(json!([{"name":"clock","text":{"value":"12:00","script":IDENTITY}}]));
    assert!(!plain.plan().unwrap().unwrap().reads_cursor());
    assert!(!crate::scene_reads_pointer(&plain.resolved(), None).unwrap());
    let cursor = Fixture::new(json!([{"name":"clock","text":{"value":"12:00",
        "script":"export function update(v){return String(input.cursorScreenPosition.x)}"}}]));
    assert!(cursor.plan().unwrap().unwrap().reads_cursor());
    assert!(crate::scene_reads_pointer(&cursor.resolved(), None).unwrap());
}

#[test]
fn a_script_exporting_cursor_handlers_reads_the_pointer() {
    for (script, reads) in [
        ("export function cursorDown(event) {}", true),
        (r"export function cu\u0072sorDown(event) {}", true),
        (r"export function \u{63}ursorMove(event) {}", true),
        (
            r#"function up(event) {} export { up as "\x63ursorUp" };"#,
            true,
        ),
        ("// cursor events", true),
        (IDENTITY, false),
        (r#"export const name = "\\x63ursorUp";"#, false),
        (r#"export const name = "\u{+63}ursorMove";"#, false),
        (r#"export const name = "\x6GursorUp";"#, false),
    ] {
        let fixture = Fixture::new(json!([{"name":"window","text":{"value":"Drag me",
            "script":script}}]));
        let plan = fixture.plan().unwrap().unwrap();
        assert_eq!(plan.reads_cursor(), reads, "{script}");
        assert_eq!(
            crate::scene_reads_pointer(&fixture.resolved(), None).unwrap(),
            reads,
            "{script}"
        );
    }
}

/// Decision `shared/auto-topology` (N22): a shader that reads a pointer
/// uniform (`g_PointerPosition`, `g_ParallaxPosition`) makes the scene read
/// the pointer, whether its material is an image's or an effect pass's; the
/// same scene with a shader that does not, does not.
#[test]
fn a_shader_reading_a_pointer_uniform_reads_the_pointer() {
    for (uniform, reads) in [
        ("g_PointerPosition", true),
        ("g_ParallaxPosition", true),
        ("g_Time", false),
    ] {
        for effect in [false, true] {
            let objects = if effect {
                json!([{"image":"models/plain.json",
                    "effects":[{"file":"effects/look/effect.json"}]}])
            } else {
                json!([{"image":"models/workshop/42/bar.json"}])
            };
            let fixture = Fixture::new(objects);
            let root = &fixture.0;
            std::fs::create_dir_all(root.join("shaders")).unwrap();
            std::fs::create_dir_all(root.join("effects/look")).unwrap();
            std::fs::create_dir_all(root.join("materials")).unwrap();
            let shader = format!("uniform vec2 {uniform};\nvoid main() {{}}\n");
            std::fs::write(root.join("shaders/look.frag"), &shader).unwrap();
            std::fs::write(root.join("shaders/plain.frag"), "void main() {}\n").unwrap();
            let look = br#"{"passes":[{"shader":"look"}]}"#;
            let plain = br#"{"passes":[{"shader":"plain"}]}"#;
            std::fs::write(
                root.join("m.json"),
                if effect { &plain[..] } else { &look[..] },
            )
            .unwrap();
            std::fs::write(root.join("materials/look.json"), look).unwrap();
            std::fs::write(
                root.join("effects/look/effect.json"),
                br#"{"passes":[{"material":"materials/look.json"}]}"#,
            )
            .unwrap();
            assert_eq!(
                crate::scene_reads_pointer(&fixture.resolved(), None).unwrap(),
                reads,
                "{uniform}, effect {effect}"
            );
        }
    }
}

/// Review K1b-1a/b (N22): a pointer uniform reached through a particle
/// system's material, or only through a shader `#include`, makes the scene
/// read the pointer; the same scene without the uniform does not.
#[test]
fn a_pointer_uniform_in_particles_or_includes_reads_the_pointer() {
    for (case, uniform, reads) in [
        ("particle", "g_PointerPosition", true),
        ("particle", "g_Time", false),
        ("include", "g_PointerPosition", true),
        ("include", "g_Time", false),
    ] {
        let objects = if case == "particle" {
            json!([{"particle":"particles/sparks.json"}])
        } else {
            json!([{"image":"models/workshop/42/bar.json"}])
        };
        let fixture = Fixture::new(objects);
        let root = &fixture.0;
        for dir in ["shaders/common", "particles", "materials"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(
            root.join("particles/sparks.json"),
            br#"{"material":"materials/spark.json","emitter":[],"renderer":[{"name":"sprite"}]}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("materials/spark.json"),
            br#"{"passes":[{"shader":"spark"}]}"#,
        )
        .unwrap();
        std::fs::write(root.join("m.json"), br#"{"passes":[{"shader":"look"}]}"#).unwrap();
        let declares = format!("uniform vec2 {uniform};\n");
        if case == "particle" {
            std::fs::write(
                root.join("shaders/spark.frag"),
                format!("{declares}void main() {{}}\n"),
            )
            .unwrap();
        } else {
            std::fs::write(root.join("shaders/common/pointer.h"), &declares).unwrap();
            std::fs::write(
                root.join("shaders/look.frag"),
                "#include \"common/pointer.h\"\nvoid main() {}\n",
            )
            .unwrap();
        }
        assert_eq!(
            crate::scene_reads_pointer(&fixture.resolved(), None).unwrap(),
            reads,
            "{case} {uniform}"
        );
    }
}

#[test]
fn particle_pointer_point_makes_the_scene_read_the_pointer() {
    for (case, mut particle, reads) in [
        (
            "root locktopointer",
            json!({"controlpoint": [{"id": 0, "flags": 0, "locktopointer": true}]}),
            true,
        ),
        (
            "root pointer flag",
            json!({"controlpoint": [{"id": 0, "flags": 1}]}),
            true,
        ),
        (
            "unlinked local and worldspace points",
            json!({"controlpoint": [
                {"id": 0, "flags": 0, "locktopointer": false},
                {"id": 1, "flags": 2},
            ]}),
            false,
        ),
        (
            "child referenced by name",
            json!({"children": [{"name": "particles/child.json"}]}),
            true,
        ),
        (
            "child referenced by particle",
            json!({"children": [{"particle": "particles/child.json"}]}),
            true,
        ),
        (
            "point linked only in a grandchild",
            json!({"children": [{"name": "particles/intermediate.json"}]}),
            true,
        ),
    ] {
        let fixture = Fixture::new(json!([{"particle": "particles/root.json"}]));
        let root = &fixture.0;
        for dir in ["particles", "materials", "shaders"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        particle["material"] = json!("materials/spark.json");
        std::fs::write(
            root.join("particles/root.json"),
            serde_json::to_vec(&particle).unwrap(),
        )
        .unwrap();
        std::fs::write(
            root.join("particles/child.json"),
            br#"{"material":"materials/spark.json","controlpoint":[{"id":0,"flags":1}]}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("particles/intermediate.json"),
            br#"{"children":[{"particle":"particles/child.json"}]}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("materials/spark.json"),
            br#"{"passes":[{"shader":"spark"}]}"#,
        )
        .unwrap();
        std::fs::write(root.join("shaders/spark.frag"), "void main() {}\n").unwrap();
        let actual = crate::scene_reads_pointer(&fixture.resolved(), None)
            .unwrap_or_else(|error| panic!("pointer scan failed for {case} ({error})"));
        assert_eq!(actual, reads, "{case}");
    }
}
