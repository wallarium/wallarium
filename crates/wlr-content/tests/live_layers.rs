//! Live SceneScript bindings: post-init outcome baked into the load, later
//! cumulative changes turned into image states (synthetic project, no GPU).
#[path = "support/shader_host.rs"]
mod shader_host;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use wlr_content::{
    ImageLayerState, ImageProperty, LayerChange, LiveScene, SceneCpuBudget, SceneLoadOptions,
    SceneScriptPlan,
};
use wlr_script_protocol::{CreatedLayer, LayerChanges, LayerOutcome, SceneOutcome};

static NEXT: AtomicU64 = AtomicU64::new(0);
const UPDATE: &str = "export function update(v){return v}";

struct Fixture(PathBuf);
impl Fixture {
    fn new(objects: Value) -> Self {
        let root = std::env::temp_dir().join(format!(
            "wlr-live-layers-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        for dir in ["models", "materials", "shaders"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let f = Self(root);
        f.write(
            "shaders/genericimage2.vert",
            include_bytes!("../src/shader/reference/genericimage2.vert"),
        );
        f.write(
            "shaders/genericimage2.frag",
            include_bytes!("../src/shader/reference/genericimage2.frag"),
        );
        f.write(
            "font.ttf",
            include_bytes!("../../../fixtures/fonts/dejavu-sans/DejaVuSans.ttf"),
        );
        f.write(
            "project.json",
            br#"{"type":"scene","title":"live","file":"scene.json"}"#,
        );
        f.write("models/sq.json", br#"{"material":"materials/sq.json"}"#);
        f.write(
            "materials/sq.json",
            br#"{"passes":[{"shader":"genericimage2","blending":"translucent","textures":["white"]}]}"#,
        );
        f.write("materials/white.tex", &white_tex());
        f.write(
            "scene.json",
            &serde_json::to_vec(&json!({
                "general": {"orthogonalprojection": {"width": 100, "height": 50}},
                "objects": objects
            }))
            .unwrap(),
        );
        f
    }
    fn write(&self, name: &str, data: &[u8]) {
        std::fs::write(self.0.join(name), data).unwrap();
    }
    fn path(&self) -> &Path {
        &self.0
    }
    fn load(&self, outcome: impl FnOnce(&SceneScriptPlan) -> SceneOutcome) -> LiveScene {
        let resolved =
            wlr_content::resolve_project(self.path(), &std::collections::BTreeMap::new()).unwrap();
        let plan = SceneScriptPlan::read(&resolved, None).unwrap().unwrap();
        let outcome = outcome(&plan);
        plan.load_live(&resolved, None, &outcome, SceneCpuBudget::default(), None)
            .unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn white_tex() -> Vec<u8> {
    rgba_tex(2, 2)
}

fn rgba_tex(width: u32, height: u32) -> Vec<u8> {
    let bytes = width * height * 4;
    let mut out = b"TEXV0005\0TEXI0001\0".to_vec();
    for n in [0u32, 2, width, height, width, height, 0] {
        out.extend_from_slice(&n.to_le_bytes());
    }
    out.extend_from_slice(b"TEXB0001\0");
    for n in [1u32, 1, width, height, bytes] {
        out.extend_from_slice(&n.to_le_bytes());
    }
    out.resize(out.len() + bytes as usize, 255);
    out
}

/// The text raster of a layer source, with or without an effect chain.
fn text_pixels(source: &wlr_content::ImageSource) -> wlr_content::DecodedImage {
    match source {
        wlr_content::ImageSource::Texture(raster) => raster.clone(),
        wlr_content::ImageSource::TextureWithInfo { image, .. } => wlr_content::DecodedImage {
            width: image.width,
            height: image.height,
            rgba: image.bytes.clone(),
        },
        other => panic!("not a text raster: {other:?}"),
    }
}

/// The first image's text as a new renderer would get it, checking that the
/// scene keeps its loaded picture.
fn reconnected_text(
    live: &mut LiveScene,
) -> Result<wlr_content::DecodedImage, wlr_content::ContentError> {
    let loaded = text_pixels(&live.scene.images[0].source);
    let shown = live
        .layers
        .with_applied_text(&mut live.scene, |scene, mut errors| {
            errors
                .remove(&0)
                .map_or_else(|| Ok(text_pixels(&scene.images[0].source)), Err)
        });
    assert_eq!(text_pixels(&live.scene.images[0].source), loaded);
    shown
}

fn render(change: LayerChange) -> wlr_content::LiveLayerUpdate {
    match change {
        LayerChange::Render(update) => update,
        other => panic!("expected a render update, got {other:?}"),
    }
}

#[test]
fn live_image_origin_animation_plays_with_an_empty_script() {
    let fixture = Fixture::new(json!([
        {"id":1,"image":"models/sq.json","origin":{
            "value":"10 20 0",
            "script":"",
            "animation":{
                "c0":[{"frame":0,"value":10},{"frame":1,"value":30}],
                "options":{"fps":1,"length":1,"mode":"single"}
            }
        }},
        {"id":2,"image":"models/sq.json","visible":{"value":true,"script":UPDATE}}
    ]));
    let live = fixture.load(SceneScriptPlan::authored_outcome);

    let [binding] = live.scene.property_animations.as_slice() else {
        panic!("expected one animated image");
    };
    assert_eq!(live.layers.image(0), Some(binding.image));
    let [animation] = binding.animations.properties.as_slice() else {
        panic!("expected one animated property");
    };
    assert_eq!(animation.property(), ImageProperty::Origin);

    let (_, initial) = live
        .layers
        .states()
        .find(|(image, _)| *image == binding.image)
        .expect("animated image has an initial live state");
    let mut state = initial.clone();
    animation.apply(0.0, binding.animations.anchor, &mut state);
    assert_eq!(state.origin, [10.0, 20.0, 0.0]);
    animation.apply(1.0, binding.animations.anchor, &mut state);
    assert_eq!(state.origin, [30.0, 20.0, 0.0]);
}

#[test]
fn image_changes_become_state_with_alignment_and_clamped_colour() {
    let fixture = Fixture::new(json!([
        {"image":"models/sq.json","size":"10 4","origin":{"value":"20 10 0","script":UPDATE},
         "alignment":"left"}
    ]));
    let mut live = fixture.load(SceneScriptPlan::authored_outcome);
    let loaded = live.scene.images[0].origin;
    assert_eq!(
        loaded,
        [25.0, 10.0, 0.0],
        "left alignment shifts by half width"
    );
    assert!(matches!(
        live.layers
            .update(0, &LayerChanges::default(), &mut Vec::new())
            .unwrap(),
        LayerChange::Unchanged
    ));
    let changes = LayerChanges {
        origin: Some([40.0, 20.0, 0.0]),
        scale: Some([2.0, 1.0, 1.0]),
        angles: Some([0.0, 0.0, 0.5]),
        color: Some([2.0, 0.5, -1.0]),
        alpha: Some(0.25),
        ..LayerChanges::default()
    };
    let update = render(live.layers.update(0, &changes, &mut Vec::new()).unwrap());
    assert_eq!(update.image, 0);
    assert!(update.texture.is_none());
    assert_eq!(update.state.origin, [50.0, 20.0, 0.0]);
    assert_eq!(update.state.size, [10.0, 4.0]);
    assert_eq!(update.state.scale, [2.0, 1.0, 1.0]);
    assert_eq!(update.state.angles, [0.0, 0.0, 0.5]);
    assert_eq!(update.state.color, [1.0, 0.5, 0.0, 0.25]);
    assert!(update.state.visible);
    // The same cumulative changes again: nothing to do.
    assert!(matches!(
        live.layers.update(0, &changes, &mut Vec::new()).unwrap(),
        LayerChange::Unchanged
    ));
    let hidden = LayerChanges {
        visible: Some(false),
        ..changes
    };
    assert!(
        !render(live.layers.update(0, &hidden, &mut Vec::new()).unwrap())
            .state
            .visible
    );
}

#[test]
fn fullscreen_snapshots_keep_the_loaded_placement_through_live_updates() {
    let fixture = Fixture::new(json!([
        {"id":1,"image":"models/sq.json","origin":{"value":"30 15 0","script":UPDATE}},
        {"id":2,"image":"models/fullscreen.json","alignment":"bottom",
         "visible":{"value":true,"script":UPDATE}},
        {"id":3,"parent":1,"image":"models/fullscreen.json","alignment":"bottom",
         "scale":{"value":"1 1 1","script":"export function update(v) { thisLayer.origin = new Vec3(10, 20, 0); return new Vec3(2, 3, 1); }"}}
    ]));
    fixture.write(
        "models/fullscreen.json",
        br#"{"material":"materials/fullscreen.json","fullscreen":true,"passthrough":true}"#,
    );
    fixture.write(
        "materials/fullscreen.json",
        br#"{"passes":[{"shader":"fullscreen","blending":"translucent","textures":["_rt_FullFrameBuffer"]}]}"#,
    );
    fixture.write("shaders/fullscreen.vert", b"attribute vec3 a_Position;attribute vec2 a_TexCoord;varying vec2 uv;void main(){gl_Position=vec4(a_Position,1.0);uv=a_TexCoord;}");
    fixture.write("shaders/fullscreen.frag", b"uniform sampler2D g_Texture0;varying vec2 uv;void main(){gl_FragColor=texSample2D(g_Texture0,uv);}");
    let resolved = wlr_content::resolve_project(fixture.path(), &Default::default()).unwrap();
    let plan = SceneScriptPlan::read(&resolved, None).unwrap().unwrap();
    let options = SceneLoadOptions {
        shader_host: &shader_host::InProcess,
        deadline: Instant::now() + Duration::from_secs(30),
        cancel: &|| false,
    };
    let mut live = plan
        .load_live(
            &resolved,
            None,
            &plan.authored_outcome(),
            SceneCpuBudget::default(),
            Some(&options),
        )
        .unwrap();

    let loaded_state = |layer| {
        let index = live.layers.image(layer).unwrap();
        let image = &live.scene.images[index];
        assert_eq!(image.origin, [50., 25., 0.]);
        assert_eq!(image.size, [100., 50.]);
        assert_eq!(image.scale, [1.; 3]);
        assert_eq!(image.angles, [0.; 3]);
        let expected = ImageLayerState {
            pivot: image.pivot,
            origin: image.origin,
            size: image.size,
            scale: image.scale,
            angles: image.angles,
            color: image.color,
            visible: true,
        };
        let (_, state) = live.layers.states().find(|(i, _)| *i == index).unwrap();
        assert_eq!(*state, expected, "initial live state of layer {layer}");
        (index, expected)
    };
    let (root, root_state) = loaded_state(1);
    let (child, child_state) = loaded_state(2);

    let mut cascade = Vec::new();
    let appearance = LayerChanges {
        color: Some([0.25, 0.5, 0.75]),
        alpha: Some(0.5),
        visible: Some(false),
        ..LayerChanges::default()
    };
    let update = render(live.layers.update(1, &appearance, &mut cascade).unwrap());
    assert_eq!(update.image, root);
    assert_eq!(
        update.state,
        ImageLayerState {
            color: [0.25, 0.5, 0.75, 0.5],
            visible: false,
            ..root_state
        }
    );

    let child_transform = LayerChanges {
        origin: Some([10., 20., 0.]),
        scale: Some([2., 3., 1.]),
        angles: Some([0., 0., 0.5]),
        ..LayerChanges::default()
    };
    assert!(matches!(
        live.layers
            .update(2, &child_transform, &mut cascade)
            .unwrap(),
        LayerChange::Unchanged
    ));
    let parent_change = LayerChanges {
        origin: Some([5., 10., 0.]),
        scale: Some([3., 2., 1.]),
        angles: Some([0., 0., 1.]),
        ..LayerChanges::default()
    };
    render(live.layers.update(0, &parent_change, &mut cascade).unwrap());
    assert!(
        cascade.is_empty(),
        "the parent's transform cannot move the frame"
    );

    let hide_parent = LayerChanges {
        visible: Some(false),
        ..parent_change
    };
    render(live.layers.update(0, &hide_parent, &mut cascade).unwrap());
    let [update] = cascade.as_slice() else {
        panic!("expected one child visibility update, got {cascade:?}");
    };
    assert_eq!(update.image, child);
    assert_eq!(
        update.state,
        ImageLayerState {
            visible: false,
            ..child_state
        }
    );
}

#[test]
fn init_outcome_is_baked_and_layers_without_images_are_not_drawn() {
    let fixture = Fixture::new(json!([
        {"image":"models/sq.json","size":"4 4","origin":"10 10 0",
         "visible":{"value":true,"script":UPDATE}},
        {"image":"models/missing.json","size":"4 4","origin":"30 10 0","visible":false}
    ]));
    let live = fixture.load(|plan| {
        let mut outcome = plan.authored_outcome();
        outcome.layers[0].changes.origin = Some([12.0, 10.0, 0.0]);
        outcome.layers.push(LayerOutcome {
            created: Some(CreatedLayer {
                asset: "models/sq.json".into(),
                workshop: None,
                template: None,
            }),
            destroyed: false,
            changes: LayerChanges {
                origin: Some([60.0, 10.0, 0.0]),
                ..LayerChanges::default()
            },
        });
        outcome.order = vec![2, 0, 1];
        outcome
    });
    let mut layers = live.layers;
    assert_eq!(
        live.scene.images.len(),
        2,
        "missing model cannot be prepared"
    );
    // Created layer drawn first (order), authored layer second.
    assert_eq!(layers.image(2), Some(0));
    assert_eq!(layers.image(0), Some(1));
    assert_eq!(layers.image(1), None);
    assert_eq!(live.scene.images[1].origin, [12.0, 10.0, 0.0]);
    assert_eq!(live.scene.images[0].origin, [60.0, 10.0, 0.0]);
    assert!(matches!(
        layers
            .update(
                1,
                &LayerChanges {
                    visible: Some(true),
                    ..LayerChanges::default()
                },
                &mut Vec::new(),
            )
            .unwrap(),
        LayerChange::NotDrawn
    ));
    let moved = render(
        layers
            .update(
                2,
                &LayerChanges {
                    origin: Some([70.0, 10.0, 0.0]),
                    ..LayerChanges::default()
                },
                &mut Vec::new(),
            )
            .unwrap(),
    );
    assert_eq!((moved.image, moved.state.origin), (0, [70.0, 10.0, 0.0]));
}

#[test]
fn text_is_rasterized_only_when_the_string_changes() {
    let fixture = Fixture::new(json!([
        {"text":{"value":"12:00","script":UPDATE},"font":"font.ttf","pointsize":16,
         "origin":"50 25 0"}
    ]));
    let mut live = fixture.load(SceneScriptPlan::authored_outcome);
    let loaded = live.scene.images[0].size;
    let moved = render(
        live.layers
            .update(
                0,
                &LayerChanges {
                    origin: Some([60.0, 25.0, 0.0]),
                    ..LayerChanges::default()
                },
                &mut Vec::new(),
            )
            .unwrap(),
    );
    assert!(moved.texture.is_none(), "a move does not rasterize");
    assert_eq!(moved.state.size, loaded);
    let offset = live.scene.images[0].origin[0] - 50.0;
    assert!((moved.state.origin[0] - (60.0 + offset)).abs() < 1e-3);
    let longer = LayerChanges {
        origin: Some([60.0, 25.0, 0.0]),
        text: Some("12:00:59".into()),
        ..LayerChanges::default()
    };
    let rebuilt = render(live.layers.update(0, &longer, &mut Vec::new()).unwrap());
    let pixels = rebuilt.texture.as_ref().expect("new string, new raster");
    assert!(pixels.width > loaded[0] as u32);
    assert_eq!(
        rebuilt.state.size,
        [pixels.width as f32, pixels.height as f32]
    );
    assert!(matches!(
        live.layers.update(0, &longer, &mut Vec::new()).unwrap(),
        LayerChange::Unchanged
    ));
    // Restore rasterizes the last acknowledged string, including its placement.
    let pixels = pixels.clone();
    let applied = rebuilt.state.clone();
    live.layers.acknowledge(rebuilt);
    assert_eq!(live.layers.states().next().unwrap(), (0, &applied));
    assert_eq!(reconnected_text(&mut live).unwrap(), pixels);
    let empty = LayerChanges {
        text: Some(String::new()),
        ..longer
    };
    let hidden = render(live.layers.update(0, &empty, &mut Vec::new()).unwrap());
    assert!(hidden.texture.is_none() && !hidden.state.visible);
}

#[test]
fn text_pointsize_rebuilds_the_raster_and_is_restored_after_acknowledgement() {
    let fixture = Fixture::new(json!([
        {"text":{"value":"12:00","script":UPDATE},"font":"font.ttf","pointsize":16}
    ]));
    let mut live = fixture.load(SceneScriptPlan::authored_outcome);
    let loaded = live.scene.images[0].source.extent();
    let larger = LayerChanges {
        pointsize: Some(32.0),
        ..LayerChanges::default()
    };
    let mut resized = render(live.layers.update(0, &larger, &mut Vec::new()).unwrap());
    let pixels = resized.texture.take().expect("same string at a new size");
    let sides = [pixels.width, pixels.height];
    for (before, after) in loaded.into_iter().zip(sides) {
        let ratio = f64::from(after) / f64::from(before);
        assert!((1.9..=2.1).contains(&ratio), "{before} -> {after}");
    }
    assert_eq!(resized.state.size, sides.map(|side| side as f32));
    live.layers.acknowledge(resized);

    // The input is cumulative: this update moves the layer at the same size.
    let moved = LayerChanges {
        origin: Some([70.0, 30.0, 0.0]),
        ..larger
    };
    let update = render(live.layers.update(0, &moved, &mut Vec::new()).unwrap());
    assert!(update.texture.is_none());
    assert_eq!(update.state.size, sides.map(|side| side as f32));
    live.layers.acknowledge(update);
    assert_eq!(reconnected_text(&mut live).unwrap(), pixels);

    let hidden = LayerChanges {
        text: Some(String::new()),
        pointsize: Some(24.0),
        ..moved
    };
    let update = render(live.layers.update(0, &hidden, &mut Vec::new()).unwrap());
    assert!(update.texture.is_none() && !update.state.visible);
    live.layers.acknowledge(update);
    let shown = LayerChanges {
        text: Some("12:00".into()),
        ..hidden
    };
    let update = render(live.layers.update(0, &shown, &mut Vec::new()).unwrap());
    let loaded_at_24 = fixture.load(|plan| {
        let mut outcome = plan.authored_outcome();
        outcome.layers[0].changes.pointsize = Some(24.0);
        outcome
    });
    assert!(update.state.visible);
    assert_eq!(
        update.texture.as_ref(),
        loaded_at_24.scene.images[0].source.as_texture()
    );
}

#[test]
fn pointsize_property_script_drives_the_raster() {
    let fixture = Fixture::new(json!([
        {"text":"12:00","font":"font.ttf","pointsize":{"value":16,"script":UPDATE}}
    ]));
    let mut live = fixture.load(|plan| {
        let setup = plan.setup(0);
        assert_eq!(setup.programs.len(), 1);
        assert_eq!(
            serde_json::to_value(setup.programs[0].binding).unwrap(),
            json!("pointsize")
        );
        let mut outcome = plan.authored_outcome();
        outcome.layers[0].changes.pointsize = Some(24.0);
        outcome
    });
    let directly_loaded = |pointsize| {
        let authored = Fixture::new(json!([
            {"text":"12:00","font":"font.ttf","pointsize":pointsize}
        ]));
        wlr_content::load_scene(authored.path(), None).unwrap()
    };
    let at_init = directly_loaded(24);
    let initial_texture = live.scene.images[0].source.as_texture().unwrap();
    assert_eq!(Some(initial_texture), at_init.images[0].source.as_texture());

    let changes = LayerChanges {
        pointsize: Some(32.0),
        ..LayerChanges::default()
    };
    let update = render(live.layers.update(0, &changes, &mut Vec::new()).unwrap());
    let at_update = directly_loaded(32);
    let pixels = update.texture.as_ref().expect("raster at 32 pt");
    assert_eq!(Some(pixels), at_update.images[0].source.as_texture());
    assert_eq!(
        update.state.size,
        [pixels.width as f32, pixels.height as f32]
    );
    assert!(update.state.visible);
}

#[test]
fn failed_text_size_does_not_poison_same_string() {
    let fixture = Fixture::new(json!([
        {"text":{"value":"12:00","script":UPDATE},"font":"font.ttf","pointsize":15}
    ]));
    let mut live = fixture.load(SceneScriptPlan::authored_outcome);
    let mut changes = LayerChanges {
        pointsize: Some(300.0),
        ..LayerChanges::default()
    };
    let mut cascade = Vec::new();
    assert!(matches!(
        live.layers.update(0, &changes, &mut cascade).unwrap(),
        LayerChange::TextFailed { update: None, .. }
    ));
    assert!(matches!(
        live.layers.update(0, &changes, &mut cascade).unwrap(),
        LayerChange::Unchanged
    ));

    changes.pointsize = Some(24.0);
    let update = render(live.layers.update(0, &changes, &mut cascade).unwrap());
    let loaded_at_24 = fixture.load(|plan| {
        let mut outcome = plan.authored_outcome();
        outcome.layers[0].changes.pointsize = Some(24.0);
        outcome
    });
    assert_eq!(
        update.texture.as_ref().expect("new raster at 24 pt"),
        loaded_at_24.scene.images[0].source.as_texture().unwrap()
    );
}

#[test]
fn undrawable_init_pointsize_keeps_authored_text_and_other_layers() {
    let fixture = Fixture::new(json!([
        {"name":"Clock","text":{"value":"I","script":UPDATE},"font":"font.ttf","pointsize":16,
         "effects":[{"file":"unused.json","visible":false}]},
        {"text":"I","font":"font.ttf","pointsize":16,"padding":225},
        {"image":"models/sq.json","origin":{"value":"10 20 0","script":UPDATE}}
    ]));
    let resolved = wlr_content::resolve_project(fixture.path(), &Default::default()).unwrap();
    let plan = SceneScriptPlan::read(&resolved, None).unwrap().unwrap();
    let budget = SceneCpuBudget::from_mib(1).unwrap();
    let load = |outcome: &SceneOutcome| plan.load_live(&resolved, None, outcome, budget, None);
    let authored = load(&plan.authored_outcome()).unwrap();
    let [authored_text, other, _] = authored.scene.images.as_slice() else {
        panic!("all three authored layers must draw");
    };
    let authored_texture = authored_text.source.as_texture().unwrap();
    let other_texture = other.source.as_texture().unwrap();
    let expected_draws = [
        wlr_content::SceneDraw::Image(0),
        wlr_content::SceneDraw::Image(1),
        wlr_content::SceneDraw::Image(2),
    ];

    // 300 pt fails rasterization. At 100 pt the raster fits, but its live canvas
    // exceeds the budget. The padded second layer needs the discarded raster's budget.
    for (written, reason) in [
        (300.0, "size must be finite in 1..1024 pixels per em"),
        (100.0, "scene text image budget exceeded"),
    ] {
        let mut outcome = plan.authored_outcome();
        outcome.layers[0].changes.pointsize = Some(written);
        let (result, warnings) = wlr_content::collect_warnings(|| load(&outcome));
        let mut live = result.unwrap_or_else(|error| panic!("init pointsize {written}: {error}"));
        assert_eq!(
            live.scene.draw_order.as_deref(),
            Some(expected_draws.as_slice())
        );
        assert_eq!(
            live.scene.images[0].source.as_texture(),
            Some(authored_texture)
        );
        assert_eq!(
            live.scene.images[1].source.as_texture(),
            Some(other_texture)
        );
        let [warning] = warnings.as_slice() else {
            panic!("expected one pointsize warning, got {warnings:?}");
        };
        assert!(
            warning
                .message
                .contains(&format!("init pointsize {written} of layer \"Clock\""))
                && warning.message.contains(reason),
            "{warning:?}"
        );
        assert!(matches!(
            live.layers
                .update(0, &outcome.layers[0].changes, &mut Vec::new())
                .unwrap(),
            LayerChange::Unchanged
        ));
        let next_frame = LayerChanges {
            origin: Some([30.0, 20.0, 0.0]),
            ..LayerChanges::default()
        };
        let moved = render(live.layers.update(2, &next_frame, &mut Vec::new()).unwrap());
        assert_eq!(moved.image, 2);
        assert_eq!(moved.state.origin, [30.0, 20.0, 0.0]);
        let smaller = LayerChanges {
            pointsize: Some(14.0),
            ..LayerChanges::default()
        };
        let update = render(live.layers.update(0, &smaller, &mut Vec::new()).unwrap());
        assert!(update.texture.is_some(), "a later size change rasterizes");
    }
}

#[test]
fn text_pointsize_rebuilds_numeric_and_fallback_text() {
    let fixture = Fixture::new(json!([
        {"text":{"value":42,"script":UPDATE},"font":"font.ttf","pointsize":16},
        {"text":{"user":"heading","value":"Fallback"},"font":"font.ttf","pointsize":16}
    ]));
    fixture.write(
        "project.json",
        br#"{"type":"scene","file":"scene.json","general":{"properties":{"heading":{"type":"text","text":"Heading","value":false}}}}"#,
    );
    let (mut live, warnings) =
        wlr_content::collect_warnings(|| fixture.load(SceneScriptPlan::authored_outcome));
    assert_eq!(
        warnings
            .iter()
            .filter(|warning| warning.message.contains("drawing the scene text"))
            .count(),
        1,
        "{warnings:?}"
    );
    let changes = LayerChanges {
        pointsize: Some(24.0),
        ..LayerChanges::default()
    };
    let loaded_at_24 = fixture.load(|plan| {
        let mut outcome = plan.authored_outcome();
        for layer in &mut outcome.layers {
            layer.changes.pointsize = changes.pointsize;
        }
        outcome
    });

    for (layer, expected) in loaded_at_24.scene.images.iter().enumerate() {
        let change = live
            .layers
            .update(layer, &changes, &mut Vec::new())
            .unwrap();
        let update = render(change);
        assert!(update.state.visible, "text layer {layer}");
        assert_eq!(
            update.texture.as_ref(),
            expected.source.as_texture(),
            "text layer {layer}"
        );
    }
}

#[test]
fn text_pointsize_grows_the_effect_canvas_and_replays_the_applied_size() {
    let fixture = Fixture::new(json!([{
        "text":{"value":"12:00","script":UPDATE},"font":"font.ttf","pointsize":12,
        "effects":[{"file":"unused.json","visible":false}]
    }]));
    let mut live = fixture.load(SceneScriptPlan::authored_outcome);
    let before = live.scene.images[0].source.extent();
    let larger = LayerChanges {
        pointsize: Some(36.0),
        ..LayerChanges::default()
    };
    let mut update = render(live.layers.update(0, &larger, &mut Vec::new()).unwrap());
    let grown = update.canvas.expect("larger text requires a larger canvas");
    let pixels = update.texture.take().unwrap();
    assert!(grown.into_iter().zip(before).all(|(now, old)| now > old));
    assert_eq!(grown, [pixels.width, pixels.height]);
    assert_eq!(update.state.origin, live.scene.images[0].origin);
    live.layers.acknowledge(update);

    let smaller = LayerChanges {
        pointsize: Some(12.0),
        ..larger
    };
    let pending = render(live.layers.update(0, &smaller, &mut Vec::new()).unwrap());
    assert_eq!(pending.canvas, Some(grown), "smaller text keeps the canvas");
    assert_eq!(reconnected_text(&mut live).unwrap(), pixels);
}

#[test]
fn growing_text_does_not_compete_with_loaded_pictures() {
    let fixture = Fixture::new(json!([
        {
            "text":{"value":"12:00","script":UPDATE},"font":"font.ttf","pointsize":12,
            "effects":[{"file":"unused.json","visible":false}]
        },
        {"image":"models/big.json","visible":false}
    ]));
    fixture.write("models/big.json", br#"{"material":"materials/big.json"}"#);
    fixture.write(
        "materials/big.json",
        br#"{"passes":[{"shader":"genericimage2","blending":"translucent","textures":["big"]}]}"#,
    );
    fixture.write("materials/big.tex", &rgba_tex(1000, 900));
    let resolved =
        wlr_content::resolve_project(fixture.path(), &std::collections::BTreeMap::new()).unwrap();
    let plan = SceneScriptPlan::read(&resolved, None).unwrap().unwrap();
    let outcome = plan.authored_outcome();
    // The hidden picture leaves less than the grown text takes. Its pixels go to
    // the GPU, so the budget of loaded pictures does not limit them.
    let budget = SceneCpuBudget::from_mib(4).unwrap();
    let mut live = plan
        .load_live(&resolved, None, &outcome, budget, None)
        .unwrap();
    let larger = LayerChanges {
        pointsize: Some(72.0),
        ..LayerChanges::default()
    };
    let update = render(live.layers.update(0, &larger, &mut Vec::new()).unwrap());
    assert!(update.canvas.is_some());
    assert_eq!(live.scene.images.len(), 2);
}

#[test]
fn left_aligned_text_changed_at_zero_x_scale_keeps_its_local_ink_position() {
    for angle in [0.0, 0.6] {
        let object = json!({
            "text":{"value":"I","script":UPDATE}, "font":"font.ttf", "pointsize":12,
            "origin":"50 25 0", "horizontalalign":"left", "angles":[0,0,angle],
            "scale":[0,1,1]
        });
        let fixture = Fixture::new(json!([object.clone()]));
        let mut live = fixture.load(SceneScriptPlan::authored_outcome);
        let collapsed = LayerChanges {
            text: Some("Wide".into()),
            ..LayerChanges::default()
        };
        let rebuilt = render(live.layers.update(0, &collapsed, &mut Vec::new()).unwrap());
        assert_eq!(rebuilt.state.scale[0], 0.0);
        let expanded = LayerChanges {
            scale: Some([1.0; 3]),
            ..collapsed
        };
        let expanded = render(live.layers.update(0, &expanded, &mut Vec::new()).unwrap());
        assert!(expanded.texture.is_none());

        let mut direct = object;
        direct["text"]["value"] = json!("Wide");
        direct["scale"] = json!([1, 1, 1]);
        let direct = Fixture::new(json!([direct])).load(SceneScriptPlan::authored_outcome);
        let image = &direct.scene.images[0];
        assert_eq!(rebuilt.texture.as_ref(), image.source.as_texture());
        assert_eq!(expanded.state.size, image.size);
        for axis in 0..2 {
            assert!(
                (expanded.state.origin[axis] - image.origin[axis]).abs() < 1e-4,
                "angle {angle}: {:?} != {:?}",
                expanded.state.origin,
                image.origin
            );
        }
    }
}

#[test]
fn spaced_day_grows_about_its_loaded_centre_and_restores_the_applied_canvas() {
    for alignment in ["center", "left", "right"] {
        let text = json!({
            "text":{"value":"T U E S D A Y","script":UPDATE},
            "font":"font.ttf","pointsize":32,"padding":8,
            "origin":"50 25 0","horizontalalign":alignment
        });
        let mut effected = text.clone();
        // A disabled pass still selects the live canvas path without a worker.
        effected["effects"] = json!([{"file":"unused.json","visible":false}]);
        let fixture = Fixture::new(json!([effected]));
        let mut live = fixture.load(SceneScriptPlan::authored_outcome);
        let base = &live.scene.images[0];
        let before = base.source.extent();
        let changes = LayerChanges {
            text: Some("W E D N E S D A Y".into()),
            ..LayerChanges::default()
        };
        let update = render(live.layers.update(0, &changes, &mut Vec::new()).unwrap());
        let grown = update.canvas.unwrap();
        for axis in 0..2 {
            assert_eq!(grown[axis] % 2, before[axis] % 2);
            assert!(grown[axis] >= (3 * before[axis]).div_ceil(2));
        }
        assert_eq!(update.state.origin, base.origin);
        assert_eq!(update.state.size, grown.map(|side| side as f32));

        let mut direct = text;
        direct["text"]["value"] = json!("W E D N E S D A Y");
        let reference = Fixture::new(json!([direct])).load(SceneScriptPlan::authored_outcome);
        let direct = &reference.scene.images[0];
        let raster = direct.source.as_texture().unwrap();
        let canvas = update.texture.as_ref().unwrap();
        let first_ink = |image: &wlr_content::DecodedImage| {
            let first = image
                .rgba
                .as_chunks::<4>()
                .0
                .iter()
                .position(|p| p[3] != 0)
                .unwrap() as u32;
            [first % image.width, first / image.width]
        };
        let world = |centre: [f32; 3], image: &wlr_content::DecodedImage| {
            let [x, y] = first_ink(image);
            [
                centre[0] + x as f32 - image.width as f32 * 0.5,
                centre[1] - y as f32 + image.height as f32 * 0.5,
            ]
        };
        let actual = world(update.state.origin, canvas);
        let expected = world(direct.origin, raster);
        for axis in 0..2 {
            assert!(
                (actual[axis] - expected[axis]).abs() <= 0.5,
                "{alignment} {actual:?} {expected:?}"
            );
        }
        // The same raster placed directly into a different already-large
        // canvas with the loaded centre lands on the same pixel grid.
        let direct_canvas = grown.map(|side| side + 4);
        let [ix, iy] = first_ink(raster);
        let centre = update.state.origin;
        let left = direct.origin[0] - centre[0] + (direct_canvas[0] - raster.width) as f32 / 2.;
        let top = centre[1] - direct.origin[1] + (direct_canvas[1] - raster.height) as f32 / 2.;
        let direct_canvas_ink = [
            centre[0] + (left + 0.5).floor() + ix as f32 - direct_canvas[0] as f32 / 2.,
            centre[1] - (top + 0.5).floor() - iy as f32 + direct_canvas[1] as f32 / 2.,
        ];
        for axis in 0..2 {
            assert!(
                (actual[axis] - direct_canvas_ink[axis]).abs() < 1e-4,
                "{alignment}"
            );
        }

        // No clipped or resampled raster pixels, including the authored padding.
        let [cx, cy] = first_ink(canvas);
        let [rx, ry] = first_ink(raster);
        for (row, expected) in raster
            .rgba
            .chunks_exact(raster.width as usize * 4)
            .enumerate()
        {
            let start = ((cy as usize - ry as usize + row) * canvas.width as usize
                + (cx - rx) as usize)
                * 4;
            assert_eq!(&canvas.rgba[start..start + expected.len()], expected);
        }

        let pending = reconnected_text(&mut live).unwrap();
        assert_eq!(
            [pending.width, pending.height],
            before,
            "pending updates are absent from restore"
        );
        let applied = canvas.clone();
        live.layers.acknowledge(update);
        let newer = LayerChanges {
            text: Some("I".into()),
            ..changes
        };
        let pending = render(live.layers.update(0, &newer, &mut Vec::new()).unwrap());
        assert_eq!(
            pending.canvas,
            Some(grown),
            "a shorter line keeps the grown extent"
        );
        assert_eq!(reconnected_text(&mut live).unwrap(), applied);

        // The only CPU upload source after acknowledge is the string: restore
        // must read the font again even though the old renderer had its pixels.
        std::fs::remove_file(fixture.path().join("font.ttf")).unwrap();
        assert!(reconnected_text(&mut live).is_err());
    }
}

#[test]
fn light_scripts_drive_the_scene_lighting_without_drawing() {
    let fixture = Fixture::new(json!([
        {"image":"models/sq.json","size":"4 4","origin":"10 10 0"},
        {"light":"lspot","origin":{"value":"50 25 10","script":UPDATE},
         "angles":"0 0 0","color":"1 1 1","radius":100.0,"innercone":10.0,"outercone":20.0,
         "intensity":{"value":4.0,"script":"export function update(v){return v/2}"},
         "visible":true}
    ]));
    let mut live = fixture.load(SceneScriptPlan::authored_outcome);
    let lighting = live.layers.lighting().expect("scene has a light").clone();
    assert_eq!(lighting.lights[0].intensity, 4.0);
    assert_eq!(lighting.lights[0].origin, [50.0, 25.0, 10.0]);
    // Programs follow the object's key order: 0 is the detached intensity,
    // 1 the origin (layer-bound, it arrives as layer changes).
    assert_eq!(live.layers.light_program(1, 1.0), None);
    assert_eq!(live.layers.light_program(0, 2.0), Some(true));
    assert_eq!(live.layers.light_program(0, 2.0), Some(false));
    let moved = LayerChanges {
        origin: Some([60.0, 30.0, 10.0]),
        visible: Some(false),
        ..LayerChanges::default()
    };
    assert!(matches!(
        live.layers.update(1, &moved, &mut Vec::new()).unwrap(),
        LayerChange::Lights
    ));
    assert!(matches!(
        live.layers.update(1, &moved, &mut Vec::new()).unwrap(),
        LayerChange::Unchanged
    ));
    let light = &live.layers.lighting().unwrap().lights[0];
    assert_eq!(light.intensity, 2.0);
    assert_eq!(light.origin, [60.0, 30.0, 10.0]);
    assert!(!light.visible);
    // The image layer keeps its own binding.
    assert_eq!(live.layers.image(0), Some(0));
}

#[test]
fn light_visibility_cascades_to_image_child() {
    let fixture = Fixture::new(json!([
        {"id": 1, "light": "lpoint", "origin": "25 25 0",
         "visible": {"value": true, "script": UPDATE}},
        {"id": 2, "parent": 1, "image": "models/sq.json", "size": "4 4"},
    ]));
    let mut live = fixture.load(SceneScriptPlan::authored_outcome);
    let image = live.layers.image(1).expect("child image was prepared");
    assert!(live.scene.images[image].initially_visible);
    assert!(live.layers.lighting().unwrap().lights[0].visible);

    for visible in [false, true] {
        let changes = LayerChanges {
            visible: Some(visible),
            ..LayerChanges::default()
        };
        let mut cascade = Vec::new();
        assert!(matches!(
            live.layers.update(0, &changes, &mut cascade).unwrap(),
            LayerChange::Lights
        ));
        assert_eq!(live.layers.lighting().unwrap().lights[0].visible, visible);
        let [child] = cascade.as_slice() else {
            panic!("expected one image update, got {cascade:?}");
        };
        assert_eq!(child.image, image);
        assert_eq!(child.state.visible, visible);
    }
}

fn close(a: [f32; 3], b: [f32; 3]) -> bool {
    a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-3)
}

#[test]
fn children_load_with_world_placement_and_inherited_visibility() {
    let fixture = Fixture::new(json!([
        {"id":1,"image":"models/sq.json","size":"4 4","origin":"50 25 0","scale":"2 2 1",
         "angles":[0.0, 0.0, std::f32::consts::FRAC_PI_2]},
        {"id":2,"parent":1,"image":"models/sq.json","size":"4 4","origin":"5 0 0",
         "scale":"0.5 1 1","alignment":"left"},
        {"id":3,"parent":2,"image":"models/sq.json","size":"4 4"},
        {"id":4,"image":"models/sq.json","size":"4 4","origin":"10 10 0","visible":false},
        {"id":5,"parent":4,"image":"models/sq.json","size":"4 4","origin":"1 1 0"}
    ]));
    let scene = wlr_content::load_scene(fixture.path(), None).unwrap();
    assert_eq!(
        scene.images.len(),
        3,
        "children of a hidden parent are hidden"
    );
    // Parent unchanged; child origin (5·2, 0) turned by 90° about (50, 25).
    assert_eq!(scene.images[0].origin, [50.0, 25.0, 0.0]);
    let child = &scene.images[1];
    assert_eq!(child.scale, [1.0, 2.0, 1.0]);
    assert!((child.angles[2] - std::f32::consts::FRAC_PI_2).abs() < 1e-6);
    // Left alignment shifts by half the world-scaled width, as for a root.
    assert!(close(child.origin, [52.0, 35.0, 0.0]), "{:?}", child.origin);
    // A grandchild without origin sits on its parent (no alignment of its own).
    let grandchild = &scene.images[2];
    assert!(
        close(grandchild.origin, [50.0, 35.0, 0.0]),
        "{:?}",
        grandchild.origin
    );
    assert_eq!(grandchild.scale, [1.0, 2.0, 1.0]);
}

/// The frame itself never moves, and what is attached to it moves with it.
#[test]
fn a_fullscreen_layer_and_its_children_stay_under_parallax() {
    let fixture = Fixture::new(json!([]));
    fixture.write(
        "scene.json",
        &serde_json::to_vec(&json!({
            "general": {"orthogonalprojection": {"width": 100, "height": 50}, "cameraparallax": true},
            "objects": [
                {"id":1,"image":"models/fullscreen.json","parallaxDepth":"1 1"},
                {"id":2,"parent":1,"image":"models/sq.json","size":"4 4","origin":"30 10 0","parallaxDepth":"1 1"},
                {"id":3,"image":"models/sq.json","size":"4 4","origin":"30 10 0","parallaxDepth":"1 1"}
            ]
        }))
        .unwrap(),
    );
    fixture.write(
        "models/fullscreen.json",
        br#"{"material":"materials/fullscreen.json","fullscreen":true,"passthrough":true}"#,
    );
    fixture.write(
        "materials/fullscreen.json",
        br#"{"passes":[{"shader":"fullscreen","blending":"translucent","textures":["_rt_FullFrameBuffer"]}]}"#,
    );
    fixture.write("shaders/fullscreen.vert", b"attribute vec3 a_Position;attribute vec2 a_TexCoord;varying vec2 uv;void main(){gl_Position=vec4(a_Position,1.0);uv=a_TexCoord;}");
    fixture.write("shaders/fullscreen.frag", b"uniform sampler2D g_Texture0;varying vec2 uv;void main(){gl_FragColor=texSample2D(g_Texture0,uv);}");
    let resolved = wlr_content::resolve_project(fixture.path(), &Default::default()).unwrap();
    let options = SceneLoadOptions {
        shader_host: &shader_host::InProcess,
        deadline: Instant::now() + Duration::from_secs(30),
        cancel: &|| false,
    };
    let scene =
        wlr_content::load_scene_from_resolved_with_options(&resolved, None, &options).unwrap();
    let camera: Vec<_> = scene
        .images
        .iter()
        .map(|image| (image.parallax_depth, image.pivot))
        .collect();
    let frame = ([0.0; 2], [50.0, 25.0]);
    assert_eq!(camera, [frame, frame, ([1.0; 2], [30.0, 10.0])]);
}

#[test]
fn broken_parent_links_refuse_the_scene() {
    for (objects, reason) in [
        (
            json!([{"id":1,"parent":7,"image":"models/sq.json","size":"4 4"}]),
            "parent 7 names no object",
        ),
        (
            json!([
                {"id":1,"parent":2,"image":"models/sq.json","size":"4 4"},
                {"id":2,"parent":1,"image":"models/sq.json","size":"4 4"}
            ]),
            "parent cycle",
        ),
    ] {
        let fixture = Fixture::new(objects);
        let error = wlr_content::load_scene(fixture.path(), None).unwrap_err();
        assert!(error.to_string().contains(reason), "{error}");
    }
}

#[test]
fn a_moved_hidden_or_scaled_parent_cascades_to_its_descendants() {
    let fixture = Fixture::new(json!([
        {"id":1,"image":"models/sq.json","size":"4 4",
         "origin":{"value":"50 25 0","script":UPDATE}},
        {"id":2,"parent":1,"image":"models/sq.json","size":"4 4","origin":"10 0 0",
         "scale":{"value":"1 1 1","script":UPDATE}},
        {"id":3,"parent":2,"text":"x","font":"font.ttf","pointsize":16,"origin":"0 5 0"},
        {"id":4,"image":"models/sq.json","size":"4 4","origin":"5 5 0"}
    ]));
    let mut live = fixture.load(SceneScriptPlan::authored_outcome);
    assert_eq!(live.scene.images[1].origin, [60.0, 25.0, 0.0]);
    let text_loaded = live.scene.images[2].origin;
    let mut cascade = Vec::new();
    let moved = LayerChanges {
        origin: Some([20.0, 5.0, 0.0]),
        ..LayerChanges::default()
    };
    let parent = render(live.layers.update(0, &moved, &mut cascade).unwrap());
    assert_eq!(parent.state.origin, [20.0, 5.0, 0.0]);
    let by_image = |cascade: &[wlr_content::LiveLayerUpdate], image: usize| {
        cascade
            .iter()
            .find(|u| u.image == image)
            .unwrap_or_else(|| panic!("image {image} in cascade"))
            .state
            .clone()
    };
    assert_eq!(
        cascade.len(),
        2,
        "child and grandchild, not the unrelated root"
    );
    assert_eq!(by_image(&cascade, 1).origin, [30.0, 5.0, 0.0]);
    let text = by_image(&cascade, 2);
    assert!(
        close(
            text.origin,
            [text_loaded[0] - 30.0, text_loaded[1] - 20.0, 0.0]
        ),
        "{:?} vs {text_loaded:?}",
        text.origin
    );
    assert!(
        cascade
            .iter()
            .all(|u| u.state.pivot == [20.0, 5.0] && u.texture.is_none()),
        "the camera follows the moved root; no rasterization"
    );
    // Same changes again: nothing moves.
    cascade.clear();
    assert!(matches!(
        live.layers.update(0, &moved, &mut cascade).unwrap(),
        LayerChange::Unchanged
    ));
    assert!(cascade.is_empty());
    // The child scales itself: its own state and the grandchild follow.
    let scaled = LayerChanges {
        scale: Some([2.0, 2.0, 1.0]),
        ..LayerChanges::default()
    };
    let child = render(live.layers.update(1, &scaled, &mut cascade).unwrap());
    assert_eq!(child.state.origin, [30.0, 5.0, 0.0]);
    assert_eq!(child.state.pivot, [20.0, 5.0]);
    assert_eq!(child.state.scale, [2.0, 2.0, 1.0]);
    assert_eq!(cascade.len(), 1);
    assert_eq!(cascade[0].state.scale, [2.0, 2.0, 1.0]);
    // Hiding the parent hides everything below it; showing it restores.
    cascade.clear();
    let hidden = LayerChanges {
        visible: Some(false),
        ..moved.clone()
    };
    assert!(
        !render(live.layers.update(0, &hidden, &mut cascade).unwrap())
            .state
            .visible
    );
    assert_eq!(cascade.len(), 2);
    assert!(cascade.iter().all(|u| !u.state.visible));
    cascade.clear();
    render(live.layers.update(0, &moved, &mut cascade).unwrap());
    assert!(cascade.iter().all(|u| u.state.visible));
    // The child's own last changes (scale 2) are kept through the cascade.
    assert_eq!(by_image(&cascade, 1).scale, [2.0, 2.0, 1.0]);
}

fn solid_fixture(size: &str) -> Fixture {
    let fixture = Fixture::new(json!([
        {"image":"models/solid.json","size":size,"origin":"10 10 0",
         "visible":{"value":true,"script":UPDATE}},
        {"image":"models/sq.json","size":"4 4","origin":"30 10 0"}
    ]));
    fixture.write(
        "models/solid.json",
        br#"{"material":"materials/solid.json","solidlayer":true}"#,
    );
    fixture.write(
        "materials/solid.json",
        br#"{"passes":[{"shader":"flat","blending":"translucent"}]}"#,
    );
    fixture
}

#[test]
fn image_color_blend_mode_resolves_properties_and_refuses_invalid_numbers() {
    for (authored, expected) in [
        (json!(11), Some(11)),
        (json!({"user":"blend","value":7}), Some(29)),
        (json!(0), None),
    ] {
        let fixture = Fixture::new(json!([{
            "image":"models/sq.json","size":"4 4","colorBlendMode":authored
        }]));
        fixture.write("project.json", br#"{"type":"scene","file":"scene.json","general":{"properties":{"blend":{"type":"slider","value":29,"min":0,"max":32}}}}"#);
        let scene = wlr_content::load_scene(fixture.path(), None).unwrap();
        assert_eq!(scene.images[0].color_blend_mode, expected);
    }

    for authored in [json!(33), json!(-1), json!(2.5), json!(11.000_000_01)] {
        let fixture = Fixture::new(json!([{
            "image":"models/sq.json","size":"4 4","colorBlendMode":authored
        }]));
        assert!(matches!(
            wlr_content::load_scene(fixture.path(), None),
            Err(wlr_content::ContentError::Unsupported { feature, .. })
                if feature.contains("colorBlendMode")
        ));
    }
}

#[test]
fn ninth_binding_uses_parameter_default() {
    use wlr_content::{SceneTextPlan, SceneTextProperty};

    let nine_wrappers = |terminal| {
        (0..9).fold(
            terminal,
            |value, index| json!({"user": format!("missing_{index}"), "value": value}),
        )
    };
    let image = Fixture::new(json!([{
        "image": "models/sq.json", "colorBlendMode": nine_wrappers(json!(7)),
    }]));
    let scene = wlr_content::load_scene(image.path(), None).unwrap();
    assert_eq!(scene.images[0].color_blend_mode, None);

    let text = Fixture::new(json!([{
        "text": {"value": "Initial", "script": UPDATE, "scriptproperties": {
            "skip": nine_wrappers(json!(true)), "keep": "plain",
        }},
        "font": "font.ttf",
    }]));
    let resolved = wlr_content::resolve_project(text.path(), &Default::default()).unwrap();
    let plan = SceneTextPlan::read(&resolved, None).unwrap();
    assert_eq!(
        plan.programs()[0].properties,
        vec![("keep".into(), SceneTextProperty::Text("plain".into()))]
    );
    let scene = plan
        .load(
            &resolved,
            None,
            &[String::from("Initial")],
            &Default::default(),
            SceneCpuBudget::default(),
        )
        .unwrap();
    assert_eq!(scene.images.len(), 1);
}

#[test]
fn zero_size_solid_layer_draws_nothing_but_keeps_its_script_layer() {
    // Decision `scene/solid-zero-size-noop`: a `solidlayer` model with object size `0 0` is a script
    // holder (3047405322, 2866203962 `Player Options`), not an error.
    let fixture = solid_fixture("0.00000 0.00000");
    let mut live = fixture.load(SceneScriptPlan::authored_outcome);
    assert_eq!(live.scene.images.len(), 1, "only the textured layer draws");
    assert_eq!(live.layers.image(0), None);
    assert_eq!(live.layers.image(1), Some(0));
    let hidden = LayerChanges {
        visible: Some(false),
        ..LayerChanges::default()
    };
    assert!(matches!(
        live.layers.update(0, &hidden, &mut Vec::new()).unwrap(),
        LayerChange::NotDrawn
    ));
}

#[test]
fn only_the_exact_zero_size_makes_a_solid_layer_a_script_holder() {
    // A sized solid layer still draws through its flat shader; without a
    // shader worker that is refused, never silently skipped.
    let fixture = solid_fixture("2 0");
    let resolved =
        wlr_content::resolve_project(fixture.path(), &std::collections::BTreeMap::new()).unwrap();
    let plan = SceneScriptPlan::read(&resolved, None).unwrap().unwrap();
    let outcome = plan.authored_outcome();
    assert!(
        plan.load_live(&resolved, None, &outcome, SceneCpuBudget::default(), None)
            .is_err()
    );
}

#[test]
fn a_file_changed_by_init_time_keeps_the_content_the_guess_read() {
    use wlr_content::shader::with_scene_shader_prefetch_threads;

    let fixture = Fixture::new(json!([
        {"id":1,"image":"models/sq.json","origin":{"value":"10 20 0","script":UPDATE}}
    ]));
    let resolved =
        wlr_content::resolve_project(fixture.path(), &std::collections::BTreeMap::new()).unwrap();
    let plan = SceneScriptPlan::read(&resolved, None).unwrap().unwrap();
    let options = SceneLoadOptions {
        shader_host: &shader_host::InProcess,
        deadline: Instant::now() + Duration::from_secs(30),
        cancel: &|| false,
    };
    let mut black = white_tex();
    let pixels = black.len() - 16;
    black[pixels..].fill(0);
    let load = |init: &dyn Fn()| {
        let loaded = with_scene_shader_prefetch_threads(2, || {
            plan.load_live_speculative(
                &resolved,
                None,
                SceneCpuBudget::default(),
                Some(&options),
                || {
                    init();
                    Some(plan.authored_outcome())
                },
                |outcome| outcome,
            )
        });
        let (live, _) = loaded.unwrap().unwrap();
        live.scene.images[0]
            .source
            .as_texture()
            .unwrap()
            .rgba
            .clone()
    };
    let shown = load(&|| fixture.write("materials/white.tex", &black));
    assert_eq!(shown, [255; 16], "one load, one content");
    assert_eq!(load(&|| ()), [0; 16], "the next load sees the new file");
}

#[test]
fn text_rebuilt_after_the_load_reads_the_font_of_that_moment() {
    let fixture = Fixture::new(json!([{
        "text":{"value":"12:00","script":UPDATE},"font":"font.ttf","pointsize":12
    }]));
    let mut live = fixture.load(SceneScriptPlan::authored_outcome);
    let changes = LayerChanges {
        text: Some("12:01".into()),
        ..LayerChanges::default()
    };
    let mut update = render(live.layers.update(0, &changes, &mut Vec::new()).unwrap());
    let applied = update.texture.take().unwrap();
    live.layers.acknowledge(update);
    assert_eq!(reconnected_text(&mut live).unwrap(), applied);

    // The same outlines with twice the units per em draw glyphs of half the size.
    let mut font = std::fs::read(fixture.path().join("font.ttf")).unwrap();
    let head = font[12..].as_chunks::<16>().0;
    let head = head
        .iter()
        .find(|table| table.starts_with(b"head"))
        .unwrap();
    let units = u32::from_be_bytes(head[8..12].try_into().unwrap()) as usize + 18;
    let em = u16::from_be_bytes([font[units], font[units + 1]]);
    font[units..units + 2].copy_from_slice(&(em * 2).to_be_bytes());
    fixture.write("font.ttf", &font);
    let rebuilt = reconnected_text(&mut live).unwrap();
    assert!(
        rebuilt.width < applied.width,
        "{} is not narrower than {}",
        rebuilt.width,
        applied.width
    );
}
