//! Whole-scene runtime on synthetic scripts (no Steam assets). The runtime is
//! driven in-process here; production compilation runs in the worker child.
use std::time::Duration;

use serde_json::{Map, json};
use wlr_script::{
    AudioBands, Binding, LayerInit, LayerKind, ProgramInit, SceneAudio, SceneError, SceneLimits,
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
        epoch_millis: 86_400_000 + 3_600_000 * 13 + 60_000 * 7,
        seed: 1,
        layers,
        programs,
        user_properties: Map::new(),
    }
}

fn tick(frame: u32) -> SceneTick {
    SceneTick {
        runtime: f64::from(frame) / 30.0,
        frametime: 1.0 / 30.0,
        epoch_millis: 86_400_000 + 3_600_000 * 13 + 60_000 * 7 + u64::from(frame) * 33,
        cursor: None,
        cursor_down: false,
        cursor_events: Vec::new(),
        media_events: Vec::new(),
        audio: None,
        sound_ended: Vec::new(),
    }
}

fn run(setup: &SceneSetup, frames: u32) -> Result<SceneOutcome, SceneError> {
    let mut vm = SceneVm::prepare(setup, SceneLimits::default())?;
    for frame in 0..frames {
        vm.tick(&tick(frame))?;
    }
    vm.outcome()
}

fn fast_limits() -> SceneLimits {
    SceneLimits {
        init_budget: Duration::from_millis(200),
        tick_budget: Duration::from_millis(20),
        ..SceneLimits::default()
    }
}

#[test]
fn identity_scripts_on_visible_and_numbers_change_nothing() {
    let identity = "'use strict';\nexport function update(value) {\n\treturn value;\n}\n";
    let outcome = run(
        &setup(
            vec![layer("a", LayerKind::Image), layer("s", LayerKind::Sound)],
            vec![
                program(0, Binding::Visible, ScriptValue::Bool(true), identity),
                program(1, Binding::Detached, ScriptValue::Number(1.0), identity),
            ],
        ),
        3,
    )
    .unwrap();
    assert!(outcome.programs.iter().all(|p| p.live));
    assert_eq!(outcome.programs[1].value, Some(ScriptValue::Number(1.0)));
    assert_eq!(outcome.layers[0].changes.visible, Some(true));
    assert_eq!(outcome.order, [0, 1]);
}

#[test]
fn update_results_and_layer_handles_write_typed_properties() {
    let source = r#"
        export function init(value) { thisLayer.alpha = 0.5; }
        export function update(value) {
            const s = new Vec3(6);
            s.y = engine.runtime * 10;
            thisLayer.scale = s;
            s.y = 999; // assignment copied the vector
            thisScene.getLayer('other').visible = false;
            return value.add(new Vec3(1, 2, 3));
        }"#;
    let outcome = run(
        &setup(
            vec![
                layer("main", LayerKind::Image),
                layer("other", LayerKind::Image),
            ],
            vec![program(
                0,
                Binding::Origin,
                ScriptValue::Vec3([100.0, 50.0, 0.0]),
                source,
            )],
        ),
        4,
    )
    .unwrap();
    let main = &outcome.layers[0].changes;
    assert_eq!(main.origin, Some([104.0, 58.0, 12.0]));
    assert_eq!(main.scale, Some([6.0, 1.0, 6.0]));
    assert_eq!(main.alpha, Some(0.5));
    assert_eq!(outcome.layers[1].changes.visible, Some(false));
    assert!(outcome.layers[1].changes.origin.is_none());
}

#[test]
fn numeric_update_results_splat_for_scale_and_detached_vectors() {
    let source = r#"
        let initial;
        export function init(value) { initial = value.x; }
        export function update() { return initial * 1.5; }"#;
    let mut image = layer("logo", LayerKind::Image);
    image.scale = [2.0; 3];
    let outcome = run(
        &setup(
            vec![image],
            vec![
                program(0, Binding::Scale, ScriptValue::Vec3([2.0; 3]), source),
                program(0, Binding::Detached, ScriptValue::Vec3([4.0; 3]), source),
            ],
        ),
        1,
    )
    .unwrap();
    assert!(
        outcome.programs.iter().all(|p| p.live),
        "{:?}",
        outcome.diagnostics
    );
    assert_eq!(outcome.layers[0].changes.scale, Some([3.0, 3.0, 3.0]));
    assert_eq!(outcome.programs[1].value, Some(ScriptValue::Vec3([6.0; 3])));
}

#[test]
fn numeric_init_results_splat_for_vec2_and_vec4() {
    let source = "export function init() { return 2.5; }";
    let outcome = run(
        &setup(
            vec![layer("a", LayerKind::Image)],
            vec![
                program(
                    0,
                    Binding::ParallaxDepth,
                    ScriptValue::Vec2([1.0; 2]),
                    source,
                ),
                program(0, Binding::Detached, ScriptValue::Vec4([1.0; 4]), source),
            ],
        ),
        0,
    )
    .unwrap();
    assert!(
        outcome.programs.iter().all(|p| p.live),
        "{:?}",
        outcome.diagnostics
    );
    assert_eq!(outcome.layers[0].changes.parallax_depth, Some([2.5; 2]));
    assert_eq!(outcome.programs[1].value, Some(ScriptValue::Vec4([2.5; 4])));
}

#[test]
fn nan_result_disables_a_vector_property_script() {
    let outcome = run(
        &setup(
            vec![layer("a", LayerKind::Image)],
            vec![program(
                0,
                Binding::Scale,
                ScriptValue::Vec3([1.0; 3]),
                "export function update() { return NaN; }",
            )],
        ),
        1,
    )
    .unwrap();
    assert!(!outcome.programs[0].live);
    assert!(outcome.layers[0].changes.scale.is_none());
    assert!(
        outcome.diagnostics[0].contains("layer.scale must be a finite number"),
        "{:?}",
        outcome.diagnostics
    );
}

#[test]
fn numeric_scale_write_through_a_layer_handle_disables_the_script() {
    let outcome = run(
        &setup(
            vec![layer("a", LayerKind::Image)],
            vec![program(
                0,
                Binding::Scale,
                ScriptValue::Vec3([1.0; 3]),
                "export function update() { thisLayer.scale = 2; }",
            )],
        ),
        1,
    )
    .unwrap();
    assert!(!outcome.programs[0].live);
    assert!(outcome.layers[0].changes.scale.is_none());
    assert!(
        outcome.diagnostics[0].contains("TypeError: layer.scale requires a vector"),
        "{:?}",
        outcome.diagnostics
    );
}

#[test]
fn audio_bars_pattern_creates_sorts_and_moves_layers() {
    // A spectrum: the owner plus 63 clones in one row, 30 units apart, each
    // scaled by its frequency band. 'centre' is the British spelling.
    let source = r#"
        'use strict';
        export let __workshopId = '1000000001';
        const BANDS = 64;
        const SPACING = 30;
        const spectrum = engine.registerAudioBuffers(BANDS);
        const columns = [];
        let anchor;
        export function init() {
            columns.push(thisLayer);
            anchor = thisLayer.origin;
            const slot = thisScene.getLayerIndex(thisLayer);
            while (columns.length < BANDS) {
                const column = thisScene.createLayer('models/bar.json');
                column.parallaxDepth = new Vec2(0, 0);
                thisScene.sortLayer(column, slot);
                columns.push(column);
            }
        }
        export function update() {
            columns.forEach((column, band) => {
                column.scale = new Vec3(6, spectrum.average[band] * 100, 6);
                column.origin = new Vec3(anchor.x + SPACING * (band + 1), anchor.y, anchor.z);
                column.alignment = 'centre';
            });
        }"#;
    let outcome = run(
        &setup(
            vec![
                layer("bg", LayerKind::Image),
                layer("bar", LayerKind::Image),
                layer("top", LayerKind::Image),
            ],
            vec![program(
                1,
                Binding::Visible,
                ScriptValue::Bool(true),
                source,
            )],
        ),
        2,
    )
    .unwrap();
    assert_eq!(outcome.layers.len(), 66);
    let created = outcome.layers[3].created.as_ref().unwrap();
    assert_eq!(created.asset, "models/bar.json");
    assert_eq!(created.workshop.as_deref(), Some("1000000001"));
    // Each new bar is sorted to the owner's original index, pushing earlier ones up.
    assert_eq!(outcome.order[0], 0);
    assert_eq!(outcome.order[1], 65);
    assert_eq!(outcome.order[63], 3);
    assert_eq!(outcome.order[64], 1);
    assert_eq!(outcome.order[65], 2);
    assert_eq!(outcome.layers[1].changes.origin, Some([130.0, 50.0, 0.0]));
    assert_eq!(
        outcome.layers[65].changes.origin,
        Some([100.0 + 64.0 * 30.0, 50.0, 0.0])
    );
    assert_eq!(
        outcome.layers[65].changes.scale,
        Some([6.0, 0.0, 6.0]),
        "silent audio"
    );
    assert_eq!(
        outcome.layers[65].changes.alignment.as_deref(),
        Some("center")
    );
    assert_eq!(outcome.layers[65].changes.parallax_depth, Some([0.0, 0.0]));
}

#[test]
fn script_properties_user_properties_and_libraries() {
    let source = r#"
        import * as WEColor from 'WEColor';
        import * as WEMath from 'WEMath';
        import * as WEVector from 'WEVector';
        export var scriptProperties = createScriptProperties()
            .addCheckbox({ name: 'on', value: false })
            .addSlider({ name: 'speed', value: 1, min: 0, max: 5 })
            .addCombo({ name: 'dir', options: [{ label: 'C', value: 'centre' }, { label: 'T', value: 'top' }] })
            .addText({ name: 'sep', value: ':' })
            .finish();
        let fromUser = 'unset';
        export function applyUserProperties(p) { fromUser = p.clock; }
        export function update(value) {
            const rgb = WEColor.hsv2rgb({ x: 0, y: 1, z: 1 });
            const dir = WEVector.angleVector2(90);
            return [scriptProperties.on, scriptProperties.speed, scriptProperties.dir,
                    scriptProperties.sep, fromUser, rgb.x, rgb.y, WEMath.smoothStep(0, 1, 0.5),
                    Math.round(dir.y)].join(scriptProperties.sep);
        }"#;
    let mut program = program(0, Binding::Text, ScriptValue::Text("x".into()), source);
    program.properties.insert("on".into(), json!(true));
    program.properties.insert("speed".into(), json!(2.5));
    program.properties.insert("unused".into(), json!(1));
    let mut setup = setup(vec![layer("t", LayerKind::Text)], vec![program]);
    setup.user_properties.insert("clock".into(), json!("24h"));
    let outcome = run(&setup, 1).unwrap();
    assert_eq!(
        outcome.layers[0].changes.text.as_deref(),
        Some("true:2.5:centre:::24h:1:0:0.5:1")
    );
}

#[test]
fn clock_text_nul_hiding_timers_and_random_are_deterministic() {
    let clock = r#"
        export function update(value) {
            const t = new Date();
            // The worker child runs with TZ=UTC; this in-process test may not.
            return ('00' + t.getUTCHours()).slice(-2) + ':' + ('00' + t.getUTCMinutes()).slice(-2);
        }"#;
    let hidden = "export function update(v){ return '\\0'; }";
    let timers = r#"
        let fired = 0;
        setTimeout(() => { fired += 100; }, 40);
        const id = setInterval(() => { fired += 1; }, 20);
        export function update(v) { if (fired > 103) clearInterval(id); return fired + Math.random(); }"#;
    let s = setup(
        vec![
            layer("clock", LayerKind::Text),
            layer("hidden", LayerKind::Text),
            layer("timer", LayerKind::Other),
        ],
        vec![
            program(0, Binding::Text, ScriptValue::Text("00:00".into()), clock),
            program(1, Binding::Text, ScriptValue::Text("x".into()), hidden),
            program(2, Binding::Detached, ScriptValue::Number(0.0), timers),
        ],
    );
    let first = run(&s, 10).unwrap();
    assert_eq!(
        first.layers[0].changes.text.as_deref(),
        Some("13:07"),
        "UTC clock"
    );
    assert_eq!(first.layers[1].changes.text.as_deref(), Some(""));
    let Some(ScriptValue::Number(n)) = first.programs[2].value else {
        panic!("timer value");
    };
    // 10 frames = 300 ms: timeout once, interval rescheduled from each tick.
    assert_eq!(n.floor(), 104.0);
    assert_eq!(run(&s, 10).unwrap(), first, "same inputs, same outcome");
}

#[test]
fn unsupported_api_refuses_the_scene_by_name_while_it_is_prepared() {
    for (source, api) in [
        (
            "export function init(v){ thisLayer.getVideoTexture(); }",
            "layer.getVideoTexture",
        ),
        (
            "export function init(v){ try { engine.openUserShortcut('x'); } catch (e) {} return v; }",
            "engine.openUserShortcut",
        ),
        (
            "export function init(v){ thisScene.bloom = true; }",
            "thisScene.bloom (write)",
        ),
        (
            "import * as M from 'WEMedia'; export function update(v){}",
            "module WEMedia",
        ),
        (
            "export function init(v){ thisLayer.alignment = 'diagonal'; }",
            "layer.alignment diagonal",
        ),
        (
            "export var p = createScriptProperties().addFile({name:'f'}).finish();",
            "createScriptProperties().addFile",
        ),
    ] {
        let error = run(
            &setup(
                vec![layer("a", LayerKind::Image)],
                vec![program(
                    0,
                    Binding::Visible,
                    ScriptValue::Bool(true),
                    source,
                )],
            ),
            1,
        )
        .unwrap_err();
        assert_eq!(error, SceneError::Unsupported(api.into()), "{source}");
    }
}

#[test]
fn a_failing_timer_disables_the_module_that_set_it() {
    let outcome = run(
        &setup(
            vec![layer("a", LayerKind::Image)],
            vec![
                program(
                    0,
                    Binding::Alpha,
                    ScriptValue::Number(0.0),
                    "export function update(v){ return v + 1; }",
                ),
                program(
                    0,
                    Binding::Detached,
                    ScriptValue::Number(0.0),
                    "setTimeout(() => { throw new Error('late'); }, 40);
                     export function update(v){ return v + 1; }",
                ),
            ],
        ),
        5,
    )
    .unwrap();
    assert!(outcome.programs[0].live);
    // The layer starts opaque: five updates over 1.
    assert_eq!(outcome.layers[0].changes.alpha, Some(6.0));
    assert!(!outcome.programs[1].live);
    // Ticks at 0 and 33 ms updated it before the timer came due at 40 ms.
    assert_eq!(outcome.programs[1].value, Some(ScriptValue::Number(2.0)));
}

/// One event handler with an unknown API must not stop the clock of the scene.
#[test]
fn unsupported_api_of_a_shown_scene_disables_only_its_module() {
    for call in [
        "thisLayer.getVideoTexture();",
        "try { thisLayer.getVideoTexture(); } catch (e) {}",
    ] {
        let source = format!("export function update(v){{ {call} return false; }}");
        let outcome = run(
            &setup(
                vec![layer("a", LayerKind::Image)],
                vec![
                    program(0, Binding::Visible, ScriptValue::Bool(true), &source),
                    program(
                        0,
                        Binding::Alpha,
                        ScriptValue::Number(1.0),
                        "export function update(v){ return v / 2; }",
                    ),
                ],
            ),
            2,
        )
        .unwrap();
        assert!(!outcome.programs[0].live, "{call}");
        assert_eq!(outcome.layers[0].changes.visible, None);
        assert_eq!(outcome.layers[0].changes.alpha, Some(0.25));
        assert!(
            outcome
                .diagnostics
                .iter()
                .any(|line| line.contains("of layer \"a\"")
                    && line.contains("disabled")
                    && line.contains("layer.getVideoTexture")),
            "{:?}",
            outcome.diagnostics
        );
    }
}

#[test]
fn a_throwing_or_broken_module_is_disabled_while_others_continue() {
    let duplicate_export =
        "export function update(v){return v}\nexport function update(){return 1}";
    let throws =
        "let n = 0; export function update(v){ if (++n > 1) throw new Error('boom'); return !v; }";
    let ok = "export function update(v){ return 0.25; }";
    let outcome = run(
        &setup(
            vec![layer("a", LayerKind::Image), layer("b", LayerKind::Image)],
            vec![
                program(
                    0,
                    Binding::Visible,
                    ScriptValue::Bool(true),
                    duplicate_export,
                ),
                program(1, Binding::Visible, ScriptValue::Bool(true), throws),
                program(1, Binding::Alpha, ScriptValue::Number(1.0), ok),
            ],
        ),
        3,
    )
    .unwrap();
    assert_eq!(
        outcome.programs.iter().map(|p| p.live).collect::<Vec<_>>(),
        [false, false, true]
    );
    assert!(outcome.layers[0].changes.visible.is_none());
    assert_eq!(
        outcome.layers[1].changes.visible,
        Some(false),
        "first update kept"
    );
    assert_eq!(outcome.layers[1].changes.alpha, Some(0.25));
    assert_eq!(outcome.diagnostics.len(), 2);
    assert!(
        outcome.diagnostics[0].contains("SyntaxError"),
        "{:?}",
        outcome.diagnostics
    );
    assert!(
        outcome.diagnostics[1].contains("boom"),
        "{:?}",
        outcome.diagnostics
    );
}

#[test]
fn invalid_results_disable_only_the_offending_module() {
    let outcome = run(
        &setup(
            vec![layer("a", LayerKind::Image)],
            vec![
                program(
                    0,
                    Binding::Origin,
                    ScriptValue::Vec3([0.0; 3]),
                    "export function update(v){ return new Vec3(NaN); }",
                ),
                program(
                    0,
                    Binding::Alpha,
                    ScriptValue::Number(1.0),
                    "export function update(v){ return 'x'; }",
                ),
            ],
        ),
        1,
    )
    .unwrap();
    assert!(outcome.programs.iter().all(|p| !p.live));
    assert!(outcome.layers[0].changes.is_empty());
}

#[test]
fn infinite_loops_exceed_the_budget_in_init_and_update() {
    for source in [
        "while (true) {} export function update(v){}",
        "export function init(){ for(;;){} } export function update(v){}",
        "export function update(v){ for(;;){} }",
        "export function update(v){ try { for(;;){} } catch (e) {} return v; }",
    ] {
        let s = setup(
            vec![layer("a", LayerKind::Image)],
            vec![program(
                0,
                Binding::Visible,
                ScriptValue::Bool(true),
                source,
            )],
        );
        let result = SceneVm::prepare(&s, fast_limits()).and_then(|mut vm| vm.tick(&tick(0)));
        assert_eq!(result.unwrap_err(), SceneError::BudgetExceeded, "{source}");
    }
}

#[test]
fn a_thrown_null_is_treated_as_memory_exhaustion() {
    // QuickJS throws null when it cannot allocate its out-of-memory error;
    // the runtime cannot tell an authored `throw null` apart (decision `audio/merged-main-compat-rerun`).
    let s = setup(
        vec![layer("a", LayerKind::Image)],
        vec![program(
            0,
            Binding::Visible,
            ScriptValue::Bool(true),
            "export function update(v){ throw null; }",
        )],
    );
    let mut vm = SceneVm::prepare(&s, SceneLimits::default()).unwrap();
    assert_eq!(vm.tick(&tick(0)).unwrap_err(), SceneError::MemoryLimit);
}

#[test]
fn memory_exhaustion_faults_the_runtime() {
    for source in [
        "export function update(v){ const a = []; for(;;) a.push(new Array(65536).fill(1)); }",
        "export function update(v){ const a = []; for(;;) a.push('x'.repeat(1 << 20) + a.length); }",
    ] {
        let s = setup(
            vec![layer("a", LayerKind::Image)],
            vec![program(
                0,
                Binding::Visible,
                ScriptValue::Bool(true),
                source,
            )],
        );
        let limits = SceneLimits {
            heap_bytes: 16 * 1024 * 1024,
            tick_budget: Duration::from_millis(50),
            ..SceneLimits::default()
        };
        let mut vm = SceneVm::prepare(&s, limits).unwrap();
        let error = vm.tick(&tick(0)).unwrap_err();
        assert!(
            matches!(error, SceneError::MemoryLimit | SceneError::BudgetExceeded),
            "{source}: {error:?}"
        );
        assert!(vm.tick(&tick(1)).is_err(), "faulted runtime stays faulted");
    }
}

#[test]
fn sandbox_has_no_eval_function_constructor_or_host_capabilities() {
    let source = r#"
        export function update(v) {
            const checks = [];
            for (const probe of [
                () => eval('1'),
                () => Function('return 1')(),
                () => (function(){}).constructor('return 1')(),
            ]) {
                try { probe(); checks.push('open'); } catch (e) { checks.push('closed'); }
            }
            checks.push(typeof require, typeof process, typeof std, typeof os, typeof fetch,
                        typeof __host, typeof __weLibraries.WEMath.mix);
            return checks.join(',');
        }"#;
    let outcome = run(
        &setup(
            vec![layer("t", LayerKind::Text)],
            vec![program(
                0,
                Binding::Text,
                ScriptValue::Text("".into()),
                source,
            )],
        ),
        1,
    )
    .unwrap();
    assert_eq!(
        outcome.layers[0].changes.text.as_deref(),
        Some(
            "closed,closed,closed,undefined,undefined,undefined,undefined,undefined,undefined,function"
        )
    );
}

#[test]
fn pointsize_program_shares_its_value_with_this_layer() {
    let mut text = layer("t", LayerKind::Text);
    text.pointsize = Some(16.0);
    let setup = setup(
        vec![text],
        vec![
            program(
                0,
                Binding::Pointsize,
                ScriptValue::Number(16.0),
                "export function init() { return 24; }\n\
                 export function update(v) { return v + 8; }",
            ),
            program(
                0,
                Binding::Detached,
                ScriptValue::Number(0.0),
                "export function init() { return thisLayer.pointsize; }",
            ),
        ],
    );

    let init = run(&setup, 0).unwrap();
    assert_eq!(init.layers[0].changes.pointsize, Some(24.0));
    assert_eq!(init.programs[0].value, None);
    assert_eq!(init.programs[1].value, Some(ScriptValue::Number(24.0)));

    let updated = run(&setup, 1).unwrap();
    assert_eq!(updated.layers[0].changes.pointsize, Some(32.0));
    assert_eq!(updated.programs[0].value, None);
}

#[test]
fn pointsize_binding_requires_a_text_layer_with_a_size() {
    let mut image = layer("i", LayerKind::Image);
    image.pointsize = Some(16.0);
    let mut text = layer("t", LayerKind::Text);
    text.pointsize = None;
    for owner in [image, text] {
        let bad = setup(
            vec![owner],
            vec![program(
                0,
                Binding::Pointsize,
                ScriptValue::Number(16.0),
                "export function init() { return 24; }",
            )],
        );
        assert!(matches!(
            SceneVm::prepare(&bad, SceneLimits::default()),
            Err(SceneError::Invalid(_))
        ));
    }
}

#[test]
fn setup_bounds_are_checked_before_evaluation() {
    let mut bad = setup(
        vec![layer("a", LayerKind::Image)],
        vec![program(
            0,
            Binding::Visible,
            ScriptValue::Number(1.0),
            "export function update(){}",
        )],
    );
    assert!(matches!(
        SceneVm::prepare(&bad, SceneLimits::default()),
        Err(SceneError::Invalid(_))
    ));
    bad.programs[0].value = ScriptValue::Bool(true);
    bad.programs[0].layer = 5;
    assert!(matches!(
        SceneVm::prepare(&bad, SceneLimits::default()),
        Err(SceneError::Invalid(_))
    ));
    let too_long = SceneLimits {
        init_budget: Duration::from_secs(60),
        ..SceneLimits::default()
    };
    bad.programs[0].layer = 0;
    assert!(matches!(
        SceneVm::prepare(&bad, too_long),
        Err(SceneError::Invalid(_))
    ));
}

#[test]
fn stack_exhaustion_is_an_ordinary_exception_of_that_module() {
    // QuickJS reports a RangeError and unwinds; like other exceptions it
    // disables the module while the runtime and other modules continue.
    let outcome = run(
        &setup(
            vec![layer("a", LayerKind::Image)],
            vec![
                program(
                    0,
                    Binding::Visible,
                    ScriptValue::Bool(true),
                    "function r(){ return r() + 1; } export function update(v){ r(); }",
                ),
                program(
                    0,
                    Binding::Alpha,
                    ScriptValue::Number(1.0),
                    "export function update(v){ return 0.5; }",
                ),
            ],
        ),
        2,
    )
    .unwrap();
    assert!(!outcome.programs[0].live);
    assert!(
        outcome.diagnostics[0].contains("RangeError"),
        "{:?}",
        outcome.diagnostics
    );
    assert_eq!(outcome.layers[0].changes.alpha, Some(0.5));
}

#[cfg(unix)]
#[test]
fn supervised_child_returns_outcome_refusal_or_timeout() {
    use wlr_script::{SceneWorkerError, run_scene_snapshot};
    let worker = std::path::Path::new(env!("CARGO_BIN_EXE_wlr-script-worker"));
    let clock = "export function update(v){ const t = new Date(); return t.getHours() + ':' + t.getMinutes(); }";
    let s = setup(
        vec![layer("t", LayerKind::Text)],
        vec![program(
            0,
            Binding::Text,
            ScriptValue::Text("".into()),
            clock,
        )],
    );
    let ticks: Vec<_> = (0..3).map(tick).collect();
    let outcome = run_scene_snapshot(worker, &s, &ticks, Duration::from_secs(20)).unwrap();
    assert_eq!(
        outcome.layers[0].changes.text.as_deref(),
        Some("13:7"),
        "child runs in UTC"
    );
    let refused = setup(
        vec![layer("t", LayerKind::Text)],
        vec![program(
            0,
            Binding::Text,
            ScriptValue::Text("".into()),
            "export function init(){ thisLayer.play(); }",
        )],
    );
    assert_eq!(
        run_scene_snapshot(worker, &refused, &ticks, Duration::from_secs(20)).unwrap_err(),
        SceneWorkerError::Script(SceneError::Unsupported("layer.play".into()))
    );
    let start = std::time::Instant::now();
    assert_eq!(
        run_scene_snapshot(worker, &s, &ticks, Duration::from_millis(1)).unwrap_err(),
        SceneWorkerError::Timeout
    );
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "child killed and reaped promptly"
    );
    assert_eq!(
        run_scene_snapshot(
            std::path::Path::new("relative"),
            &s,
            &ticks,
            Duration::from_secs(1)
        )
        .unwrap_err(),
        SceneWorkerError::InvalidExecutable
    );
}

fn spectrum_tick(frame: u32) -> SceneTick {
    let ramp = |n: usize, reverse: bool| -> Vec<f32> {
        (0..n)
            .map(|i| {
                let v = i as f32 / n as f32;
                if reverse { 1.0 - v } else { v }
            })
            .collect()
    };
    let bands = |n: usize| AudioBands {
        left: ramp(n, false),
        right: ramp(n, true),
    };
    SceneTick {
        audio: Some(SceneAudio {
            bands16: bands(16),
            bands32: bands(32),
            bands64: bands(64),
        }),
        ..tick(frame)
    }
}

#[test]
fn audio_buffers_read_their_own_resolution_and_silence_is_zero() {
    let source = r#"
        'use strict';
        let a16 = engine.registerAudioBuffers(engine.AUDIO_RESOLUTION_16);
        let a32 = engine.registerAudioBuffers(32);
        let a64 = engine.registerAudioBuffers(64);
        export function update() {
            thisLayer.origin = new Vec3(
                a16.left[15] + a16.left.length,
                a32.right[1] + a32.right.length,
                a64.average[63] + a64.left[63] + a64.average.length);
        }"#;
    let setup = setup(
        vec![layer("a", LayerKind::Image)],
        vec![program(
            0,
            Binding::Visible,
            ScriptValue::Bool(true),
            source,
        )],
    );
    let mut vm = SceneVm::prepare(&setup, SceneLimits::default()).unwrap();
    vm.tick(&spectrum_tick(0)).unwrap();
    // 16: left[15] = 15/16; 32: right[1] = 1 - 1/32; 64: average[63] = 1/2, left[63] = 63/64.
    // A resampled 16-band source would give 15/16 for the 64-band left[63] instead.
    assert_eq!(
        vm.outcome().unwrap().layers[0].changes.origin,
        Some([
            16.0 + 15.0 / 16.0,
            32.0 + 31.0 / 32.0,
            64.0 + 0.5 + 63.0 / 64.0
        ])
    );
    vm.tick(&tick(1)).unwrap();
    assert_eq!(
        vm.outcome().unwrap().layers[0].changes.origin,
        Some([16.0, 32.0, 64.0]),
        "no audio input is silence at every resolution"
    );
    let mut wrong = spectrum_tick(2);
    if let Some(audio) = &mut wrong.audio {
        audio.bands64.left.truncate(16);
    }
    assert!(matches!(vm.tick(&wrong), Err(SceneError::Invalid(_))));
}
