use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use wlr_content::shader::{
    model::{CompileRequest, CompileResponse},
    with_scene_shader_prefetch_threads,
    worker::{CleanupError, ShaderCompileHost, ShaderHostError, ShaderWorkerCleanup},
};
use wlr_content::{
    ContentError, ImageEffect, LayerChange, LiveScene, PassTexture, SceneCpuBudget, SceneDraw,
    SceneLoadOptions, SceneScriptPlan, collect_warnings, load_scene,
    load_scene_from_resolved_with_options, resolve_project,
};
use wlr_script_protocol::LayerChanges;

#[path = "support/shader_host.rs"]
mod shader_host;

static NEXT: AtomicUsize = AtomicUsize::new(0);
const SCRIPT: &str = "export function update(v) { return v; }";

struct Fixture(PathBuf);

impl Fixture {
    fn new(objects: Value) -> Self {
        let root = std::env::temp_dir().join(format!(
            "wlr-hidden-script-layers-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        for dir in ["models", "materials", "shaders"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let fixture = Self(root);
        fixture.write("project.json", br#"{"type":"scene","file":"scene.json"}"#);
        fixture.write(
            "scene.json",
            &serde_json::to_vec(&json!({
                "general": {"orthogonalprojection": {"width": 100, "height": 50}},
                "objects": objects,
            }))
            .unwrap(),
        );
        fixture.write(
            "models/image.json",
            br#"{"material":"materials/image.json"}"#,
        );
        fixture.write(
            "materials/image.json",
            br#"{"passes":[{"shader":"genericimage2","blending":"translucent","textures":["white"]}]}"#,
        );
        fixture.write(
            "shaders/genericimage2.vert",
            include_bytes!("../src/shader/reference/genericimage2.vert"),
        );
        fixture.write(
            "shaders/genericimage2.frag",
            include_bytes!("../src/shader/reference/genericimage2.frag"),
        );
        fixture.white_texture("materials/white.tex", 2, 2);
        fixture
    }

    fn write(&self, relative: &str, bytes: &[u8]) {
        std::fs::write(self.0.join(relative), bytes).unwrap();
    }

    fn white_texture(&self, relative: &str, width: u32, height: u32) {
        let len = width * height * 4;
        let mut tex = b"TEXV0005\0TEXI0001\0".to_vec();
        for word in [0, 2, width, height, width, height, 0] {
            tex.extend_from_slice(&word.to_le_bytes());
        }
        tex.extend_from_slice(b"TEXB0001\0");
        for word in [1, 1, width, height, len] {
            tex.extend_from_slice(&word.to_le_bytes());
        }
        tex.resize(tex.len() + len as usize, 255);
        self.write(relative, &tex);
    }

    fn live(&self, budget: SceneCpuBudget, options: Option<&SceneLoadOptions<'_>>) -> LiveScene {
        let resolved = resolve_project(&self.0, &Default::default()).unwrap();
        let plan = SceneScriptPlan::read(&resolved, None).unwrap().unwrap();
        plan.load_live(&resolved, None, &plan.authored_outcome(), budget, options)
            .unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn two_images(script: Option<&str>) -> Fixture {
    let mut visible = json!({
        "id": 2, "name": "Visible", "image": "models/image.json", "origin": "20 10 0"
    });
    if let Some(script) = script {
        visible["alpha"] = json!({"value": 1.0, "script": script});
    }
    Fixture::new(json!([
        {"id": 1, "name": "Hidden", "image": "models/image.json", "visible": false},
        visible,
    ]))
}

fn visibility(visible: bool) -> LayerChanges {
    LayerChanges {
        visible: Some(visible),
        ..LayerChanges::default()
    }
}

#[test]
fn a_hidden_image_is_ready_for_the_first_live_visibility_change() {
    let fixture = two_images(Some(SCRIPT));
    let mut live = fixture.live(SceneCpuBudget::default(), None);
    let image = live.layers.image(0).expect("hidden image is prepared");
    let visible = live.layers.image(1).unwrap();
    assert_eq!(live.scene.images.len(), 2);
    assert!(!live.scene.images[image].initially_visible);
    assert!(
        live.layers
            .states()
            .any(|(index, state)| index == image && !state.visible)
    );
    assert_eq!(
        live.scene.draw_order,
        Some(vec![SceneDraw::Image(image), SceneDraw::Image(visible)])
    );

    for shown in [true, false] {
        let change = live
            .layers
            .update(0, &visibility(shown), &mut Vec::new())
            .unwrap();
        assert!(matches!(change, LayerChange::Render(update)
            if update.image == image && update.state.visible == shown));
    }
}

#[test]
fn a_scene_without_scripts_still_skips_hidden_images() {
    let fixture = two_images(None);
    let resolved = resolve_project(&fixture.0, &Default::default()).unwrap();
    assert!(SceneScriptPlan::read(&resolved, None).unwrap().is_none());

    let scene = load_scene(&fixture.0, None).unwrap();
    assert_eq!(scene.images.len(), 1);
    assert_eq!(scene.images[0].origin, [20.0, 10.0, 0.0]);
    assert_eq!(scene.draw_order, Some(vec![SceneDraw::Image(0)]));
}

#[test]
fn numeric_uniform_named_script_is_not_a_program() {
    let fixture = Fixture::new(json!([
        {"id": 1, "image": "models/image.json", "effects": [{
            "file": "effect.json", "passes": [{"constantshadervalues": {
                "script": 0.25, "gain": {"value": 0.5, "script": SCRIPT}
            }}]
        }]}
    ]));
    fixture.write(
        "effect.json",
        br#"{"passes":[{"material":"materials/adjust.json"}]}"#,
    );
    fixture.write(
        "materials/adjust.json",
        br#"{"passes":[{"shader":"adjust","textures":[null]}]}"#,
    );
    fixture.write(
        "shaders/adjust.vert",
        include_bytes!("../src/shader/reference/genericimage2.vert"),
    );
    fixture.write(
        "shaders/adjust.frag",
        br#"uniform sampler2D g_Texture0;
        uniform float offsetValue; // {"material":"script"}
        uniform float gain; // {"material":"gain"}
        varying vec2 v_TexCoord;
        void main() { gl_FragColor = texSample2D(g_Texture0, v_TexCoord) * gain + vec4(offsetValue); }"#,
    );
    let resolved = resolve_project(&fixture.0, &Default::default()).unwrap();
    let plan = SceneScriptPlan::read(&resolved, None).unwrap().unwrap();
    let setup = plan.setup(0);
    let [program] = setup.programs.as_slice() else {
        panic!("expected one program, got {:?}", setup.programs);
    };
    assert_eq!(
        program.property,
        "objects/0/effects/0/passes/0/constantshadervalues/gain"
    );
    assert_eq!(program.source, SCRIPT);

    let options = SceneLoadOptions {
        shader_host: &shader_host::InProcess,
        deadline: Instant::now() + Duration::from_secs(30),
        cancel: &|| false,
    };
    let live = plan
        .load_live(
            &resolved,
            None,
            &plan.authored_outcome(),
            SceneCpuBudget::default(),
            Some(&options),
        )
        .unwrap();
    let [binding] = live.constants.as_slice() else {
        panic!(
            "expected one live uniform binding, got {:?}",
            live.constants
        );
    };
    assert_eq!(binding.program, 0);
    assert_eq!(binding.key, "gain");
}

#[test]
fn the_visible_image_has_first_claim_on_the_pixel_budget() {
    let fixture = two_images(Some(SCRIPT));
    fixture.white_texture("materials/white.tex", 512, 512);
    let (mut live, warnings) =
        collect_warnings(|| fixture.live(SceneCpuBudget::from_mib(1).unwrap(), None));
    assert_eq!(live.scene.images.len(), 1);
    assert_eq!(live.scene.images[0].origin, [20.0, 10.0, 0.0]);
    assert_eq!(live.scene.draw_order, Some(vec![SceneDraw::Image(0)]));
    assert_eq!(live.layers.image(0), None);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0]
            .message
            .contains("layer Hidden hidden at load was not prepared")
    );
    assert!(
        warnings[0].message.contains("scene cap: 1048576"),
        "{warnings:?}"
    );
    assert!(warnings[0].message.ends_with("it cannot be shown live"));
    assert!(matches!(
        live.layers
            .update(0, &visibility(true), &mut Vec::new())
            .unwrap(),
        LayerChange::NotDrawn
    ));
}

#[test]
fn a_hidden_image_reuses_the_visible_images_material_texture_within_the_pixel_budget() {
    let fixture = Fixture::new(json!([
        {"id": 1, "name": "Visible", "image": "models/image.json", "size": "8 8"},
        {"id": 2, "name": "Hidden", "image": "models/image.json", "size": "8 8",
         "visible": false, "alpha": {"value": 1.0, "script": SCRIPT}},
    ]));
    fixture.write(
        "materials/image.json",
        br#"{"passes":[{"shader":"shared-image","blending":"translucent","textures":["white"]}]}"#,
    );
    fixture.write(
        "shaders/shared-image.vert",
        include_bytes!("../src/shader/reference/genericimage2.vert"),
    );
    fixture.write(
        "shaders/shared-image.frag",
        include_bytes!("../src/shader/reference/genericimage2.frag"),
    );
    // A single 512x512 RGBA8 mip fills the 1 MiB scene budget.
    fixture.white_texture("materials/white.tex", 512, 512);
    let options = SceneLoadOptions {
        shader_host: &shader_host::InProcess,
        deadline: Instant::now() + Duration::from_secs(30),
        cancel: &|| false,
    };
    let (live, warnings) =
        collect_warnings(|| fixture.live(SceneCpuBudget::from_mib(1).unwrap(), Some(&options)));
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(live.scene.images.len(), 2);
    let hidden = live.layers.image(1).expect("hidden image is prepared");
    assert!(!live.scene.images[hidden].initially_visible);
}

#[test]
fn revealing_a_post_init_hidden_parent_also_reveals_its_child() {
    let fixture = Fixture::new(json!([
        {"id": 1, "name": "Parent", "image": "models/image.json", "visible": true},
        {"id": 2, "name": "Child", "image": "models/image.json", "parent": 1},
        {"id": 3, "image": "models/image.json", "alpha": {"value": 1.0, "script": SCRIPT}},
    ]));
    let resolved = resolve_project(&fixture.0, &Default::default()).unwrap();
    let plan = SceneScriptPlan::read(&resolved, None).unwrap().unwrap();
    let mut outcome = plan.authored_outcome();
    outcome.layers[0].changes.visible = Some(false);
    let mut live = plan
        .load_live(&resolved, None, &outcome, SceneCpuBudget::default(), None)
        .unwrap();
    let parent = live.layers.image(0).unwrap();
    let child = live.layers.image(1).unwrap();
    assert!(!live.scene.images[parent].initially_visible);
    assert!(!live.scene.images[child].initially_visible);

    let mut cascade = Vec::new();
    let change = live
        .layers
        .update(0, &visibility(true), &mut cascade)
        .unwrap();
    assert!(matches!(change, LayerChange::Render(update) if update.state.visible));
    assert_eq!(cascade.len(), 1);
    assert_eq!(cascade[0].image, child);
    assert!(cascade[0].state.visible);
}

fn write_group(fixture: &Fixture) {
    fixture.write(
        "models/group.json",
        br#"{"material":"materials/group.json","passthrough":true}"#,
    );
    fixture.write("materials/group.json",
        br#"{"passes":[{"shader":"group","blending":"translucent","textures":["_rt_FullFrameBuffer"]}]}"#);
    fixture.write("shaders/group.vert",
        b"attribute vec3 a_Position;attribute vec2 a_TexCoord;varying vec2 uv;void main(){gl_Position=vec4(a_Position,1.0);uv=a_TexCoord;}");
    fixture.write("shaders/group.frag",
        b"uniform sampler2D g_Texture0;varying vec2 uv;void main(){gl_FragColor=texSample2D(g_Texture0,uv);}");
}

#[test]
fn a_hidden_composition_group_keeps_its_member_draw_before_the_group() {
    let fixture = Fixture::new(json!([
        {"id": 2, "name": "Member", "image": "models/image.json", "parent": 1},
        {"id": 1, "name": "Group", "image": "models/group.json", "visible": false, "size": "20 20"},
        {"id": 3, "image": "models/image.json", "alpha": {"value": 1.0, "script": SCRIPT}},
    ]));
    write_group(&fixture);
    let options = SceneLoadOptions {
        shader_host: &shader_host::InProcess,
        deadline: Instant::now() + Duration::from_secs(30),
        cancel: &|| false,
    };
    let live = fixture.live(SceneCpuBudget::default(), Some(&options));
    let image = live.layers.image(0).unwrap();
    let group = live.layers.image(1).unwrap();
    let visible = live.layers.image(2).unwrap();
    assert!(!live.scene.images[image].initially_visible);
    assert!(!live.scene.images[group].initially_visible);
    assert_eq!(
        live.scene.draw_order,
        Some(vec![
            SceneDraw::GroupMember { group, image },
            SceneDraw::Image(group),
            SceneDraw::Image(visible)
        ])
    );
}

#[test]
fn a_failed_hidden_consumer_rolls_back_its_offscreen_producer_and_pixel_charge() {
    let fixture = Fixture::new(json!([
        {"id": 1, "name": "Broken", "image": "models/small.json", "visible": false,
         "angles": "1 0 0", "instance": {"unknown": {}},
         "effects": [{"file": "effect.json", "passes": [{"textures": [null, "_rt_imageLayerComposite_7_a"]}]}]},
        {"id": 2, "name": "Fits", "image": "models/image.json", "visible": false},
        {"id": 7, "name": "Producer", "image": "models/small.json", "visible": false},
        {"id": 3, "image": "models/image.json", "alpha": {"value": 1.0, "script": SCRIPT}},
    ]));
    fixture.write(
        "models/small.json",
        br#"{"material":"materials/small.json"}"#,
    );
    fixture.write(
        "materials/small.json",
        br#"{"passes":[{"shader":"genericimage2","textures":["small"]}]}"#,
    );
    fixture.white_texture("materials/small.tex", 2, 2);
    fixture.white_texture("materials/white.tex", 512, 512);
    let (live, warnings) =
        collect_warnings(|| fixture.live(SceneCpuBudget::from_mib(2).unwrap(), None));
    assert_eq!(live.scene.images.len(), 2);
    assert_eq!(live.layers.image(0), None);
    assert!(live.layers.image(1).is_some());
    assert_eq!(live.layers.image(2), None);
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    assert!(warnings[0].message.contains("layer Broken"));
    assert!(
        warnings[0].message.contains("3D image rotation"),
        "{warnings:?}"
    );
    assert!(warnings[1].message.contains("layer Producer"));
    assert!(warnings[1].message.contains("scene cap: 2097152"));
}

fn layer_output_consumer(visible: bool) -> Value {
    json!({
        "id": 1, "name": "Consumer", "image": "models/image.json", "visible": visible,
        "effects": [{"file": "effect.json", "passes": [{"textures": [null, "_rt_imageLayerComposite_7_a"]}]}],
    })
}

fn layer_output_fixture(objects: Value) -> Fixture {
    let fixture = Fixture::new(objects);
    fixture.write(
        "effect.json",
        br#"{"passes":[{"material":"materials/read.json"}]}"#,
    );
    fixture.write("materials/read.json", br#"{"passes":[{"shader":"read"}]}"#);
    fixture.write(
        "shaders/read.vert",
        b"attribute vec3 a_Position; attribute vec2 a_TexCoord; varying vec2 uv;
          void main(){uv=a_TexCoord;gl_Position=vec4(a_Position,1.0);}",
    );
    fixture.write(
        "shaders/read.frag",
        b"uniform sampler2D g_Texture1; varying vec2 uv;
          void main(){gl_FragColor=texSample2D(g_Texture1,uv);}",
    );
    fixture
}

#[test]
fn a_hidden_consumer_prepares_its_offscreen_dependency() {
    let fixture = layer_output_fixture(json!([
        layer_output_consumer(false),
        {"id": 7, "name": "Producer", "image": "models/image.json", "visible": false},
        {"id": 8, "image": "models/image.json", "alpha": {"value": 1.0, "script": SCRIPT}},
    ]));
    let options = SceneLoadOptions {
        shader_host: &shader_host::InProcess,
        deadline: Instant::now() + Duration::from_secs(30),
        cancel: &|| false,
    };
    let live = fixture.live(SceneCpuBudget::default(), Some(&options));
    let consumer = live.layers.image(0).unwrap();
    let producer = live.layers.image(1).unwrap();
    assert!(producer < consumer);
    assert!(!live.scene.images[producer].initially_visible);
    assert!(!live.scene.images[consumer].initially_visible);
    let ImageEffect::AuthoredPass(pass) = &live.scene.images[consumer].effects[0] else {
        panic!("consumer has an authored effect");
    };
    assert!(
        matches!(pass.textures.get(&1), Some(PassTexture::LayerOutput(read))
        if read.image == producer)
    );
}

#[test]
fn a_required_hidden_multiply_source_can_be_shown_live() {
    let mut consumer = layer_output_consumer(true);
    consumer["alpha"] = json!({"value": 1.0, "script": SCRIPT});
    let fixture = layer_output_fixture(json!([
        consumer,
        {"id": 7, "name": "Producer", "image": "models/image.json", "visible": false,
         "colorBlendMode": 2},
    ]));
    let options = SceneLoadOptions {
        shader_host: &shader_host::InProcess,
        deadline: Instant::now() + Duration::from_secs(30),
        cancel: &|| false,
    };
    let mut live = fixture.live(SceneCpuBudget::default(), Some(&options));
    let consumer = live.layers.image(0).unwrap();
    let producer = live.layers.image(1).unwrap();
    assert!(producer < consumer);
    assert!(live.scene.images[consumer].initially_visible);
    assert!(!live.scene.images[producer].initially_visible);
    assert_eq!(live.scene.images[producer].color_blend_mode, Some(2));
    assert_eq!(
        live.scene.validated_draw_order().unwrap(),
        [SceneDraw::Image(consumer), SceneDraw::Image(producer)]
    );
    let ImageEffect::AuthoredPass(pass) = &live.scene.images[consumer].effects[0] else {
        panic!("consumer has an authored effect");
    };
    assert!(
        matches!(pass.textures.get(&1), Some(PassTexture::LayerOutput(read))
        if read.image == producer)
    );
    assert!(matches!(
        live.layers.update(1, &visibility(true), &mut Vec::new()).unwrap(),
        LayerChange::Render(update) if update.image == producer && update.state.visible
    ));
}

#[test]
fn a_required_hidden_texture_source_joins_its_deferred_group() {
    let mut consumer = layer_output_consumer(true);
    consumer["alpha"] = json!({"value": 1.0, "script": SCRIPT});
    let fixture = layer_output_fixture(json!([
        consumer,
        {"id": 7, "name": "Producer", "image": "models/image.json", "parent": 8},
        {"id": 8, "name": "Group", "image": "models/group.json", "visible": false, "size": "20 20"},
    ]));
    write_group(&fixture);
    let options = SceneLoadOptions {
        shader_host: &shader_host::InProcess,
        deadline: Instant::now() + Duration::from_secs(30),
        cancel: &|| false,
    };
    let (mut live, warnings) =
        collect_warnings(|| fixture.live(SceneCpuBudget::default(), Some(&options)));
    assert!(warnings.is_empty(), "{warnings:?}");
    let consumer = live.layers.image(0).unwrap();
    let producer = live.layers.image(1).unwrap();
    let group = live.layers.image(2).unwrap();
    assert!(!live.scene.images[producer].initially_visible);
    assert!(live.scene.layer_output_producers()[producer]);
    assert_eq!(
        live.scene.validated_draw_order().unwrap(),
        [
            SceneDraw::Image(consumer),
            SceneDraw::GroupMember {
                group,
                image: producer
            },
            SceneDraw::Image(group),
        ]
    );

    let mut cascade = Vec::new();
    live.layers
        .update(2, &visibility(true), &mut cascade)
        .unwrap();
    assert!(
        cascade
            .iter()
            .any(|update| update.image == producer && update.state.visible)
    );
}

#[test]
fn a_required_hidden_texture_source_stays_offscreen_without_scripts() {
    let fixture = layer_output_fixture(json!([
        layer_output_consumer(true),
        {"id": 7, "name": "Producer", "image": "models/image.json", "visible": false},
        {"id": 8, "image": "models/image.json"},
    ]));
    let resolved = resolve_project(&fixture.0, &Default::default()).unwrap();
    let options = SceneLoadOptions {
        shader_host: &shader_host::InProcess,
        deadline: Instant::now() + Duration::from_secs(30),
        cancel: &|| false,
    };
    let scene = load_scene_from_resolved_with_options(&resolved, None, &options).unwrap();
    let producers = scene.layer_output_producers();
    let producer = producers.iter().position(|&producer| producer).unwrap();
    assert_eq!(scene.images.len(), 3);
    assert!(
        !scene
            .validated_draw_order()
            .unwrap()
            .contains(&SceneDraw::Image(producer))
    );
}

#[test]
fn bad_hidden_origin_does_not_abort_live_hierarchy() {
    for parent in [None, Some(1)] {
        let fixture = Fixture::new(json!([
            {"id": 1, "name": "Parent", "image": "models/image.json", "origin": "20 10 0",
             "alpha": {"value": 1.0, "script": SCRIPT}},
            {"id": 2, "name": "Child", "image": "models/image.json", "parent": 1,
             "origin": "3 4 0"},
            {"id": 3, "name": "Broken", "image": "models/image.json", "parent": parent,
             "visible": false, "origin": "bad"},
        ]));
        let (live, warnings) = collect_warnings(|| fixture.live(SceneCpuBudget::default(), None));
        assert_eq!(live.scene.images.len(), 2);
        let parent = live.layers.image(0).unwrap();
        let child = live.layers.image(1).unwrap();
        assert_eq!(live.scene.images[parent].origin, [20.0, 10.0, 0.0]);
        assert_eq!(live.scene.images[child].origin, [23.0, 14.0, 0.0]);
        assert_eq!(live.layers.image(2), None);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0]
                .message
                .contains("layer Broken hidden at load was not prepared")
        );
        assert!(warnings[0].message.contains("invalid vector component"));
    }
}

#[test]
fn parent_placement_warning_reported_once_for_many_children() {
    let mut objects: Vec<_> = (1..=5)
        .map(|id| json!({"id": id, "parent": 6, "image": "models/image.json", "origin": "3 4 0"}))
        .collect();
    objects.extend([
        json!({"id": 6, "image": "models/image.json", "scale": "2 2 1",
               "origin": {"user": "missing", "value": "0 0 0"},
               "alpha": {"value": 1.0, "script": SCRIPT}}),
        json!({"id": 7, "parent": 9, "name": "Broken", "image": "models/image.json",
               "angles": "1 0 0"}),
        json!({"id": 8, "parent": 9, "image": "models/image.json"}),
        json!({"id": 9, "image": "models/image.json", "visible": false,
               "origin": {"user": "other_missing", "value": "10 20 0"}}),
    ]);
    let fixture = Fixture::new(json!(objects));
    let (live, warnings) = collect_warnings(|| fixture.live(SceneCpuBudget::default(), None));
    for child in 0..5 {
        let image = &live.scene.images[live.layers.image(child).unwrap()];
        assert!(image.initially_visible);
        assert_eq!(image.origin, [6.0, 8.0, 0.0]);
    }
    assert_eq!(live.layers.image(6), None);
    let hidden = &live.scene.images[live.layers.image(7).unwrap()];
    assert!(!hidden.initially_visible);
    assert_eq!(hidden.origin, [10.0, 20.0, 0.0]);

    let broken = warnings
        .iter()
        .position(|warning| warning.message.contains("layer Broken hidden at load"))
        .unwrap();
    for (key, deferred) in [("missing", false), ("other_missing", true)] {
        let message = format!("user property {key:?} is not defined");
        let matches: Vec<_> = warnings
            .iter()
            .enumerate()
            .filter(|(_, warning)| warning.message.contains(&message))
            .collect();
        assert_eq!(matches.len(), 1, "{warnings:?}");
        assert_eq!(matches[0].0 > broken, deferred, "{warnings:?}");
    }
}

#[test]
fn bad_visible_under_hidden_parent_does_not_abort_live_hierarchy() {
    for group in [false, true] {
        let model = if group {
            "models/group.json"
        } else {
            "models/image.json"
        };
        let mut objects = vec![
            json!({"id": 1, "name": "Visible", "image": "models/image.json",
                "alpha": {"value": 1.0, "script": SCRIPT}}),
            json!({"id": 2, "name": "Parent", "image": "models/image.json", "visible": false}),
            json!({"id": 3, "name": "Broken", "image": model, "parent": 2, "visible": "bad"}),
        ];
        if group {
            objects.push(
                json!({"id": 4, "name": "Member", "image": "models/image.json", "parent": 3}),
            );
        }
        let fixture = Fixture::new(json!(objects));
        if group {
            write_group(&fixture);
        }
        let (live, warnings) = collect_warnings(|| fixture.live(SceneCpuBudget::default(), None));
        assert!(live.layers.image(0).is_some());
        let parent = live.layers.image(1).expect("hidden parent was prepared");
        assert!(!live.scene.images[parent].initially_visible);
        assert_eq!(live.layers.image(2), None);
        if group {
            assert_eq!(live.layers.image(3), None);
        }
        let mut broken = warnings.iter().filter(|warning| {
            warning
                .message
                .contains("layer Broken hidden at load was not prepared")
        });
        let warning = broken.next().expect("bad visibility was diagnosed");
        assert!(warning.message.contains("expected boolean"));
        assert!(broken.next().is_none(), "{warnings:?}");
    }
}

#[test]
fn hidden_cleanup_owner_survives_cancel_or_deadline() {
    #[derive(Debug)]
    struct Cleanup(Arc<AtomicUsize>);

    impl ShaderWorkerCleanup for Cleanup {
        fn retry_retire(&mut self, _: Instant) -> Result<(), CleanupError> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
    }

    struct InterruptedHost {
        expire_at: Option<Instant>,
        cancelled: AtomicBool,
        retries: Arc<AtomicUsize>,
    }

    impl ShaderCompileHost for InterruptedHost {
        fn transact(
            &self,
            request: &CompileRequest,
            _: Instant,
            _: &dyn Fn() -> bool,
        ) -> Result<CompileResponse, ShaderHostError> {
            assert!(
                matches!(request, CompileRequest::Prepare(source) if source.label.contains("effect.json"))
            );
            if let Some(expiry) = self.expire_at {
                std::thread::sleep(expiry.saturating_duration_since(Instant::now()));
            } else {
                self.cancelled.store(true, Ordering::Relaxed);
            }
            Err(ShaderHostError::CleanupUnconfirmed {
                reason: "hidden shader worker still needs retirement".into(),
                cleanup: Box::new(Cleanup(Arc::clone(&self.retries))),
            })
        }
    }

    let fixture = layer_output_fixture(json!([
        layer_output_consumer(false),
        {"id": 7, "image": "models/image.json", "alpha": {"value": 1.0, "script": SCRIPT}},
    ]));
    let resolved = resolve_project(&fixture.0, &Default::default()).unwrap();
    let plan = SceneScriptPlan::read(&resolved, None).unwrap().unwrap();
    let outcome = plan.authored_outcome();
    for expire in [false, true] {
        let deadline = Instant::now() + Duration::from_secs(if expire { 2 } else { 30 });
        let host = InterruptedHost {
            expire_at: expire.then_some(deadline),
            cancelled: AtomicBool::new(false),
            retries: Arc::new(AtomicUsize::new(0)),
        };
        let options = SceneLoadOptions {
            shader_host: &host,
            deadline,
            cancel: &|| host.cancelled.load(Ordering::Relaxed),
        };
        let result = with_scene_shader_prefetch_threads(0, || {
            plan.load_live(
                &resolved,
                None,
                &outcome,
                SceneCpuBudget::default(),
                Some(&options),
            )
        });
        let Err(ContentError::ShaderWorkerCleanupUnconfirmed { mut cleanup, .. }) = result else {
            panic!("hidden preparation must return its cleanup owner (deadline case: {expire})");
        };
        assert_eq!(host.retries.load(Ordering::Relaxed), 0);
        cleanup
            .retry_retire(Instant::now() + Duration::from_secs(1))
            .unwrap();
        assert_eq!(host.retries.load(Ordering::Relaxed), 1);
    }
}

fn write_quad(fixture: &Fixture) {
    fixture.write(
        "quad.json",
        br#"{"passes":[{"material":"materials/quad.json"}]}"#,
    );
    fixture.write(
        "materials/quad.json",
        br#"{"passes":[{"shader":"quad","blending":"normal","combos":{"DIRECTDRAW":1}}]}"#,
    );
    fixture.write(
        "shaders/quad.vert",
        br#"attribute vec3 a_Position;
        attribute vec2 a_TexCoord;
        uniform mat4 g_ModelViewProjectionMatrix;
        uniform vec2 g_Point0; // {"material":"point0","require":{"DIRECTDRAW":0}}
        uniform vec2 g_Point1; // {"material":"point1","require":{"DIRECTDRAW":0}}
        uniform vec2 g_Point2; // {"material":"point2","require":{"DIRECTDRAW":0}}
        uniform vec2 g_Point3; // {"material":"point3","require":{"DIRECTDRAW":0}}
        varying vec3 v_Warp;
        void main() {
            mat3 xform = mat3(vec3(g_Point1 - g_Point0, 0.0),
                              vec3(g_Point3 - g_Point0, 0.0), vec3(g_Point2, 1.0));
            v_Warp = mul(vec3(a_TexCoord, 1.0), inverse(xform));
            gl_Position = mul(vec4(a_Position, 1.0), g_ModelViewProjectionMatrix);
        }"#,
    );
    fixture.write(
        "shaders/quad.frag",
        b"varying vec3 v_Warp; void main() { gl_FragColor = vec4(v_Warp, 1.0); }",
    );
}

#[test]
fn parented_hidden_shape_loads_as_shape() {
    let fixture = layer_output_fixture(json!([
        layer_output_consumer(false),
        {"id": 7, "name": "Quad", "shape": "quad", "parent": 8, "visible": false, "origin": "3 4 0",
         "effects": [{"file": "quad.json", "passes": [{"constantshadervalues": {
             "point0": "0 0", "point1": "1 0", "point2": "1 1", "point3": "0 1"
         }}]}]},
        {"id": 8, "image": "models/image.json", "origin": "20 10 0",
         "alpha": {"value": 1.0, "script": SCRIPT}},
    ]));
    write_quad(&fixture);
    let options = SceneLoadOptions {
        shader_host: &shader_host::InProcess,
        deadline: Instant::now() + Duration::from_secs(30),
        cancel: &|| false,
    };
    let (live, warnings) =
        collect_warnings(|| fixture.live(SceneCpuBudget::default(), Some(&options)));
    assert!(warnings.is_empty(), "{warnings:?}");
    let consumer = live.layers.image(0).expect("hidden consumer was prepared");
    let producer = live.layers.image(1).expect("child shape was prepared");
    let quad = &live.scene.images[producer];
    assert!(quad.mesh.is_some());
    assert!(!quad.initially_visible);
    assert_eq!(quad.origin, [23.0, 14.0, 0.0]);
    let ImageEffect::AuthoredPass(pass) = &live.scene.images[consumer].effects[0] else {
        panic!("consumer has an authored effect");
    };
    assert!(
        matches!(pass.textures.get(&1), Some(PassTexture::LayerOutput(read))
        if read.image == producer)
    );
}

#[test]
fn bad_hidden_alignment_does_not_abort_live_scene() {
    let fixture = Fixture::new(json!([
        {"id": 1, "name": "Visible", "image": "models/image.json",
         "alpha": {"value": 1.0, "script": SCRIPT}},
        {"id": 7, "name": "Quad", "shape": "quad", "visible": false, "alignment": "bad",
         "effects": [{"file": "quad.json", "passes": [{"constantshadervalues": {
             "point0": "0 0", "point1": "1 0", "point2": "1 1", "point3": "0 1"
         }}]}]},
    ]));
    write_quad(&fixture);
    let options = SceneLoadOptions {
        shader_host: &shader_host::InProcess,
        deadline: Instant::now() + Duration::from_secs(30),
        cancel: &|| false,
    };
    let (live, warnings) =
        collect_warnings(|| fixture.live(SceneCpuBudget::default(), Some(&options)));
    assert!(live.layers.image(0).is_some());
    assert_eq!(live.layers.image(1), None);
    assert_eq!(live.scene.images.len(), 1);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0]
            .message
            .contains("layer Quad hidden at load was not prepared")
    );
    assert!(warnings[0].message.contains("image alignment bad"));
}

#[test]
fn hidden_shape_with_hidden_reader_keeps_own_draw() {
    for grouped in [false, true] {
        let mut quad = json!({
            "id": 7, "shape": "quad", "visible": false,
            "effects": [{"file": "quad.json", "passes": [{"constantshadervalues": {
                "point0": "0 0", "point1": "1 0", "point2": "1 1", "point3": "0 1"
            }}]}],
        });
        if grouped {
            quad["parent"] = json!(9);
        }
        let mut objects = vec![
            layer_output_consumer(false),
            quad,
            json!({"id": 8, "image": "models/image.json",
                   "alpha": {"value": 1.0, "script": SCRIPT}}),
        ];
        if grouped {
            objects.push(json!({"id": 9, "image": "models/group.json", "size": "20 20"}));
        }
        let fixture = layer_output_fixture(json!(objects));
        if grouped {
            write_group(&fixture);
        }
        fixture.write(
            "quad.json",
            br#"{"passes":[{"material":"materials/quad.json"}]}"#,
        );
        fixture.write(
            "materials/quad.json",
            br#"{"passes":[{"shader":"quad","blending":"normal","combos":{"DIRECTDRAW":1}}]}"#,
        );
        fixture.write(
            "shaders/quad.vert",
            br#"attribute vec3 a_Position;
                attribute vec2 a_TexCoord;
                uniform mat4 g_ModelViewProjectionMatrix;
                uniform vec2 g_Point0; // {"material":"point0","require":{"DIRECTDRAW":0}}
                uniform vec2 g_Point1; // {"material":"point1","require":{"DIRECTDRAW":0}}
                uniform vec2 g_Point2; // {"material":"point2","require":{"DIRECTDRAW":0}}
                uniform vec2 g_Point3; // {"material":"point3","require":{"DIRECTDRAW":0}}
                varying vec3 v_Warp;
                void main() {
                    mat3 xform = mat3(vec3(g_Point1 - g_Point0, 0.0),
                                      vec3(g_Point3 - g_Point0, 0.0), vec3(g_Point2, 1.0));
                    v_Warp = mul(vec3(a_TexCoord, 1.0), inverse(xform));
                    gl_Position = mul(vec4(a_Position, 1.0), g_ModelViewProjectionMatrix);
                }"#,
        );
        fixture.write(
            "shaders/quad.frag",
            b"varying vec3 v_Warp; void main() { gl_FragColor = vec4(v_Warp, 1.0); }",
        );
        let options = SceneLoadOptions {
            shader_host: &shader_host::InProcess,
            deadline: Instant::now() + Duration::from_secs(30),
            cancel: &|| false,
        };
        let mut live = fixture.live(SceneCpuBudget::default(), Some(&options));
        let reader = live.layers.image(0).expect("hidden reader was prepared");
        let image = live.layers.image(1).expect("hidden shape was prepared");
        let visible = live.layers.image(2).unwrap();
        assert!(!live.scene.images[image].initially_visible);
        assert!(!live.scene.images[reader].initially_visible);
        assert!(live.scene.layer_output_producers()[image]);

        let expected = if grouped {
            let group = live.layers.image(3).unwrap();
            vec![
                SceneDraw::Image(reader),
                SceneDraw::Image(visible),
                SceneDraw::GroupMember { group, image },
                SceneDraw::Image(group),
            ]
        } else {
            vec![
                SceneDraw::Image(reader),
                SceneDraw::Image(image),
                SceneDraw::Image(visible),
            ]
        };
        assert_eq!(live.scene.validated_draw_order().unwrap(), expected);

        let mut cascade = Vec::new();
        assert!(matches!(
            live.layers.update(1, &visibility(true), &mut cascade).unwrap(),
            LayerChange::Render(update) if update.image == image && update.state.visible
        ));
        assert!(cascade.is_empty());
        assert!(
            live.layers
                .states()
                .any(|(index, state)| index == reader && !state.visible)
        );
    }
}

#[test]
fn successful_hidden_load_publishes_its_asset_warning_once() {
    let hidden = |id, name, angles| {
        json!({"id": id, "name": name, "image": "models/hidden.json",
               "visible": false, "angles": angles})
    };
    for successful_layers in [false, true] {
        let mut objects = vec![
            json!({"id": 1, "image": "models/image.json",
                   "alpha": {"value": 1.0, "script": SCRIPT}}),
            hidden(2, "Broken", "1 0 0"),
        ];
        if successful_layers {
            objects.extend([
                hidden(3, "Hidden", "0 0 0"),
                hidden(4, "AlsoBroken", "1 0 0"),
                hidden(5, "Shared", "0 0 0"),
            ]);
        }
        let fixture = Fixture::new(json!(objects));
        fixture.write(
            "models/hidden.json",
            br#"{"material":"materials/hidden.json"}"#,
        );
        fixture.write(
            "materials/hidden.json",
            br#"{"passes":[{"shader":"genericimage2","textures":["white"]}],
                 "unused":{"value":1,"animation":{}}}"#,
        );
        let (live, warnings) = collect_warnings(|| fixture.live(SceneCpuBudget::default(), None));
        assert_eq!(live.layers.image(1), None);
        assert_eq!(
            warnings.len(),
            if successful_layers { 3 } else { 1 },
            "{warnings:?}"
        );
        assert_eq!(warnings[0].asset, "scene.json");
        assert!(
            warnings[0]
                .message
                .contains("layer Broken hidden at load was not prepared")
        );
        assert!(warnings[0].message.contains("3D image rotation"));
        assert!(warnings[0].message.ends_with("it cannot be shown live"));
        if successful_layers {
            assert_eq!(live.layers.image(3), None);
            for layer in [2, 4] {
                let image = live.layers.image(layer).expect("hidden image was prepared");
                assert!(!live.scene.images[image].initially_visible);
            }
            assert_eq!(warnings[1].asset, "materials/hidden.json");
            assert_eq!(
                warnings[1].message,
                "keyframe animation not supported for unused; using value"
            );
            assert_eq!(warnings[2].asset, "scene.json");
            assert!(
                warnings[2]
                    .message
                    .contains("layer AlsoBroken hidden at load was not prepared")
            );
        }
    }
}

#[test]
fn hidden_media_fallback_is_deduplicated_only_after_success() {
    let media = json!([{"type": "system", "name": "$mediaHiddenWarningTest"}]);
    let fixture = Fixture::new(json!([
        {"id": 1, "image": "models/image.json", "alpha": {"value": 1.0, "script": SCRIPT}},
        {"id": 2, "name": "Broken", "image": "models/image.json", "visible": false,
         "angles": "1 0 0", "instance": {"usertextures": media}},
        {"id": 3, "image": "models/image.json", "visible": false,
         "instance": {"usertextures": media}},
    ]));
    for first_load in [true, false] {
        let (live, warnings) = collect_warnings(|| fixture.live(SceneCpuBudget::default(), None));
        assert_eq!(live.layers.image(1), None);
        assert!(live.layers.image(2).is_some());
        assert_eq!(
            warnings.len(),
            if first_load { 2 } else { 1 },
            "{warnings:?}"
        );
        assert_eq!(warnings[0].asset, "scene.json");
        assert!(
            warnings[0]
                .message
                .contains("layer Broken hidden at load was not prepared")
        );
        if first_load {
            assert_eq!(warnings[1].asset, "$mediaHiddenWarningTest");
            assert_eq!(
                warnings[1].message,
                "media integration unavailable; showing the authored texture white in slot 0"
            );
        }
    }
}
