//! One-shot script values use the ordinary Scene text loader without rewriting objects.
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
};
use wlr_content::{SceneCpuBudget, SceneFontAliases, SceneTextPlan};

static NEXT: AtomicUsize = AtomicUsize::new(0);
struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "wlr-text-snapshot-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        std::fs::write(
            path.join("project.json"),
            b"{\"type\":\"scene\",\"file\":\"scene.json\"}",
        )
        .unwrap();
        std::fs::write(
            path.join("font.ttf"),
            include_bytes!("../../../fixtures/fonts/dejavu-sans/DejaVuSans.ttf"),
        )
        .unwrap();
        Self(path)
    }
    fn scene(&self, object: Value) {
        std::fs::write(self.0.join("scene.json"), serde_json::to_vec(&json!({"general":{"orthogonalprojection":{"width":320,"height":180},"clearcolor":[0.7,0.7,0.7]},"objects":[object]})).unwrap()).unwrap();
    }
    fn resolve(&self) -> wlr_content::ResolvedProject {
        wlr_content::resolve_project(&self.0, &BTreeMap::new()).unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
fn object() -> Value {
    json!({"id":38,"text":{"value":"Initial","script":"export function update(v) {return v + '!';}"},"font":"systemfont_test","pointsize":30,"origin":"145 95 0","scale":"0.357 0.357 0.357","padding":32,"copybackground":true,"opaquebackground":false,"colorBlendMode":0,"color":"0.541 0.541 0.537"})
}
fn aliases(fixture: &Fixture) -> SceneFontAliases {
    BTreeMap::from([("systemfont_test".into(), fixture.0.join("font.ttf"))])
}
fn same_images(a: &wlr_content::Scene, b: &wlr_content::Scene) {
    assert_eq!(a.images.len(), b.images.len());
    for (a, b) in a.images.iter().zip(&b.images) {
        assert_eq!(a.source.as_texture(), b.source.as_texture());
        assert_eq!(a.origin, b.origin);
        assert_eq!(a.size, b.size);
        assert_eq!(a.scale, b.scale);
        assert_eq!(a.angles, b.angles);
        assert_eq!(a.color, b.color);
        assert_eq!(a.parallax_depth, b.parallax_depth);
        assert_eq!(a.blend_mode, b.blend_mode);
        assert_eq!(a.color_blend_mode, b.color_blend_mode);
        assert!(a.effects.is_empty() && b.effects.is_empty());
    }
}

#[test]
fn unchanged_object_snapshot_resolves_explicit_font_and_all_authored_parameters() {
    let fixture = Fixture::new();
    let obj = object();
    fixture.scene(obj.clone());
    std::fs::write(
        fixture.0.join("systemfont_test"),
        b"malformed project font shadow",
    )
    .unwrap();
    let resolved = fixture.resolve();
    let plan = SceneTextPlan::read(&resolved, None).unwrap();
    assert_eq!(plan.programs().len(), 1);
    assert_eq!(plan.programs()[0].object_index, 0);
    assert_eq!(
        plan.programs()[0].source,
        obj["text"]["script"].as_str().unwrap()
    );
    assert_eq!(plan.programs()[0].initial, "Initial");
    let before = std::fs::read(fixture.0.join("scene.json")).unwrap();
    let scene = plan
        .load(
            &resolved,
            None,
            &["Changed!".into()],
            &aliases(&fixture),
            SceneCpuBudget::default(),
        )
        .unwrap();
    assert_eq!(
        before,
        std::fs::read(fixture.0.join("scene.json")).unwrap(),
        "loader must not rewrite authored bytes"
    );
    let mut plain = obj;
    plain["text"] = json!("Changed!");
    plain["font"] = json!("font.ttf");
    fixture.scene(plain);
    let expected = wlr_content::load_scene(&fixture.0, None).unwrap();
    same_images(&scene, &expected);
    assert_eq!(scene.draw_order, expected.draw_order);
    assert_eq!(scene.clear_color, expected.clear_color);
}

#[test]
fn missing_alias_bad_font_path_stale_scene_and_unbounded_values_refuse() {
    let fixture = Fixture::new();
    fixture.scene(object());
    let resolved = fixture.resolve();
    let plan = SceneTextPlan::read(&resolved, None).unwrap();
    let values = vec!["Value".into()];
    assert!(
        plan.load(
            &resolved,
            None,
            &values,
            &BTreeMap::new(),
            SceneCpuBudget::default()
        )
        .unwrap_err()
        .to_string()
        .contains("unknown system font systemfont_test")
    );
    let bad = BTreeMap::from([("systemfont_test".into(), "../font.ttf".into())]);
    assert!(
        plan.load(&resolved, None, &values, &bad, SceneCpuBudget::default())
            .is_err()
    );
    assert!(
        plan.load(
            &resolved,
            None,
            &["A".repeat(4097)],
            &aliases(&fixture),
            SceneCpuBudget::default()
        )
        .is_err()
    );
    assert!(
        plan.load(
            &resolved,
            None,
            &[],
            &aliases(&fixture),
            SceneCpuBudget::default()
        )
        .is_err()
    );
    let mut changed = object();
    changed["scale"] = json!("1 1 1");
    fixture.scene(changed);
    assert!(
        plan.load(
            &resolved,
            None,
            &values,
            &aliases(&fixture),
            SceneCpuBudget::default()
        )
        .unwrap_err()
        .to_string()
        .contains("snapshot changed")
    );
}

#[test]
fn transparent_text_supports_color_blend_regardless_of_copybackground() {
    let fixture = Fixture::new();
    let mut plain = object();
    plain["text"] = json!("caption");
    plain["font"] = json!("font.ttf");
    fixture.scene(plain.clone());
    let copy_resolved = fixture.resolve();
    let copy_plan = SceneTextPlan::read(&copy_resolved, None).unwrap();
    let copy = copy_plan
        .load(
            &copy_resolved,
            None,
            &[],
            &BTreeMap::new(),
            SceneCpuBudget::default(),
        )
        .unwrap();
    plain["copybackground"] = json!(false);
    fixture.scene(plain.clone());
    let no_copy = wlr_content::load_scene(&fixture.0, None).unwrap();
    same_images(&copy, &no_copy);
    for copybackground in [false, true] {
        let mut blended = plain.clone();
        blended["copybackground"] = json!(copybackground);
        blended["colorBlendMode"] = json!(29);
        blended["alpha"] = json!(2.0);
        fixture.scene(blended);
        let resolved = fixture.resolve();
        let plan = SceneTextPlan::read(&resolved, None).unwrap();
        let scene = plan
            .load(
                &resolved,
                None,
                &[],
                &BTreeMap::new(),
                SceneCpuBudget::default(),
            )
            .unwrap();
        assert_eq!(scene.images[0].color_blend_mode, Some(29));
        assert_eq!(scene.images[0].color[3], 1.0);
        assert_eq!(
            scene.draw_order,
            Some(vec![wlr_content::SceneDraw::Image(0)])
        );
    }
    for (key, value) in [
        ("opaquebackground", json!(true)),
        ("effects", json!([{"file":"edge.json"}])),
    ] {
        let mut unsupported = plain.clone();
        unsupported[key] = value;
        fixture.scene(unsupported);
        let resolved = fixture.resolve();
        let plan = SceneTextPlan::read(&resolved, None).unwrap();
        assert!(
            plan.load(
                &resolved,
                None,
                &[],
                &BTreeMap::new(),
                SceneCpuBudget::default()
            )
            .is_err(),
            "{key} must not fall through to transparent text"
        );
    }
}

#[test]
fn text_script_properties_resolve_project_binding_and_refuse_unsupported_types() {
    use wlr_content::SceneTextProperty;
    let fixture = Fixture::new();
    std::fs::write(fixture.0.join("project.json"), serde_json::to_vec(&json!({"type":"scene","file":"scene.json","general":{"properties":{"clock_style":{"type":"bool","value":false}}}})).unwrap()).unwrap();
    let mut obj = object();
    obj["text"]["scriptproperties"] =
        json!({"full":{"user":"clock_style","value":true},"delimiter":":"});
    fixture.scene(obj.clone());
    let resolved = fixture.resolve();
    let plan = SceneTextPlan::read(&resolved, None).unwrap();
    assert_eq!(
        plan.programs()[0].properties,
        vec![
            ("delimiter".into(), SceneTextProperty::Text(":".into())),
            ("full".into(), SceneTextProperty::Checkbox(false))
        ]
    );
    for value in [
        json!(12),
        json!({"script":"return false", "value":false}),
        json!(null),
        json!("x".repeat(4097)),
    ] {
        obj["text"]["scriptproperties"]["full"] = value;
        fixture.scene(obj.clone());
        assert!(SceneTextPlan::read(&resolved, None).is_err());
    }
    obj["visible"] = json!(false);
    fixture.scene(obj);
    assert!(
        SceneTextPlan::read(&resolved, None)
            .unwrap()
            .programs()
            .is_empty()
    );
}

#[test]
fn a_text_script_with_a_hidden_ancestor_does_not_run() {
    let fixture = Fixture::new();
    let mut child = object();
    child["parent"] = json!(1);
    std::fs::write(
        fixture.0.join("scene.json"),
        serde_json::to_vec(&json!({
            "general": {"orthogonalprojection": {"width": 200, "height": 100}},
            "objects": [{"id": 1, "image": "models/missing.json", "visible": false}, child],
        }))
        .unwrap(),
    )
    .unwrap();
    let plan = SceneTextPlan::read(&fixture.resolve(), None).unwrap();
    assert!(plan.programs().is_empty());
}
