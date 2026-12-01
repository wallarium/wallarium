//! `thisScene.getInitialLayerConfig` + `createLayer(config)` (decision `particles/initial-layer-config-clone`)
//! and `layer.solid` (decision `particles/layer-solid-stored-bool`) on synthetic layers, in-process.
use serde_json::Map;
use wlr_script::{
    Binding, LayerInit, LayerKind, ProgramInit, SceneError, SceneLimits, SceneOutcome, SceneSetup,
    SceneTick, SceneVm, ScriptValue,
};

fn layer(name: &str, kind: LayerKind, solid: Option<bool>) -> LayerInit {
    LayerInit {
        name: name.into(),
        kind,
        origin: [100.0, 50.0, 0.0],
        scale: [2.0, 1.0, 1.0],
        angles: [0.0; 3],
        alpha: 0.5,
        color: [1.0, 0.0, 0.0],
        visible: false,
        text: (kind == LayerKind::Text).then(|| "init".into()),
        pointsize: (kind == LayerKind::Text).then_some(32.0),
        parallax_depth: [1.0, 1.0],
        alignment: "center".into(),
        effects: Vec::new(),
        parent: None,
        texture_animation: None,
        solid,
        sound: None,
    }
}

fn setup(source: &str) -> SceneSetup {
    let echo = "export function update(v) { return shared.report === undefined ? v : String(shared.report); }";
    SceneSetup {
        canvas: [1920.0, 1080.0],
        epoch_millis: 86_400_000,
        seed: 1,
        layers: vec![
            layer("bar", LayerKind::Image, Some(false)),
            layer("log", LayerKind::Text, None),
        ],
        programs: vec![
            ProgramInit {
                layer: 0,
                property: "objects/0/effects/2/visible".into(),
                binding: Binding::Detached,
                value: ScriptValue::Bool(true),
                source: source.into(),
                properties: Map::new(),
                effect: None,
            },
            ProgramInit {
                layer: 1,
                property: "objects/1/text".into(),
                binding: Binding::Text,
                value: ScriptValue::Text("init".into()),
                source: echo.into(),
                properties: Map::new(),
                effect: None,
            },
        ],
        user_properties: Map::new(),
    }
}

fn run(setup: &SceneSetup, frames: u32) -> Result<SceneOutcome, SceneError> {
    let mut vm = SceneVm::prepare(setup, SceneLimits::default())?;
    for frame in 0..frames {
        vm.tick(&SceneTick {
            runtime: f64::from(frame) / 30.0,
            frametime: 1.0 / 30.0,
            epoch_millis: 86_400_000,
            cursor: None,
            cursor_down: false,
            cursor_events: Vec::new(),
            media_events: Vec::new(),
            audio: None,
            sound_ended: Vec::new(),
        })?;
    }
    vm.outcome()
}

#[test]
fn initial_config_clones_the_authored_layer_with_its_written_values() {
    // 3047405322 `playerplay`: seven bars from playerbarsexception's config,
    // each moved and faded after creation; the original is hidden.
    let source = r"
        export function init(v) {
            const orig = thisScene.getLayer('bar');
            orig.origin = new Vec3(0, 0, 0);
            const config = thisScene.getInitialLayerConfig(orig);
            shared.report = [config.name, config.origin.x, config.scale.x, config.alpha,
                config.visible, config.image === undefined,
                thisScene.getInitialLayerConfig('none') === null].join(',');
            for (let i = 1; i < 3; i++) {
                const bar = thisScene.createLayer(thisScene.getInitialLayerConfig(orig));
                bar.origin = new Vec3(orig.origin.x + i * 12, 5, 0);
                bar.alpha = i / 4;
            }
            config.visible = true;
            thisScene.createLayer(config);
            return v;
        }";
    let outcome = run(&setup(source), 1).unwrap();
    assert!(outcome.programs.iter().all(|p| p.live));
    // The config holds the authored values, not the script-moved origin.
    assert_eq!(
        outcome.layers[1].changes.text.as_deref(),
        Some("bar,100,2,0.5,false,true,true")
    );
    assert_eq!(outcome.layers.len(), 5);
    for (index, layer) in outcome.layers[2..].iter().enumerate() {
        let created = layer.created.as_ref().unwrap();
        assert_eq!(created.template, Some(0), "clone of authored layer 0");
        assert!(created.asset.is_empty());
        if index < 2 {
            let i = index as f64 + 1.0;
            assert_eq!(layer.changes.origin, Some([i * 12.0, 5.0, 0.0]));
            assert_eq!(layer.changes.alpha, Some(i / 4.0));
            assert_eq!(layer.changes.visible, Some(false));
        }
    }
    // A config edited by the script creates the edited layer.
    assert_eq!(outcome.layers[4].changes.visible, Some(true));
    assert_eq!(outcome.layers[4].changes.scale, Some([2.0, 1.0, 1.0]));
}

#[test]
fn cloned_text_config_carries_the_authored_pointsize_and_accepts_an_override() {
    let source = r"
        export function init() {
            const text = thisScene.getLayer('log');
            text.pointsize = 20;
            const config = thisScene.getInitialLayerConfig(text);
            if (config.pointsize !== 32) throw new Error('expected authored pointsize');
            const count = thisScene.getLayerCount();
            let reads = 0;
            Object.defineProperty(config, 'pointsize', {
                get() {
                    if (thisScene.getLayerCount() !== count) throw new Error('clone registered too early');
                    reads += 1;
                    return 24 + reads;
                }
            });
            const clone = thisScene.createLayer(config);
            if (reads !== 1) throw new Error('expected one config read');
            if (clone.pointsize !== 25) throw new Error('expected configured pointsize');
        }";
    let outcome = run(&setup(source), 0).unwrap();
    assert!(outcome.programs[0].live, "{:?}", outcome.diagnostics);
    assert_eq!(outcome.layers[1].changes.pointsize, Some(20.0));
    assert_eq!(
        outcome.layers[2].created.as_ref().unwrap().template,
        Some(1)
    );
    assert_eq!(outcome.layers[2].changes.pointsize, Some(25.0));
}

#[test]
fn foreign_keys_in_a_config_and_forged_templates_are_refused() {
    let edited = r"
        export function init(v) {
            const config = thisScene.getInitialLayerConfig('bar');
            config.effects = [];
            thisScene.createLayer(config);
        }";
    let error = run(&setup(edited), 1).unwrap_err();
    assert!(
        error.to_string().contains("createLayer option effects"),
        "{error}"
    );
    // A copy is a plain object without the template identity: it needs an image.
    let forged = r"
        export function init(v) {
            thisScene.createLayer(Object.assign({}, thisScene.getInitialLayerConfig('bar')));
        }";
    let error = run(&setup(forged), 1).unwrap_err();
    assert!(
        error.to_string().contains("configuration without image"),
        "{error}"
    );
}

#[test]
fn solid_reads_the_authored_value_and_takes_booleans() {
    let source = r"
        export function update(v) {
            const bar = thisScene.getLayer('bar');
            const first = bar.solid;
            bar.solid = true;
            shared.report = [first, bar.solid, 'solid' in bar,
                thisScene.getLayer('log').solid].join(',');
        }";
    let outcome = run(&setup(source), 1).unwrap();
    assert_eq!(
        outcome.layers[1].changes.text.as_deref(),
        Some("false,true,true,true")
    );
    // Solid is host-inert: it is not a layer change.
    assert_eq!(outcome.layers[0].changes, Default::default());
}
