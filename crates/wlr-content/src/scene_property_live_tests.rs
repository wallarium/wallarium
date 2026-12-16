use super::*;
use serde_json::json;

fn props() -> Value {
    json!({
        "tint":{"type":"color","value":"0 1 0"},
        "fade":{"type":"slider","value":0.5,"min":0,"max":1},
        "show":{"type":"bool","value":true},
        "hidden":{"type":"bool","value":false},
        "glow":{"type":"slider","value":1,"min":0,"max":4},
        "unused":{"type":"color","value":"1 1 1"}
    })
}

fn document() -> Value {
    json!({"general":{},"objects":[
        {"image":"models/a.json","color":{"user":"tint","value":"1 1 1"},
         "alpha":{"user":"fade","value":1},"visible":{"user":"show","value":true}},
        {"image":"models/b.json","visible":{"user":"hidden","value":false}},
        {"image":"models/c.json","effects":[{"passes":[{"constantshadervalues":
            {"strength":{"user":"glow","value":1}}}]}]},
        {"text":{"value":"x"},"color":{"user":"tint","value":"1 1 1"}}
    ]})
}

fn bindings(data: &Value) -> ScenePropertyBindings {
    ScenePropertyBindings::from_document("scene.json", data, props())
}

#[test]
fn routes_follow_the_consumers_of_each_property() {
    let data = json!({"general":{},"objects":[
        {"image":"models/a.json","color":{"user":"tint","value":"1 1 1"},
         "alpha":{"user":"fade","value":1},"visible":{"user":"show","value":true}},
        {"image":"models/b.json","visible":{"user":"hidden","value":false}},
        {"image":"models/c.json","effects":[{"passes":[{"constantshadervalues":
            {"strength":{"user":"glow","value":1}}}]}]}
    ]});
    let bindings = bindings(&data);
    assert_eq!(bindings.route("tint"), ScenePropertyRoute::InPlace);
    assert_eq!(bindings.route("fade"), ScenePropertyRoute::InPlace);
    assert_eq!(bindings.route("show"), ScenePropertyRoute::InPlace);
    assert_eq!(
        bindings.route("hidden"),
        ScenePropertyRoute::Reprepare,
        "an object invisible at preparation drew no image"
    );
    assert_eq!(bindings.route("glow"), ScenePropertyRoute::Reprepare);
    assert_eq!(bindings.route("unused"), ScenePropertyRoute::NoConsumer);
    // A text object reading the same property needs a new raster.
    assert_eq!(
        super::ScenePropertyBindings::from_document("scene.json", &document(), props())
            .route("tint"),
        ScenePropertyRoute::Reprepare
    );
}

#[test]
fn camera_zoom_binding_is_prepared_again() {
    let data = json!({"general":{"zoom":{"user":"glow","value":1}},"objects":[
        {"image":"models/a.json","color":{"user":"tint","value":"1 1 1"}}
    ]});
    let bindings = bindings(&data);
    assert_eq!(bindings.route("glow"), ScenePropertyRoute::Reprepare);
    assert_eq!(
        bindings.plan("glow", &json!(2), &[Some(0)]).unwrap(),
        ScenePropertyPlan::Reprepare
    );
    assert_eq!(bindings.route("tint"), ScenePropertyRoute::InPlace);
}

#[test]
fn any_script_makes_every_change_a_reprepare() {
    let data = json!({"objects":[{"image":"models/a.json",
        "color":{"user":"tint","value":"1 1 1"},
        "origin":{"value":"0 0 0","script":"export function update(v){return v;}"}}]});
    let bindings = bindings(&data);
    assert_eq!(bindings.route("tint"), ScenePropertyRoute::Reprepare);
    assert_eq!(bindings.route("unused"), ScenePropertyRoute::Reprepare);
}

#[test]
fn in_place_plan_resolves_new_object_state_with_loader_rules() {
    let data = json!({"objects":[
        {"image":"models/a.json","color":{"user":"tint","value":"1 1 1"},
         "alpha":{"user":"fade","value":1},"visible":{"user":"show","value":true}},
        {"image":"models/b.json","alpha":{"user":"fade","value":1}}
    ]});
    let mut bindings = bindings(&data);
    let images = [Some(0), None];
    assert_eq!(
        bindings.plan("tint", &json!("1 0 0"), &images).unwrap(),
        ScenePropertyPlan::Images(vec![ImagePropertyUpdate {
            image: 0,
            color: [1.0, 0.0, 0.0, 0.5],
            visible: true,
        }])
    );
    // Planning does not commit; committing makes later plans start from it.
    bindings.commit("tint", json!("1 0 0"));
    assert_eq!(
        bindings.plan("show", &json!(false), &images).unwrap(),
        ScenePropertyPlan::Images(vec![ImagePropertyUpdate {
            image: 0,
            color: [1.0, 0.0, 0.0, 0.5],
            visible: false,
        }])
    );
    // A drawn object hidden in place can be shown again in place, although
    // the static route (no drawn-image knowledge) is conservative.
    bindings.commit("show", json!(false));
    assert_eq!(bindings.route("show"), ScenePropertyRoute::Reprepare);
    assert_eq!(
        bindings.plan("show", &json!(true), &images).unwrap(),
        ScenePropertyPlan::Images(vec![ImagePropertyUpdate {
            image: 0,
            color: [1.0, 0.0, 0.0, 0.5],
            visible: true,
        }])
    );
    assert_eq!(
        bindings.plan("unused", &json!("0 0 0"), &images).unwrap(),
        ScenePropertyPlan::NoConsumer
    );
}

#[test]
fn validation_uses_the_prepared_schema() {
    let bindings = bindings(&document());
    assert_eq!(
        bindings
            .validate("fade", &PropertyValue::Number(0.25))
            .unwrap(),
        json!(0.25)
    );
    assert_eq!(
        bindings
            .validate("fade", &PropertyValue::Number(2.0))
            .unwrap_err()
            .code,
        crate::RejectionCode::OutOfRange
    );
    assert_eq!(
        bindings
            .validate("nope", &PropertyValue::Bool(true))
            .unwrap_err()
            .code,
        crate::RejectionCode::UnknownProperty
    );
}

#[test]
fn visibility_of_a_parent_or_child_is_prepared_again_but_colour_stays_in_place() {
    let data = json!({"general":{},"objects":[
        {"id":1,"image":"models/a.json","visible":{"user":"show","value":true},
         "alpha":{"user":"fade","value":1}},
        {"id":2,"parent":1,"image":"models/b.json","visible":{"user":"hidden","value":true},
         "color":{"user":"tint","value":"1 1 1"}},
        {"id":3,"image":"models/c.json","visible":{"user":"show","value":true}}
    ]});
    let bindings = bindings(&data);
    assert_eq!(
        bindings.route("show"),
        ScenePropertyRoute::Reprepare,
        "parent"
    );
    assert_eq!(
        bindings.route("hidden"),
        ScenePropertyRoute::Reprepare,
        "child"
    );
    assert_eq!(bindings.route("tint"), ScenePropertyRoute::InPlace);
    assert_eq!(bindings.route("fade"), ScenePropertyRoute::InPlace);
}
