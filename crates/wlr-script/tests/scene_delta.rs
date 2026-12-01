#![cfg(unix)]
//! Incremental scene result (`SceneVm::delta`): the runtime reports only the
//! layers and programs it touched since the previous report. Proof by twins:
//! two VMs from one setup get the same ticks; one reports deltas, the other
//! full outcomes. Every delta must equal `SceneDelta::between` the full
//! outcomes, and the deltas merged on the host must equal the full outcome.
use serde_json::Map;
use wlr_script::{
    Binding, CreatedLayer, EffectInit, LayerChanges, LayerInit, LayerKind, LayerOutcome,
    ProgramInit, SceneDelta, SceneError, SceneLimits, SceneOutcome, SceneSetup, SceneState,
    SceneTick, SceneVm, ScriptValue, SoundEnded, SoundPlayState, SoundState,
};

const AUTHORED: usize = 12;

fn layer(i: usize) -> LayerInit {
    // Every fourth kind: image (with effects and a sprite sheet), text,
    // particle, sound.
    let kind = match i % 4 {
        0 => LayerKind::Image,
        1 => LayerKind::Text,
        2 => LayerKind::Particle,
        _ => LayerKind::Sound,
    };
    LayerInit {
        name: format!("layer {i}"),
        kind,
        origin: [10.0, 20.0, 0.0],
        scale: [1.0; 3],
        angles: [0.0; 3],
        alpha: 1.0,
        color: [1.0; 3],
        visible: true,
        text: (kind == LayerKind::Text).then(|| "init".into()),
        pointsize: (kind == LayerKind::Text).then_some(32.0),
        parallax_depth: [1.0, 1.0],
        alignment: "center".into(),
        effects: if kind == LayerKind::Image {
            vec![
                EffectInit {
                    name: "glow".into(),
                    visible: true,
                },
                EffectInit {
                    name: String::new(),
                    visible: false,
                },
            ]
        } else {
            Vec::new()
        },
        parent: (i > 0).then_some(0),
        texture_animation: (kind == LayerKind::Image).then(|| vec![0.1, 0.2, 0.3]),
        sound: (kind == LayerKind::Sound).then_some(SoundState {
            state: SoundPlayState::Playing,
            volume: 1.0,
            starts: 1,
        }),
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

fn setup(seed: u32, programs: Vec<ProgramInit>) -> SceneSetup {
    SceneSetup {
        canvas: [1920.0, 1080.0],
        epoch_millis: 0,
        seed,
        layers: (0..AUTHORED).map(layer).collect(),
        programs,
        user_properties: Map::new(),
    }
}

fn tick(frame: u32, sound_ended: Vec<SoundEnded>) -> SceneTick {
    SceneTick {
        runtime: f64::from(frame) / 30.0,
        frametime: 1.0 / 30.0,
        epoch_millis: u64::from(frame) * 33,
        cursor: None,
        cursor_down: false,
        cursor_events: Vec::new(),
        media_events: Vec::new(),
        audio: None,
        sound_ended,
    }
}

/// Runs both twins for `frames` ticks and checks every reply. `ended` picks
/// the host-reported natural ends from the previous full outcome.
fn run_twins(
    setup: &SceneSetup,
    frames: u32,
    mut ended: impl FnMut(&SceneOutcome) -> Vec<SoundEnded>,
) -> Vec<SceneDelta> {
    let limits = SceneLimits::default();
    let mut incremental = SceneVm::prepare(setup, limits).unwrap();
    let mut full = SceneVm::prepare(setup, limits).unwrap();
    let first = incremental.delta().unwrap();
    let mut previous = full.outcome().unwrap();
    assert_eq!(first, SceneDelta::between(None, &previous));
    let mut host = SceneState::initial(first, setup).unwrap();
    let mut deltas = Vec::new();
    for frame in 1..=frames {
        let input = tick(frame, ended(&previous));
        incremental.tick(&input).unwrap();
        full.tick(&input).unwrap();
        let delta = incremental.delta().unwrap();
        let next = full.outcome().unwrap();
        assert_eq!(
            delta,
            SceneDelta::between(Some(&previous), &next),
            "frame {frame}"
        );
        host.apply(delta.clone()).unwrap();
        assert_eq!(host.outcome(), &next, "frame {frame}");
        previous = next;
        deltas.push(delta);
    }
    deltas
}

#[test]
fn text_property_deltas_on_non_text_layers_are_refused_without_updating_the_state() {
    let setup = setup(
        1,
        vec![program(
            0,
            Binding::Detached,
            ScriptValue::Bool(true),
            "export function init() {}",
        )],
    );
    let first = SceneVm::prepare(&setup, SceneLimits::default())
        .unwrap()
        .delta()
        .unwrap();
    let mut host = SceneState::initial(first, &setup).unwrap();
    let before = host.outcome().clone();
    let fresh = u32::try_from(before.layers.len()).unwrap();
    let mut order = before.order.clone();
    order.push(fresh);
    let pointsize = LayerChanges {
        pointsize: Some(20.0),
        ..LayerChanges::default()
    };

    for (id, created, changes, order) in [
        (0, None, pointsize.clone(), None),
        (
            0,
            None,
            LayerChanges {
                text: Some("x".into()),
                ..LayerChanges::default()
            },
            None,
        ),
        (
            fresh,
            Some(CreatedLayer {
                asset: "models/a.json".into(),
                workshop: None,
                template: None,
            }),
            pointsize.clone(),
            Some(order.clone()),
        ),
    ] {
        let delta = SceneDelta {
            layers: vec![(
                id,
                LayerOutcome {
                    created,
                    destroyed: false,
                    changes,
                },
            )],
            order,
            ..SceneDelta::default()
        };
        assert_eq!(
            host.apply(delta),
            Err(SceneError::Invalid("text property on a non-text layer"))
        );
        assert_eq!(host.outcome(), &before);
    }

    host.apply(SceneDelta {
        layers: vec![
            (
                1,
                LayerOutcome {
                    created: None,
                    destroyed: false,
                    changes: pointsize.clone(),
                },
            ),
            (
                fresh,
                LayerOutcome {
                    created: Some(CreatedLayer {
                        asset: String::new(),
                        workshop: None,
                        template: Some(1),
                    }),
                    destroyed: false,
                    changes: pointsize,
                },
            ),
        ],
        order: Some(order),
        ..SceneDelta::default()
    })
    .unwrap();
    assert_eq!(host.outcome().layers[1].changes.pointsize, Some(20.0));
    assert_eq!(
        host.outcome().layers[fresh as usize].changes.pointsize,
        Some(20.0)
    );
}

/// Random writes in every form a script has. `Math.random` is seeded by the
/// setup, so both twins draw the same operations.
fn chaos(authored: usize) -> String {
    format!(
        r#"
'use strict';
const R = Math.random;
const pick = n => Math.floor(R() * n);
const AUTHORED = {authored};
function writeOne() {{
  const all = thisScene.enumerateLayers();
  const l = all[pick(all.length)];
  switch (pick(17)) {{
    case 0: l.origin = new Vec3(pick(100), pick(100), 0); break;
    case 1: l.scale = new Vec3(R() + 0.5); break;
    case 2: l.angles = new Vec3(0, 0, pick(360)); break;
    case 3: l.alpha = R(); break;
    case 4: l.color = new Vec3(R(), R(), R()); break;
    case 5: l.visible = R() < 0.5; break;
    case 6: if (l.text !== undefined) l.text = 'v' + pick(4); break;
    case 7: l.parallaxDepth = new Vec2(R(), R()); break;
    case 8: l.alignment = ['center', 'left', 'topright'][pick(3)]; break;
    case 9: {{ const e = l.getEffect(pick(3)); if (e !== undefined) e.visible = R() < 0.5; break; }}
    case 10:
      if ('play' in l) {{
        const op = pick(4);
        if (op === 0) l.play(); else if (op === 1) l.pause(); else if (op === 2) l.stop(); else l.volume = R() * 2;
      }}
      break;
    case 11: {{
      const a = l.getTextureAnimation();
      if (a !== undefined) {{
        const op = pick(6);
        if (op === 0) a.play(); else if (op === 1) a.pause(); else if (op === 2) a.stop();
        else if (op === 3) a.setFrame(pick(3)); else if (op === 4) a.join(); else a.rate = R() * 2;
      }}
      break;
    }}
    case 12:
      if (thisScene.getLayerCount() < AUTHORED + 24) {{
        const created = R() < 0.5
          ? thisScene.createLayer('models/x.json')
          : thisScene.createLayer(thisScene.getInitialLayerConfig(pick(AUTHORED)));
        if (R() < 0.5) created.alpha = R();
      }}
      break;
    case 13: if (l.id >= AUTHORED) thisScene.destroyLayer(l); break;
    case 14: thisScene.sortLayer(l, pick(all.length + 1)); break;
    case 15: {{
      // In-place writes into returned copies: the layer does not change.
      const o = l.origin; o.x += 1; l.scale.y *= 2; l.color.z = 0;
      l.parallaxDepth.x = 7;
      break;
    }}
    default: thisScene.getLayer(pick(AUTHORED)).origin = new Vec3(R(), R(), R()); break;
  }}
}}
export function update(value) {{
  const n = pick(4);
  for (let i = 0; i < n; ++i) writeOne();
  if (R() < 0.05) console.log('noise');
  if (R() < 0.004) throw new Error('module gives up');
  return R() < 0.5 ? undefined : value;
}}
"#
    )
}

fn chaos_programs() -> Vec<ProgramInit> {
    let source = chaos(AUTHORED);
    let detached = format!(
        "{source}\nexport function init(value) {{ return value; }}\n",
        source = source.replace("return R() < 0.5 ? undefined : value;", "return R();")
    );
    vec![
        program(
            0,
            Binding::Origin,
            ScriptValue::Vec3([10.0, 20.0, 0.0]),
            &source,
        ),
        program(1, Binding::Text, ScriptValue::Text("init".into()), &source),
        program(2, Binding::Detached, ScriptValue::Number(0.0), &detached),
        program(4, Binding::Visible, ScriptValue::Bool(true), &source),
    ]
}

/// Deterministic generator for host-side inputs (sound ends).
struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> u32 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) as u32
    }
}

#[test]
fn random_writes_in_every_form_give_the_full_result() {
    let mut nonempty = 0;
    let mut structural = 0;
    for seed in 1..=48u32 {
        let mut host = Lcg(u64::from(seed));
        let deltas = run_twins(&setup(seed, chaos_programs()), 60, |previous| {
            // A playing sound layer sometimes ends on its own.
            previous
                .layers
                .iter()
                .enumerate()
                .filter_map(|(i, layer)| {
                    let sound = layer.changes.sound?;
                    (sound.state == SoundPlayState::Playing && host.next().is_multiple_of(5)).then(
                        || SoundEnded {
                            layer: u32::try_from(i).unwrap(),
                            starts: sound.starts,
                        },
                    )
                })
                .collect()
        });
        nonempty += deltas.iter().filter(|d| !d.is_empty()).count();
        structural += deltas.iter().filter(|d| d.order.is_some()).count();
    }
    // The generator really exercises changes and order.
    assert!(nonempty > 1000, "nonempty deltas: {nonempty}");
    assert!(structural > 100, "order changes: {structural}");
}

/// Each write form alone, on the second tick only: the second delta reports
/// it, the third is empty. Fails when a form does not mark its layer, when
/// marks are cleared before the report is built, or when the order is not
/// reported.
#[test]
fn every_write_form_is_reported_once() {
    let forms: &[(&str, &str, bool)] = &[
        ("origin", "thisLayer.origin = new Vec3(1, 2, 3);", true),
        ("scale", "thisLayer.scale = new Vec3(2);", true),
        ("angles", "thisLayer.angles = new Vec3(0, 0, 9);", true),
        ("alpha", "thisLayer.alpha = 0.25;", true),
        ("color", "thisLayer.color = new Vec3(0.5, 0.5, 0.5);", true),
        ("visible", "thisLayer.visible = false;", true),
        (
            "parallax",
            "thisLayer.parallaxDepth = new Vec2(0.5, 0.5);",
            true,
        ),
        ("alignment", "thisLayer.alignment = 'left';", true),
        ("text", "thisScene.getLayer(1).text = 'changed';", true),
        ("other layer", "thisScene.getLayer(4).alpha = 0.5;", true),
        ("effect", "thisLayer.getEffect(0).visible = false;", true),
        (
            "effect by name",
            "thisLayer.getEffect('glow').visible = false;",
            true,
        ),
        ("sound stop", "thisScene.getLayer(3).stop();", true),
        ("sound volume", "thisScene.getLayer(3).volume = 0.5;", true),
        (
            "animation pause",
            "thisLayer.getTextureAnimation().pause();",
            true,
        ),
        (
            "animation frame",
            "thisLayer.getTextureAnimation().setFrame(2);",
            true,
        ),
        (
            "animation rate",
            "thisLayer.getTextureAnimation().rate = 0.5;",
            true,
        ),
        ("create", "thisScene.createLayer('models/x.json');", true),
        (
            "create from config",
            "thisScene.createLayer(thisScene.getInitialLayerConfig(0));",
            true,
        ),
        ("sort", "thisScene.sortLayer(thisLayer, 5);", true),
        ("throw", "throw new Error('stop');", true),
        ("console", "console.log('x');", true),
        ("nested origin", "thisLayer.origin.x = 5;", false),
        (
            "nested scale",
            "const s = thisLayer.scale; s.y *= 2;",
            false,
        ),
        ("nested color", "thisLayer.color.z = 0;", false),
    ];
    for &(name, op, changes) in forms {
        let source =
            format!("let n = 0;\nexport function update(value) {{ if (++n === 2) {{ {op} }} }}\n");
        let deltas = run_twins(
            &setup(
                1,
                vec![program(
                    0,
                    Binding::Detached,
                    ScriptValue::Number(0.0),
                    &source,
                )],
            ),
            3,
            |_| Vec::new(),
        );
        assert!(deltas[0].is_empty(), "{name}: first tick changes nothing");
        assert_eq!(!deltas[1].is_empty(), changes, "{name}: second tick");
        // A paused animation keeps its position; a playing detached one
        // (new rate or frame) moves every tick.
        if !name.starts_with("animation") || name == "animation pause" {
            assert!(deltas[2].is_empty(), "{name}: third tick changes nothing");
        }
    }
}

#[test]
fn layer_text_accepts_utf8_byte_limit() {
    for (expression, expected) in [
        ("'я'.repeat(2048)", "я".repeat(2048)),
        ("'😀'.repeat(1024)", "😀".repeat(1024)),
        (
            r"'я'.repeat(2048) + '\0' + '\uD800' + 'x'.repeat(4096)",
            "я".repeat(2048),
        ),
    ] {
        let source = format!("export function update() {{ thisLayer.text = {expression}; }}");
        let deltas = run_twins(
            &setup(
                1,
                vec![program(
                    1,
                    Binding::Detached,
                    ScriptValue::Bool(false),
                    &source,
                )],
            ),
            1,
            |_| Vec::new(),
        );
        let [(id, layer)] = deltas[0].layers.as_slice() else {
            panic!("{expression}: expected exactly one layer in the delta");
        };
        assert_eq!(*id, 1, "{expression}");
        assert_eq!(
            layer.changes.text.as_deref(),
            Some(expected.as_str()),
            "{expression}"
        );
    }
}

#[test]
fn invalid_layer_text_preserves_text_and_other_changes() {
    for (expression, error_type, message) in [
        ("'я'.repeat(2049)", "RangeError", "bytes"),
        ("'😀'.repeat(1024) + 'x'", "RangeError", "bytes"),
        (r"'\uD800x'", "TypeError", "surrogate"),
        (r"'\uDC00'", "TypeError", "surrogate"),
    ] {
        let source = format!(
            r#"
export function update() {{
  const previous = thisLayer.text;
  let rejected = false;
  try {{
    thisLayer.text = {expression};
  }} catch (error) {{
    rejected = error instanceof {error_type} && error.message.includes('{message}');
  }}
  thisLayer.alpha = 0.25;
  return rejected && thisLayer.text === previous;
}}
"#
        );
        let deltas = run_twins(
            &setup(
                1,
                vec![program(
                    1,
                    Binding::Detached,
                    ScriptValue::Bool(false),
                    &source,
                )],
            ),
            1,
            |_| Vec::new(),
        );
        let [(id, layer)] = deltas[0].layers.as_slice() else {
            panic!("{expression}: expected exactly one layer in the delta");
        };
        assert_eq!(*id, 1, "{expression}");
        assert_eq!(layer.changes.text, None, "{expression}");
        assert_eq!(layer.changes.alpha, Some(0.25), "{expression}");
        let [(id, program)] = deltas[0].programs.as_slice() else {
            panic!("{expression}: expected the program's rejection flag in the delta");
        };
        assert_eq!(*id, 0, "{expression}");
        assert_eq!(program.value, Some(ScriptValue::Bool(true)), "{expression}");
    }
}

#[test]
fn natural_sound_end_is_reported() {
    let deltas = run_twins(
        &setup(
            1,
            vec![program(
                0,
                Binding::Detached,
                ScriptValue::Number(0.0),
                "export function update(value) {}",
            )],
        ),
        2,
        |_| {
            // The authored track (start 1) ends on its own.
            vec![SoundEnded {
                layer: 3,
                starts: 1,
            }]
        },
    );
    assert_eq!(deltas[0].layers.len(), 1);
    assert_eq!(deltas[0].layers[0].0, 3);
    assert!(deltas[1].is_empty());
}

/// Modules return the same value every frame: after the first write, an
/// unchanged value is not reported again.
#[test]
fn repeated_same_value_is_reported_once() {
    let source = "export function update(value) {\n\
                  thisLayer.alpha = 0.25;\n\
                  thisLayer.getEffect(0).visible = false;\n\
                  thisScene.getLayer(1).text = 'same';\n\
                  return value;\n}\n";
    let deltas = run_twins(
        &setup(
            1,
            vec![program(
                0,
                Binding::Origin,
                ScriptValue::Vec3([10.0, 20.0, 0.0]),
                source,
            )],
        ),
        3,
        |_| Vec::new(),
    );
    let layers: Vec<u32> = deltas[0].layers.iter().map(|(i, _)| *i).collect();
    assert_eq!(layers, [0, 1]);
    assert!(deltas[1].is_empty());
    assert!(deltas[2].is_empty());
}

/// A full read right after a report changes nothing in the VM: debug builds
/// call `result()` inside every `delta`, release builds never do, so any
/// state it leaves behind makes them diverge. Twins get the same ticks; one
/// also reads the full outcome twice after every delta. Deltas and the final
/// outcomes must match.
#[test]
fn full_read_after_a_report_changes_nothing() {
    let limits = SceneLimits::default();
    for seed in 1..=8u32 {
        let setup = setup(seed, chaos_programs());
        let mut reader = SceneVm::prepare(&setup, limits).unwrap();
        let mut plain = SceneVm::prepare(&setup, limits).unwrap();
        assert_eq!(reader.delta().unwrap(), plain.delta().unwrap());
        for frame in 1..=30 {
            let input = tick(frame, Vec::new());
            reader.tick(&input).unwrap();
            plain.tick(&input).unwrap();
            let delta = reader.delta().unwrap();
            let first = reader.outcome().unwrap();
            assert_eq!(
                reader.outcome().unwrap(),
                first,
                "seed {seed} frame {frame}"
            );
            assert_eq!(delta, plain.delta().unwrap(), "seed {seed} frame {frame}");
        }
        assert_eq!(
            reader.outcome().unwrap(),
            plain.outcome().unwrap(),
            "seed {seed}"
        );
    }
}
