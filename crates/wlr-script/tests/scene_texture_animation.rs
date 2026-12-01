//! `ITextureAnimation` (`layer.getTextureAnimation()`, decision `scene/get-texture-animation`) on
//! synthetic sprite-sheet frame tables, driven in-process like `tests/scene.rs`.
use serde_json::Map;
use wlr_script::{
    Binding, LayerInit, LayerKind, ProgramInit, SceneError, SceneLimits, SceneOutcome, SceneSetup,
    SceneTick, SceneVm, ScriptValue,
};

/// Frames of 0.125, 0.25 and 0.375 s: starts 0, 0.125, 0.375; cycle 0.75 s.
const FRAMES: [f64; 3] = [0.125, 0.25, 0.375];

fn layer(name: &str, kind: LayerKind, frames: Option<&[f64]>) -> LayerInit {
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
        texture_animation: frames.map(<[f64]>::to_vec),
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

/// Layer 0 is the animated sprite, layer 1 a text that echoes `shared.report`.
fn setup(source: &str) -> SceneSetup {
    let echo = "export function update(v) { return shared.report === undefined ? v : String(shared.report); }";
    SceneSetup {
        canvas: [1920.0, 1080.0],
        epoch_millis: 86_400_000,
        seed: 1,
        layers: vec![
            layer("sprite", LayerKind::Image, Some(&FRAMES)),
            layer("log", LayerKind::Text, None),
            layer("plain", LayerKind::Image, None),
        ],
        programs: vec![
            program(0, Binding::Visible, ScriptValue::Bool(true), source),
            program(1, Binding::Text, ScriptValue::Text("init".into()), echo),
        ],
        user_properties: Map::new(),
    }
}

/// Ticks at 20 fps (frametime 0.05 s) starting from runtime 0.
fn run(setup: &SceneSetup, frames: u32) -> Result<SceneOutcome, SceneError> {
    let mut vm = SceneVm::prepare(setup, SceneLimits::default())?;
    for frame in 0..frames {
        vm.tick(&SceneTick {
            runtime: f64::from(frame) * 0.05,
            frametime: 0.05,
            epoch_millis: 86_400_000 + u64::from(frame) * 50,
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

fn report(outcome: &SceneOutcome) -> &str {
    outcome.layers[1].changes.text.as_deref().unwrap_or("")
}

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() < 1e-9
}

#[test]
fn joined_animation_follows_the_scene_clock_and_reports_nothing() {
    let source = r"
        export function update(v) {
            const a = thisLayer.getTextureAnimation();
            shared.report = [a.frameCount, a.duration, a.rate, a.isPlaying(), a.getFrame(),
                thisScene.getLayer('plain').getTextureAnimation() === undefined].join(',');
        }";
    // Last tick at runtime 0.25 s: inside frame 1 (0.125..0.375).
    let outcome = run(&setup(source), 6).unwrap();
    assert!(outcome.programs.iter().all(|p| p.live));
    assert_eq!(report(&outcome), "3,0.75,1,true,1,true");
    assert_eq!(outcome.layers[0].changes.texture_animation, None);
}

#[test]
fn init_rate_zero_and_set_frame_pin_the_layer_frame() {
    // 3047405322 `playershufflebutton`: rate 0 then setFrame(1) at init.
    let source = r"
        export function init(v) {
            thisLayer.getTextureAnimation().rate = 0;
            thisLayer.getTextureAnimation().setFrame(1);
            return v;
        }
        export function update(v) {
            const a = thisLayer.getTextureAnimation();
            shared.report = [a.getFrame(), a.isPlaying()].join(',');
        }";
    let outcome = run(&setup(source), 10).unwrap();
    assert_eq!(report(&outcome), "1,true");
    let position = outcome.layers[0].changes.texture_animation.unwrap();
    assert!(
        close(position, 0.125),
        "frame 1 starts at 0.125 s: {position}"
    );
}

#[test]
fn stop_rewinds_and_play_advances_by_rate_until_join() {
    // 3047405322 `playeroutlineanim`: rate 9 and stop at init; play later.
    let source = r"
        let ticks = 0;
        export function init(v) {
            const a = thisLayer.getTextureAnimation();
            a.rate = 9;
            a.stop();
            return v;
        }
        export function update(v) {
            const a = thisLayer.getTextureAnimation();
            ticks += 1;
            if (ticks === 2) a.play();
            if (ticks === 1) shared.report = [a.getFrame(), a.isPlaying()].join(',');
        }";
    let stopped = run(&setup(source), 1).unwrap();
    assert_eq!(report(&stopped), "0,false");
    assert!(close(
        stopped.layers[0].changes.texture_animation.unwrap(),
        0.0
    ));
    // Tick 2 plays; ticks 3 and 4 advance 0.05 × 9 = 0.45 s each:
    // 0.9 s wraps the 0.75 s cycle to 0.15 s.
    let playing = run(&setup(source), 4).unwrap();
    let position = playing.layers[0].changes.texture_animation.unwrap();
    assert!(close(position, 0.15), "{position}");
    let joined = "export function update(v){ thisLayer.getTextureAnimation().setFrame(2); thisLayer.getTextureAnimation().join(); }";
    let outcome = run(&setup(joined), 2).unwrap();
    assert_eq!(outcome.layers[0].changes.texture_animation, None);
}

#[test]
fn set_frame_clamps_and_unknown_members_are_refused_by_name() {
    let source = r"
        export function update(v) {
            const a = thisLayer.getTextureAnimation();
            a.setFrame(99);
            shared.report = a.getFrame();
            a.setFrame(-4);
        }";
    let outcome = run(&setup(source), 1).unwrap();
    assert_eq!(report(&outcome), "2");
    assert!(close(
        outcome.layers[0].changes.texture_animation.unwrap(),
        0.0
    ));
    let refused = run(
        &setup("export function update(v){ thisLayer.getTextureAnimation().reverse(); }"),
        1,
    )
    .unwrap_err();
    assert!(
        refused.to_string().contains("textureAnimation.reverse"),
        "{refused}"
    );
}

#[test]
fn malformed_frame_tables_are_rejected_before_any_script_runs() {
    for frames in [vec![], vec![0.1, 0.0], vec![f64::NAN], vec![0.1; 513]] {
        let mut setup = setup("export function update(v){}");
        setup.layers[0].texture_animation = Some(frames);
        assert!(SceneVm::prepare(&setup, SceneLimits::default()).is_err());
    }
}
