//! Layer API on synthetic scripts (no Steam assets): property writes,
//! effects (`getEffect`, `getEffectCount`, IEffect `visible`/`name`) and
//! `getParent`. Driven in-process like `tests/scene.rs`.
use serde_json::{Map, json};
use wlr_script::{
    Binding, CursorEvent, CursorEventKind, EffectChange, EffectInit, LayerInit, LayerKind,
    MAX_CURSOR_EVENTS, MAX_LAYER_EFFECTS, MAX_SCENE_LAYERS, ProgramInit, SceneError, SceneLimits,
    SceneOutcome, SceneSetup, SceneTick, SceneVm, ScriptValue,
};

fn layer(name: &str, kind: LayerKind) -> LayerInit {
    LayerInit {
        name: name.into(),
        kind,
        origin: [100.0, 50.0, 0.0],
        scale: [1.0, 1.0, 1.0],
        angles: [0.0; 3],
        alpha: 1.0,
        color: [1.0; 3],
        visible: true,
        text: (kind == LayerKind::Text).then(|| "init".into()),
        pointsize: (kind == LayerKind::Text).then_some(32.0),
        parallax_depth: [1.0, 1.0],
        alignment: "center".into(),
        effects: Vec::new(),
        parent: None,
        texture_animation: None,
        sound: None,
        solid: None,
    }
}

fn with_effects(mut layer: LayerInit, effects: &[(&str, bool)]) -> LayerInit {
    layer.effects = effects
        .iter()
        .map(|(name, visible)| EffectInit {
            name: (*name).into(),
            visible: *visible,
        })
        .collect();
    layer
}

fn program(layer: u32, binding: Binding, value: ScriptValue, source: &str) -> ProgramInit {
    ProgramInit {
        layer,
        property: format!("objects/{layer}/test"),
        binding,
        value,
        source: source.into(),
        properties: Map::new(),
        effect: None,
    }
}

fn setup(layers: Vec<LayerInit>, programs: Vec<ProgramInit>) -> SceneSetup {
    SceneSetup {
        canvas: [1920.0, 1080.0],
        epoch_millis: 86_400_000,
        seed: 1,
        layers,
        programs,
        user_properties: Map::new(),
    }
}

fn run(setup: &SceneSetup, frames: u32) -> Result<SceneOutcome, SceneError> {
    let mut vm = SceneVm::prepare(setup, SceneLimits::default())?;
    for frame in 0..frames {
        vm.tick(&SceneTick {
            runtime: f64::from(frame) / 30.0,
            frametime: 1.0 / 30.0,
            epoch_millis: 86_400_000 + u64::from(frame) * 33,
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

fn effect(index: u32, visible: bool) -> EffectChange {
    EffectChange { index, visible }
}

fn cursor_tick(
    frame: u32,
    cursor_down: bool,
    [x, y]: [f64; 2],
    [u, v]: [f64; 2],
    events: &[(CursorEventKind, u32, bool)],
) -> SceneTick {
    SceneTick {
        runtime: f64::from(frame) / 30.0,
        frametime: 1.0 / 30.0,
        epoch_millis: 86_400_000 + u64::from(frame) * 33,
        cursor: Some([x, y]),
        cursor_down,
        cursor_events: events
            .iter()
            .map(|&(kind, layer, captured)| CursorEvent {
                kind,
                layer,
                captured,
                world: [x, y, 0.0],
                local: [u, v, 0.0],
            })
            .collect(),
        media_events: Vec::new(),
        audio: None,
        sound_ended: Vec::new(),
    }
}

#[test]
fn cursor_exports_receive_fresh_vectors_in_event_and_program_order_before_timers_and_update() {
    use CursorEventKind::{Click, Down, Enter, Leave, Move, Up};

    let record = r#"
        shared.calls = [];
        setTimeout(() => shared.calls.push(["timer"]), 0);
        function record(kind, event) {
            const w = event.worldPosition;
            const l = event.localPosition;
            shared.calls.push([kind, [w.x, w.y, w.z], [l.x, l.y, l.z], event.hitBox,
                w instanceof Vec3 && l instanceof Vec3 && w.equals(input.cursorWorldPosition)]);
            w.x = -999;
            l.y = -999;
            event.hitBox = "changed";
        }
        export function cursorEnter(event) { record("enter", event); }
        export function cursorLeave(event) { record("leave", event); }
        export function cursorMove(event) { record("move", event); }
        export function cursorDown(event) { record("down", event); }
        export function cursorUp(event) { record("up", event); }
        export function cursorClick(event) { record("click", event); }
        export function update() {
            shared.calls.push(["update"]);
            return JSON.stringify(shared.calls);
        }"#;
    let mut effect = program(
        0,
        Binding::Detached,
        ScriptValue::Bool(true),
        r#"export function cursorDown(event) {
            shared.calls.push(["effect", event.worldPosition.x, event.localPosition.y,
                event.hitBox, input.cursorLeftDown, arguments.length]);
        }"#,
    );
    effect.effect = Some(0);
    let mut vm = SceneVm::prepare(
        &setup(
            vec![with_effects(
                layer("window", LayerKind::Image),
                &[("blur", true)],
            )],
            vec![
                program(
                    0,
                    Binding::Detached,
                    ScriptValue::Text(String::new()),
                    record,
                ),
                effect,
            ],
        ),
        SceneLimits::default(),
    )
    .unwrap();
    for tick in [
        cursor_tick(
            0,
            true,
            [101.5, 52.25],
            [3.5, 6.25],
            &[(Enter, 0, false), (Move, 0, false), (Down, 0, false)],
        ),
        cursor_tick(
            1,
            false,
            [101.5, 52.25],
            [3.5, 6.25],
            &[(Up, 0, false), (Click, 0, false)],
        ),
        cursor_tick(2, false, [94.0, 52.25], [-4.0, 6.25], &[(Leave, 0, false)]),
    ] {
        vm.tick(&tick).unwrap();
    }
    let outcome = vm.outcome().unwrap();
    assert!(outcome.diagnostics.is_empty(), "{:?}", outcome.diagnostics);
    let Some(ScriptValue::Text(calls)) = &outcome.programs[0].value else {
        panic!("missing call trace");
    };
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(calls).unwrap(),
        json!([
            ["enter", [101.5, 52.25, 0], [3.5, 6.25, 0], null, true],
            ["move", [101.5, 52.25, 0], [3.5, 6.25, 0], null, true],
            ["down", [101.5, 52.25, 0], [3.5, 6.25, 0], null, true],
            ["effect", 101.5, 6.25, null, true, 1],
            ["timer"],
            ["update"],
            ["up", [101.5, 52.25, 0], [3.5, 6.25, 0], null, true],
            ["click", [101.5, 52.25, 0], [3.5, 6.25, 0], null, true],
            ["update"],
            ["leave", [94, 52.25, 0], [-4, 6.25, 0], null, true],
            ["update"]
        ])
    );
}

#[test]
fn cursor_exports_drag_the_layer_origin_until_release() {
    use CursorEventKind::{Down, Move, Up};

    let drag = r#"
        // Offset from the cursor to the layer origin while a button is held.
        let grip = null;
        export function cursorMove({ worldPosition }) {
            if (grip !== null) {
                thisLayer.origin = worldPosition.add(grip);
            }
        }
        export function cursorDown({ worldPosition }) {
            grip = thisLayer.origin.subtract(worldPosition);
        }
        export function cursorUp() { grip = null; }"#;
    let mut vm = SceneVm::prepare(
        &setup(
            vec![layer("window", LayerKind::Image)],
            vec![program(
                0,
                Binding::Origin,
                ScriptValue::Vec3([100.0, 50.0, 0.0]),
                drag,
            )],
        ),
        SceneLimits::default(),
    )
    .unwrap();
    for tick in [
        cursor_tick(0, true, [98.0, 52.0], [4.0, 8.0], &[(Down, 0, false)]),
        cursor_tick(1, true, [119.0, 43.0], [25.0, -1.0], &[(Move, 0, true)]),
        cursor_tick(2, false, [119.0, 43.0], [4.0, 8.0], &[(Up, 0, false)]),
        cursor_tick(3, false, [120.0, 46.0], [5.0, 11.0], &[(Move, 0, false)]),
    ] {
        vm.tick(&tick).unwrap();
    }
    let outcome = vm.outcome().unwrap();
    assert!(outcome.programs[0].live, "{:?}", outcome.diagnostics);
    assert_eq!(outcome.layers[0].changes.origin, Some([121.0, 41.0, 0.0]));
}

#[test]
fn authored_and_script_written_non_solid_layers_skip_cursor_events() {
    let handler = r#"
        export function update() {
            if (thisLayer.name === "written") thisLayer.solid = false;
        }
        export function cursorDown() { thisLayer.origin = new Vec3(1, 2, 3); }"#;
    let mut authored = layer("authored", LayerKind::Image);
    authored.solid = Some(false);
    let mut vm = SceneVm::prepare(
        &setup(
            vec![
                authored,
                layer("written", LayerKind::Image),
                layer("solid", LayerKind::Image),
            ],
            (0..3)
                .map(|layer| program(layer, Binding::Detached, ScriptValue::Bool(true), handler))
                .collect(),
        ),
        SceneLimits::default(),
    )
    .unwrap();
    vm.tick(&cursor_tick(0, false, [10.0, 20.0], [1.0, 2.0], &[]))
        .unwrap();
    vm.tick(&cursor_tick(
        1,
        true,
        [10.0, 20.0],
        [1.0, 2.0],
        &[
            (CursorEventKind::Down, 0, false),
            (CursorEventKind::Down, 1, false),
            (CursorEventKind::Down, 2, false),
        ],
    ))
    .unwrap();
    let outcome = vm.outcome().unwrap();
    assert!(outcome.diagnostics.is_empty(), "{:?}", outcome.diagnostics);
    assert_eq!(outcome.layers[0].changes.origin, None);
    assert_eq!(outcome.layers[1].changes.origin, None);
    assert_eq!(outcome.layers[2].changes.origin, Some([1.0, 2.0, 3.0]));
}

#[test]
fn enabling_solid_after_down_does_not_create_click() {
    use CursorEventKind::{Click, Down, Move, Up};

    let record = r#"
        const calls = [];
        export function cursorDown() { calls.push("down"); }
        export function cursorMove() { calls.push("move"); }
        export function cursorUp() { calls.push("up"); }
        export function cursorClick() { calls.push("click"); }
        export function update() {
            thisLayer.solid = true;
            return calls.join(",");
        }"#;
    let mut window = layer("window", LayerKind::Image);
    window.solid = Some(false);
    let mut vm = SceneVm::prepare(
        &setup(
            vec![window],
            vec![program(
                0,
                Binding::Detached,
                ScriptValue::Text(String::new()),
                record,
            )],
        ),
        SceneLimits::default(),
    )
    .unwrap();
    for tick in [
        cursor_tick(0, true, [101.0, 52.0], [1.0, 2.0], &[(Down, 0, false)]),
        cursor_tick(1, true, [95.0, 52.0], [-5.0, 2.0], &[(Move, 0, true)]),
        cursor_tick(
            2,
            false,
            [101.0, 52.0],
            [1.0, 2.0],
            &[(Up, 0, false), (Click, 0, false)],
        ),
    ] {
        vm.tick(&tick).unwrap();
    }
    let outcome = vm.outcome().unwrap();
    assert!(outcome.diagnostics.is_empty(), "{:?}", outcome.diagnostics);
    assert_eq!(
        outcome.programs[0].value,
        Some(ScriptValue::Text("up".into()))
    );
}

#[test]
fn enabling_solid_in_another_layers_cursor_down_does_not_accept_the_press() {
    use CursorEventKind::{Click, Down, Up};

    let record = r#"
        const calls = [];
        export function cursorDown() {
            calls.push("down");
            if (thisLayer.name === "A") thisScene.getLayer("B").solid = true;
        }
        export function cursorUp() { calls.push("up"); }
        export function cursorClick() { calls.push("click"); }
        export function update() { return calls.join(","); }"#;
    let mut second = layer("B", LayerKind::Image);
    second.solid = Some(false);
    let mut vm = SceneVm::prepare(
        &setup(
            vec![layer("A", LayerKind::Image), second],
            (0..2)
                .map(|layer| {
                    program(
                        layer,
                        Binding::Detached,
                        ScriptValue::Text(String::new()),
                        record,
                    )
                })
                .collect(),
        ),
        SceneLimits::default(),
    )
    .unwrap();
    for tick in [
        cursor_tick(
            0,
            true,
            [101.0, 52.0],
            [1.0, 2.0],
            &[(Down, 0, false), (Down, 1, false)],
        ),
        cursor_tick(
            1,
            false,
            [101.0, 52.0],
            [1.0, 2.0],
            &[
                (Up, 0, false),
                (Up, 1, false),
                (Click, 0, false),
                (Click, 1, false),
            ],
        ),
    ] {
        vm.tick(&tick).unwrap();
    }
    let outcome = vm.outcome().unwrap();
    assert!(outcome.diagnostics.is_empty(), "{:?}", outcome.diagnostics);
    assert_eq!(
        outcome.programs[0].value,
        Some(ScriptValue::Text("down,up,click".into())),
        "layer A callbacks"
    );
    assert_eq!(
        outcome.programs[1].value,
        Some(ScriptValue::Text("up".into())),
        "layer B callbacks"
    );
}

#[test]
fn solid_snapshot_survives_sibling_disable_on_down() {
    use CursorEventKind::{Click, Down, Up};

    let record = r#"
        const calls = [];
        export function cursorDown() {
            calls.push("down");
            if (thisLayer.name === "A") thisScene.getLayer("B").solid = false;
        }
        export function cursorUp() {
            calls.push("up");
            if (thisLayer.name === "A") thisScene.getLayer("B").solid = true;
        }
        export function cursorClick() { calls.push("click"); }
        export function update() { return calls.join(","); }"#;
    let mut vm = SceneVm::prepare(
        &setup(
            vec![layer("A", LayerKind::Image), layer("B", LayerKind::Image)],
            (0..2)
                .map(|layer| {
                    program(
                        layer,
                        Binding::Detached,
                        ScriptValue::Text(String::new()),
                        record,
                    )
                })
                .collect(),
        ),
        SceneLimits::default(),
    )
    .unwrap();
    for tick in [
        cursor_tick(
            0,
            true,
            [101.0, 52.0],
            [1.0, 2.0],
            &[(Down, 0, false), (Down, 1, false)],
        ),
        cursor_tick(
            1,
            false,
            [101.0, 52.0],
            [1.0, 2.0],
            &[
                (Up, 0, false),
                (Up, 1, false),
                (Click, 0, false),
                (Click, 1, false),
            ],
        ),
    ] {
        vm.tick(&tick).unwrap();
    }
    let outcome = vm.outcome().unwrap();
    assert!(outcome.diagnostics.is_empty(), "{:?}", outcome.diagnostics);
    assert_eq!(
        outcome.programs[0].value,
        Some(ScriptValue::Text("down,up,click".into())),
        "layer A callbacks"
    );
    assert_eq!(
        outcome.programs[1].value,
        Some(ScriptValue::Text("down,up,click".into())),
        "layer B callbacks"
    );
}

#[test]
fn solid_layer_without_down_export_receives_capture_and_click() {
    use CursorEventKind::{Click, Down, Move, Up};

    let record = r#"
        const calls = [];
        export function cursorMove() { calls.push("move"); }
        export function cursorUp() { calls.push("up"); }
        export function cursorClick() { calls.push("click"); }
        export function update() { return calls.join(","); }"#;
    let mut vm = SceneVm::prepare(
        &setup(
            vec![layer("window", LayerKind::Image)],
            vec![program(
                0,
                Binding::Detached,
                ScriptValue::Text(String::new()),
                record,
            )],
        ),
        SceneLimits::default(),
    )
    .unwrap();
    for tick in [
        cursor_tick(0, true, [101.0, 52.0], [1.0, 2.0], &[(Down, 0, false)]),
        cursor_tick(1, true, [95.0, 52.0], [-5.0, 2.0], &[(Move, 0, true)]),
        cursor_tick(2, false, [95.0, 52.0], [-5.0, 2.0], &[(Up, 0, true)]),
        cursor_tick(3, true, [101.0, 52.0], [1.0, 2.0], &[(Down, 0, false)]),
        cursor_tick(
            4,
            false,
            [101.0, 52.0],
            [1.0, 2.0],
            &[(Up, 0, false), (Click, 0, false)],
        ),
    ] {
        vm.tick(&tick).unwrap();
    }
    let outcome = vm.outcome().unwrap();
    assert!(outcome.diagnostics.is_empty(), "{:?}", outcome.diagnostics);
    assert_eq!(
        outcome.programs[0].value,
        Some(ScriptValue::Text("move,up,up,click".into()))
    );
}

#[test]
fn throwing_cursor_handler_disables_its_module() {
    use CursorEventKind::{Click, Down, Up};

    let throws = "export function cursorUp() { throw new Error('bad release'); }
                  export function cursorClick() { thisLayer.origin = new Vec3(1, 2, 3); }";
    let listens = "export function cursorClick() { thisLayer.alpha = 0.5; }";
    let mut vm = SceneVm::prepare(
        &setup(
            vec![layer("window", LayerKind::Image)],
            vec![
                program(0, Binding::Detached, ScriptValue::Bool(true), throws),
                program(0, Binding::Detached, ScriptValue::Bool(true), listens),
            ],
        ),
        SceneLimits::default(),
    )
    .unwrap();
    vm.tick(&cursor_tick(
        0,
        false,
        [10.0, 20.0],
        [1.0, 2.0],
        &[(Down, 0, false), (Up, 0, false), (Click, 0, false)],
    ))
    .unwrap();
    let outcome = vm.outcome().unwrap();
    assert!(!outcome.programs[0].live);
    assert!(outcome.programs[1].live);
    assert_eq!(outcome.layers[0].changes.origin, None);
    assert_eq!(outcome.layers[0].changes.alpha, Some(0.5));
}

#[test]
fn cursor_events_validate_count_layer_and_positions() {
    let mut vm = SceneVm::prepare(
        &setup(
            vec![layer("window", LayerKind::Image)],
            vec![program(
                0,
                Binding::Detached,
                ScriptValue::Bool(true),
                "export function cursorDown() {}",
            )],
        ),
        SceneLimits::default(),
    )
    .unwrap();
    let mut tick = cursor_tick(
        0,
        true,
        [10.0, 20.0],
        [1.0, 2.0],
        &[(CursorEventKind::Down, 0, false)],
    );
    let event = tick.cursor_events[0];
    tick.cursor_events.resize(MAX_CURSOR_EVENTS + 1, event);
    assert_eq!(
        vm.tick(&tick),
        Err(SceneError::Invalid("cursor event count"))
    );

    tick.cursor_events.truncate(1);
    tick.cursor_events[0].layer = MAX_SCENE_LAYERS as u32;
    assert_eq!(
        vm.tick(&tick),
        Err(SceneError::Invalid("cursor event layer"))
    );

    for invalid in [
        CursorEvent {
            world: [f64::NAN, 0.0, 0.0],
            ..event
        },
        CursorEvent {
            local: [0.0, f64::INFINITY, 0.0],
            ..event
        },
    ] {
        tick.cursor_events[0] = invalid;
        assert_eq!(
            vm.tick(&tick),
            Err(SceneError::Invalid("cursor event position"))
        );
    }
}

#[test]
fn undefined_layer_writes_keep_authored_values_until_the_accent_arrives() {
    let apply_accent = r#"
        export function applyUserProperties(changed) {
            thisObject.color = shared.accent;
        }
        export function update(value) {
            thisObject.color = shared.accent;
            thisObject.alpha = shared.missing;
            return shared.accent;
        }"#;
    let set_accent = r#"
        let frames = 0;
        export function update() {
            if (++frames === 2) shared.accent = new Vec3(0.2, 0.5, 0.8);
        }"#;
    let outcome = run(
        &setup(
            vec![layer("cover", LayerKind::Image)],
            vec![
                program(
                    0,
                    Binding::Detached,
                    ScriptValue::Vec3([1.0; 3]),
                    apply_accent,
                ),
                program(0, Binding::Detached, ScriptValue::Bool(true), set_accent),
            ],
        ),
        3,
    )
    .unwrap();
    assert!(outcome.programs[0].live, "{:?}", outcome.diagnostics);
    assert!(outcome.diagnostics.is_empty(), "{:?}", outcome.diagnostics);
    let changes = &outcome.layers[0].changes;
    assert_eq!(changes.color, Some([0.2, 0.5, 0.8]));
    assert_eq!(changes.alpha, None, "keep the authored alpha of 1.0");
}

#[test]
fn writing_null_to_layer_color_disables_the_module() {
    let source = "export function update() { thisLayer.color = null; }";
    let outcome = run(
        &setup(
            vec![layer("cover", LayerKind::Image)],
            vec![program(
                0,
                Binding::Detached,
                ScriptValue::Bool(true),
                source,
            )],
        ),
        1,
    )
    .unwrap();
    assert!(!outcome.programs[0].live, "{:?}", outcome.diagnostics);
    let diagnosed = outcome
        .diagnostics
        .iter()
        .any(|line| line.contains("disabled: TypeError: layer.color requires a vector"));
    assert!(diagnosed, "{:?}", outcome.diagnostics);
}

#[test]
fn text_pointsize_reads_authored_and_written_values() {
    let source = r"
        export function init() {
            if (thisLayer.pointsize !== 32) throw new Error('expected authored pointsize');
            thisLayer.pointsize = 32;
            thisLayer.pointsize = undefined;
        }
        export function update() {
            thisLayer.pointsize = 20;
            thisLayer.pointsize = undefined;
            return thisLayer.pointsize;
        }";
    let setup = setup(
        vec![layer("title", LayerKind::Text)],
        vec![program(
            0,
            Binding::Detached,
            ScriptValue::Number(0.0),
            source,
        )],
    );
    let initial = run(&setup, 0).unwrap();
    assert!(initial.programs[0].live, "{:?}", initial.diagnostics);
    assert_eq!(initial.layers[0].changes.pointsize, None);

    let outcome = run(&setup, 2).unwrap();
    assert!(outcome.programs[0].live, "{:?}", outcome.diagnostics);
    assert_eq!(outcome.layers[0].changes.pointsize, Some(20.0));
    assert_eq!(outcome.programs[0].value, Some(ScriptValue::Number(20.0)));
}

#[test]
fn image_pointsize_is_undefined_and_refuses_writes() {
    let source = r"
        export function init() { return thisLayer.pointsize === undefined; }";
    let setup = |source| {
        setup(
            vec![layer("cover", LayerKind::Image)],
            vec![program(
                0,
                Binding::Detached,
                ScriptValue::Bool(false),
                source,
            )],
        )
    };
    let initial = run(&setup(source), 0).unwrap();
    assert_eq!(initial.programs[0].value, Some(ScriptValue::Bool(true)));
    assert_eq!(
        run(
            &setup("export function init() { thisLayer.pointsize = 20; }"),
            0
        )
        .unwrap_err(),
        SceneError::Unsupported("layer.pointsize on a non-text layer".into())
    );
}

#[test]
fn create_layer_with_an_invalid_pointsize_leaves_the_scene_unchanged() {
    let source = r"
        export function init() {
            const count = thisScene.getLayerCount();
            const names = () => thisScene.enumerateLayers().map(layer => layer.name).join(',');
            const order = names();
            let unchanged = true;
            for (const pointsize of [0, -1, NaN, Infinity, 1e9]) {
                const config = thisScene.getInitialLayerConfig('log');
                config.pointsize = pointsize;
                let rejected = false;
                try {
                    thisScene.createLayer(config);
                } catch (error) {
                    rejected = error instanceof RangeError;
                }
                unchanged = rejected && thisScene.getLayerCount() === count &&
                    names() === order && unchanged;
            }
            return unchanged;
        }";
    let outcome = run(
        &setup(
            vec![
                layer("log", LayerKind::Text),
                layer("image", LayerKind::Image),
            ],
            vec![program(
                0,
                Binding::Detached,
                ScriptValue::Bool(false),
                source,
            )],
        ),
        0,
    )
    .unwrap();
    assert!(outcome.programs[0].live, "{:?}", outcome.diagnostics);
    assert_eq!(outcome.programs[0].value, Some(ScriptValue::Bool(true)));
    assert_eq!(outcome.layers.len(), 2);
    assert_eq!(outcome.order, [0, 1]);
}

#[test]
fn create_layer_refuses_text_properties_on_an_image_config() {
    for (key, value) in [("pointsize", "25"), ("text", "'x'")] {
        let source = format!(
            "export function init() {{ thisScene.createLayer({{image: 'models/bar.json', {key}: {value}}}); }}"
        );
        let setup = setup(
            vec![layer("image", LayerKind::Image)],
            vec![program(
                0,
                Binding::Detached,
                ScriptValue::Bool(true),
                &source,
            )],
        );
        assert!(
            matches!(
                SceneVm::prepare(&setup, SceneLimits::default()),
                Err(SceneError::Unsupported(api))
                    if api == format!("thisScene.createLayer option {key} on a non-text layer")
            ),
            "{key}"
        );
    }
}

#[test]
fn setup_refuses_pointsize_outside_text_layers() {
    for (kind, pointsize, error) in [
        (LayerKind::Text, None, "text layer pointsize"),
        (LayerKind::Text, Some(0.0), "text layer pointsize"),
        (LayerKind::Text, Some(f64::NAN), "text layer pointsize"),
        (LayerKind::Text, Some(-1.0), "text layer pointsize"),
        (LayerKind::Text, Some(1e9), "text layer pointsize"),
        (
            LayerKind::Image,
            Some(16.0),
            "pointsize on a non-text layer",
        ),
    ] {
        let mut authored = layer("layer", kind);
        authored.pointsize = pointsize;
        let setup = setup(
            vec![authored],
            vec![program(
                0,
                Binding::Detached,
                ScriptValue::Bool(true),
                "export function init() {}",
            )],
        );
        assert!(
            matches!(
                SceneVm::prepare(&setup, SceneLimits::default()),
                Err(SceneError::Invalid(reason)) if reason == error
            ),
            "{kind:?} with {pointsize:?}"
        );
    }
}

#[test]
fn invalid_text_pointsize_disables_the_module() {
    for (value, error) in [
        ("0", "RangeError"),
        ("-1", "RangeError"),
        ("NaN", "RangeError"),
        ("Infinity", "RangeError"),
        ("1e9", "RangeError"),
        ("'20'", "TypeError"),
    ] {
        let source = format!("export function update() {{ thisLayer.pointsize = {value}; }}");
        let outcome = run(
            &setup(
                vec![layer("title", LayerKind::Text)],
                vec![program(
                    0,
                    Binding::Detached,
                    ScriptValue::Number(0.0),
                    &source,
                )],
            ),
            1,
        )
        .unwrap();
        assert!(!outcome.programs[0].live, "{value}");
        assert_eq!(outcome.layers[0].changes.pointsize, None);
        assert!(
            outcome
                .diagnostics
                .iter()
                .any(|line| { line.contains(&format!("disabled: {error}: layer.pointsize")) }),
            "{value}: {:?}",
            outcome.diagnostics
        );
    }
}

#[test]
fn get_effect_by_index_or_name_reads_and_writes_visibility() {
    // Corpus pattern: a module toggles an effect through
    // thisLayer.getEffect(0).visible; plus name lookup, counts and misses.
    let source = r#"
        export function update(value) {
            const tint = thisLayer.getEffect(0);
            const blur = thisLayer.getEffect('blur');
            shared.report = [thisLayer.getEffectCount(), tint.name, tint.visible, blur.visible,
                      thisLayer.getEffect(1) === blur, thisLayer.getEffect(5) === undefined,
                      thisLayer.getEffect('none') === undefined, 'visible' in tint].join(',');
            tint.visible = false;
            thisScene.getLayer('other').getEffect(0).visible = 0;
        }"#;
    let echo = "export function update(v) { return shared.report || v; }";
    let outcome = run(
        &setup(
            vec![
                with_effects(
                    layer("main", LayerKind::Image),
                    &[("", true), ("blur", false)],
                ),
                with_effects(layer("other", LayerKind::Image), &[("x", true)]),
                layer("log", LayerKind::Text),
            ],
            vec![
                program(0, Binding::Detached, ScriptValue::Bool(true), source),
                program(2, Binding::Text, ScriptValue::Text("init".into()), echo),
            ],
        ),
        2,
    )
    .unwrap();
    assert!(outcome.programs.iter().all(|p| p.live));
    assert_eq!(outcome.layers[0].changes.effects, [effect(0, false)]);
    assert_eq!(outcome.layers[1].changes.effects, [effect(0, false)]);
    assert!(outcome.layers[2].changes.effects.is_empty());
    // The second frame reads the first frame's write.
    assert_eq!(
        outcome.layers[2].changes.text.as_deref(),
        Some("2,,false,false,true,true,true,true")
    );
}

#[test]
fn unchanged_effects_report_nothing() {
    let source = "export function update(v) { thisLayer.getEffect(0).visible; return v; }";
    let outcome = run(
        &setup(
            vec![with_effects(layer("a", LayerKind::Image), &[("e", true)])],
            vec![program(
                0,
                Binding::Visible,
                ScriptValue::Bool(true),
                source,
            )],
        ),
        2,
    )
    .unwrap();
    assert!(outcome.layers[0].changes.effects.is_empty());
}

#[test]
fn effect_visible_program_shares_its_value_with_get_effect() {
    // update(value) receives the effect's current visibility; its result is
    // the effect's visibility, not a detached program value.
    let source = r#"
        let seen = [];
        export function update(value) {
            seen.push(value, thisLayer.getEffect('b').visible);
            shared.seen = seen.join(',');
            return !value;
        }"#;
    let echo = "export function update(v) { return shared.seen || v; }";
    let mut bound = program(0, Binding::Detached, ScriptValue::Bool(true), source);
    bound.effect = Some(1);
    let outcome = run(
        &setup(
            vec![
                with_effects(layer("main", LayerKind::Image), &[("a", true), ("b", true)]),
                layer("log", LayerKind::Text),
            ],
            vec![
                bound,
                program(1, Binding::Text, ScriptValue::Text("init".into()), echo),
            ],
        ),
        3,
    )
    .unwrap();
    assert_eq!(outcome.programs[0].value, None);
    assert_eq!(outcome.layers[0].changes.effects, [effect(1, false)]);
    assert_eq!(
        outcome.layers[1].changes.text.as_deref(),
        Some("true,true,false,false,true,true")
    );
}

#[test]
fn get_parent_returns_the_parent_layer_or_undefined() {
    let source = r#"
        export function update(value) {
            const parent = thisLayer.getParent();
            return parent.name + ':' + (parent.getParent() === undefined) + ':' + parent.origin.x;
        }"#;
    let mut child = layer("child", LayerKind::Text);
    child.parent = Some(1);
    let outcome = run(
        &setup(
            vec![child, layer("parent", LayerKind::Image)],
            vec![program(
                0,
                Binding::Text,
                ScriptValue::Text("init".into()),
                source,
            )],
        ),
        1,
    )
    .unwrap();
    assert_eq!(
        outcome.layers[0].changes.text.as_deref(),
        Some("parent:true:100")
    );
}

#[test]
fn effect_material_access_and_name_writes_are_refused_by_name() {
    for (source, api) in [
        (
            "export function init(v){ thisLayer.getEffect(0).setMaterialProperty('a', 1); }",
            "effect.setMaterialProperty",
        ),
        (
            "export function init(v){ try { thisLayer.getEffect(0).getMaterial(0); } catch (e) {} }",
            "effect.getMaterial",
        ),
        (
            "export function init(v){ thisLayer.getEffect(0).executeMaterialFunction('f'); }",
            "effect.executeMaterialFunction",
        ),
        (
            "export function init(v){ thisLayer.getEffect(0).name = 'x'; }",
            "effect.name (write)",
        ),
    ] {
        let error = run(
            &setup(
                vec![with_effects(layer("a", LayerKind::Image), &[("e", true)])],
                vec![program(
                    0,
                    Binding::Visible,
                    ScriptValue::Bool(true),
                    source,
                )],
            ),
            0,
        )
        .unwrap_err();
        assert_eq!(error, SceneError::Unsupported(api.into()), "{source}");
    }
}

/// Every way to reach past the layer API is refused by name, also when the
/// script swallows the exception.
#[test]
fn unknown_layer_members_are_refused_by_name() {
    for (access, api) in [
        ("thisLayer.bogus", "layer.bogus"),
        ("thisLayer.bogus()", "layer.bogus"),
        ("thisLayer.volume", "layer.volume"),
        ("thisLayer.play()", "layer.play"),
        ("thisLayer.toString()", "layer.toString"),
        ("thisLayer.bogus = 1", "layer.bogus (write)"),
        ("thisLayer.volume = 1", "layer.volume (write)"),
        ("thisLayer.name = 'x'", "layer.name (write)"),
        ("thisLayer.id = 1", "layer.id (write)"),
        ("thisLayer.getEffect = null", "layer.getEffect (write)"),
        (
            "Object.defineProperty(thisLayer, 'origin', {value: 1})",
            "layer.origin (define)",
        ),
        ("delete thisLayer.origin", "layer.origin (delete)"),
        (
            "Object.setPrototypeOf(thisLayer, null)",
            "layer prototype (write)",
        ),
    ] {
        let source = format!("export function init(v){{ try {{ {access}; }} catch (e) {{}} }}");
        let outcome = run(
            &setup(
                vec![layer("a", LayerKind::Image)],
                vec![program(
                    0,
                    Binding::Visible,
                    ScriptValue::Bool(true),
                    &source,
                )],
            ),
            0,
        );
        assert_eq!(
            outcome.unwrap_err(),
            SceneError::Unsupported(api.into()),
            "{access}"
        );
    }
}

/// Scripts of one scene share the prototypes of its handles: no script changes
/// them for the others.
#[test]
fn shared_layer_prototypes_cannot_be_changed() {
    let members = "Object.getPrototypeOf(thisLayer)";
    let unknown = "Object.getPrototypeOf(Object.getPrototypeOf(thisLayer))";
    for (access, api) in [
        (
            format!("Object.defineProperty({unknown}, 'getEffect', {{value: 1}})"),
            "layer.getEffect (define)",
        ),
        (
            format!("Object.defineProperty({unknown}, 'extra', {{value: 1, enumerable: true}})"),
            "layer.extra (define)",
        ),
        (
            format!("Object.defineProperty({unknown}, Symbol.iterator, {{value: 1}})"),
            "layer.Symbol(Symbol.iterator) (define)",
        ),
        (
            format!("{unknown}.getEffect = 1"),
            "layer.getEffect (write)",
        ),
        (
            format!("delete {unknown}.getEffect"),
            "layer.getEffect (delete)",
        ),
        (
            format!("Object.setPrototypeOf({unknown}, {{}})"),
            "layer prototype (write)",
        ),
    ] {
        let source = format!("export function init(v){{ try {{ {access}; }} catch (e) {{}} }}");
        assert_eq!(
            refusal(&source),
            SceneError::Unsupported(api.into()),
            "{access}"
        );
    }
    // The members themselves are frozen: an ordinary error of that script.
    for access in [
        format!("Object.defineProperty({members}, 'origin', {{value: 1}})"),
        format!("Object.setPrototypeOf({members}, null)"),
    ] {
        let source = format!(
            "export function update(v) {{ try {{ {access}; }} catch (e) {{ return e.name; }} return 'changed'; }}"
        );
        assert_eq!(text_of(&source), "TypeError", "{access}");
    }
}

/// A trap name on `Object.prototype` is no trap of a handle.
#[test]
fn object_prototype_cannot_take_over_layer_access() {
    let source = r#"
        for (const trap of ['get', 'set', 'has', 'ownKeys', 'getPrototypeOf', 'getOwnPropertyDescriptor']) {
            Object.prototype[trap] = () => { throw new Error('taken over by ' + trap); };
        }
        export function update(value) {
            thisLayer.alpha = 0.5;
            return [thisLayer.origin.x, thisLayer.alpha, 'origin' in thisLayer,
                Object.keys(thisLayer).length].join(' ');
        }"#;
    assert_eq!(text_of(source), "100 0.5 true 0");
}

/// A handle's members work on the handle only.
#[test]
fn layer_members_through_another_object_are_refused_by_name() {
    for access in [
        "Object.create(thisLayer).origin",
        "Object.create(thisLayer).origin = new Vec3(1)",
        "new Proxy(thisLayer, {}).origin",
        "Reflect.set(thisLayer, 'origin', new Vec3(1), {})",
    ] {
        let source = format!("export function init(v){{ try {{ {access}; }} catch (e) {{}} }}");
        assert_eq!(
            refusal(&source),
            SceneError::Unsupported("layer.origin through another object".into()),
            "{access}"
        );
    }
}

/// The error of a scene whose only script is `source`.
fn refusal(source: &str) -> SceneError {
    run(
        &setup(
            vec![layer("a", LayerKind::Image)],
            vec![program(
                0,
                Binding::Visible,
                ScriptValue::Bool(true),
                source,
            )],
        ),
        0,
    )
    .unwrap_err()
}

/// The text `source` gives its text layer on the first tick.
fn text_of(source: &str) -> String {
    let outcome = run(
        &setup(
            vec![layer("a", LayerKind::Text)],
            vec![program(
                0,
                Binding::Text,
                ScriptValue::Text("init".into()),
                source,
            )],
        ),
        1,
    )
    .unwrap();
    assert!(outcome.programs[0].live, "{outcome:?}");
    outcome.layers[0].changes.text.clone().unwrap_or_default()
}

/// The members a layer has depend on its kind, and a handle shows them all.
#[test]
fn a_handle_lists_exactly_the_members_of_its_layer() {
    let source = r#"
        export function update(value) {
            const has = [];
            for (const key of ['origin', 'text', 'solid', 'name', 'getEffect', 'volume', 'play', 'bogus', 'toString']) {
                if (key in thisLayer) has.push(key);
            }
            return has.join(' ') + ' ' + (Object.getPrototypeOf(thisLayer) !== Object.prototype)
                + ' ' + Object.keys(thisLayer).length;
        }"#;
    let outcome = run(
        &setup(
            vec![layer("a", LayerKind::Text)],
            vec![program(
                0,
                Binding::Text,
                ScriptValue::Text("init".into()),
                source,
            )],
        ),
        1,
    )
    .unwrap();
    assert_eq!(
        outcome.layers[0].changes.text.as_deref(),
        Some("origin text solid name getEffect true 0")
    );
}

/// Methods and accessors belong to the handle they were read from.
#[test]
fn a_destroyed_layer_refuses_every_member() {
    for access in [
        "bar.origin",
        "bar.origin = new Vec3(1)",
        "bar.name",
        "bar.solid",
        "bar.getEffect",
    ] {
        let source = format!(
            "let bar;
             export function init(v) {{ bar = thisScene.createLayer('models/bar.json'); }}
             export function update(v) {{ thisScene.destroyLayer(bar); try {{ {access}; }} catch (e) {{ return 'refused'; }} return 'allowed'; }}"
        );
        let outcome = run(
            &setup(
                vec![layer("a", LayerKind::Text)],
                vec![program(
                    0,
                    Binding::Text,
                    ScriptValue::Text("init".into()),
                    &source,
                )],
            ),
            1,
        )
        .unwrap();
        assert!(!outcome.programs[0].live, "{access}: {outcome:?}");
    }
}

#[test]
fn effect_and_parent_setup_bounds_are_checked() {
    let image = with_effects(layer("a", LayerKind::Image), &[("e", true)]);
    let mut bound = program(
        0,
        Binding::Detached,
        ScriptValue::Bool(true),
        "export function update(){}",
    );
    bound.effect = Some(1);
    let out_of_range = setup(vec![image.clone()], vec![bound.clone()]);
    bound.effect = Some(0);
    bound.value = ScriptValue::Number(1.0);
    let not_bool = setup(vec![image.clone()], vec![bound.clone()]);
    bound.value = ScriptValue::Bool(true);
    let mut own_parent = image.clone();
    own_parent.parent = Some(0);
    let self_parent = setup(vec![own_parent], vec![bound.clone()]);
    let mut many = image.clone();
    many.effects = vec![
        EffectInit {
            name: String::new(),
            visible: true,
        };
        MAX_LAYER_EFFECTS + 1
    ];
    let too_many = setup(vec![many], vec![bound.clone()]);
    for bad in [out_of_range, not_bool, self_parent, too_many] {
        assert!(matches!(
            SceneVm::prepare(&bad, SceneLimits::default()),
            Err(SceneError::Invalid(_))
        ));
    }
    assert!(SceneVm::prepare(&setup(vec![image], vec![bound]), SceneLimits::default()).is_ok());
}
