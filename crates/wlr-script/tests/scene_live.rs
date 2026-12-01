//! Persistent scene child: preparation reply, per-tick deltas, nonblocking
//! polling and terminal faults (synthetic scripts, no Steam assets).
#![cfg(unix)]
use std::{
    path::Path,
    time::{Duration, Instant},
};

use serde_json::Map;
use wlr_script::{
    Binding, LayerInit, LayerKind, ProgramInit, SceneDelta, SceneError, SceneLiveWorker,
    SceneSetup, SceneState, SceneTick, SceneWorkerError, ScriptValue, ScriptZone,
};

const EPOCH: u64 = 86_400_000 + 3_600_000 * 13 + 60_000 * 7;

fn worker() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_wlr-script-worker"))
}

fn layer(kind: LayerKind) -> LayerInit {
    LayerInit {
        name: "l".into(),
        kind,
        origin: [100.0, 50.0, 0.0],
        scale: [1.0; 3],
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

fn setup(kind: LayerKind, binding: Binding, value: ScriptValue, source: &str) -> SceneSetup {
    SceneSetup {
        canvas: [1920.0, 1080.0],
        epoch_millis: EPOCH,
        seed: 1,
        layers: vec![layer(kind)],
        programs: vec![ProgramInit {
            layer: 0,
            property: "objects/0/test".into(),
            binding,
            value,
            source: source.into(),
            properties: Map::new(),
            effect: None,
        }],
        user_properties: Map::new(),
    }
}

fn tick(frame: u32) -> SceneTick {
    SceneTick {
        runtime: f64::from(frame) / 30.0,
        frametime: 1.0 / 30.0,
        epoch_millis: EPOCH + u64::from(frame) * 1000,
        cursor: None,
        cursor_down: false,
        cursor_events: Vec::new(),
        media_events: Vec::new(),
        audio: None,
        sound_ended: Vec::new(),
    }
}

fn wait(worker: &mut SceneLiveWorker) -> Result<SceneDelta, SceneWorkerError> {
    let end = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(delta) = worker.poll()? {
            return Ok(delta);
        }
        assert!(Instant::now() < end, "reply deadline");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn origin_moves_every_tick_and_unchanged_ticks_send_nothing() {
    let source = "export function update(v){ v.x = 100 + engine.runtime * 30; return v; }";
    let s = setup(
        LayerKind::Image,
        Binding::Origin,
        ScriptValue::Vec3([100.0, 50.0, 0.0]),
        source,
    );
    let mut child = SceneLiveWorker::spawn(worker(), &s, ScriptZone::Utc).unwrap();
    assert!(!child.is_idle(), "preparation is in flight");
    let mut state = SceneState::initial(wait(&mut child).unwrap(), 1, 1).unwrap();
    assert!(child.is_idle());
    assert_eq!(state.outcome().layers[0].changes.origin, None);
    for frame in 1..4 {
        child.tick(&tick(frame)).unwrap();
        assert_eq!(child.tick(&tick(frame)), Err(SceneWorkerError::Busy));
        let effect = state.apply(wait(&mut child).unwrap()).unwrap();
        assert_eq!(effect.layers, vec![0]);
        let x = state.outcome().layers[0].changes.origin.unwrap()[0];
        assert!((x - (100.0 + f64::from(frame))).abs() < 1e-9, "{x}");
    }
    // Same runtime again: the cumulative outcome is unchanged, the delta empty.
    child.tick(&tick(3)).unwrap();
    assert!(wait(&mut child).unwrap().is_empty());
}

#[test]
fn clock_text_follows_the_tick_wall_clock_in_utc() {
    let clock = "export function update(v){ const t = new Date(); return t.getHours() + ':' + t.getMinutes() + ':' + t.getSeconds(); }";
    let s = setup(
        LayerKind::Text,
        Binding::Text,
        ScriptValue::Text("init".into()),
        clock,
    );
    let mut child = SceneLiveWorker::spawn(worker(), &s, ScriptZone::Utc).unwrap();
    let mut state = SceneState::initial(wait(&mut child).unwrap(), 1, 1).unwrap();
    child.tick(&tick(0)).unwrap();
    state.apply(wait(&mut child).unwrap()).unwrap();
    assert_eq!(
        state.outcome().layers[0].changes.text.as_deref(),
        Some("13:7:0")
    );
    child.tick(&tick(5)).unwrap();
    state.apply(wait(&mut child).unwrap()).unwrap();
    assert_eq!(
        state.outcome().layers[0].changes.text.as_deref(),
        Some("13:7:5")
    );
}

#[test]
fn slow_tick_faults_the_runtime_and_kills_the_child() {
    let slow = "export function update(v){ if (engine.runtime > 0) { for(;;){} } return v; }";
    let s = setup(
        LayerKind::Image,
        Binding::Alpha,
        ScriptValue::Number(1.0),
        slow,
    );
    let mut child = SceneLiveWorker::spawn(worker(), &s, ScriptZone::Utc).unwrap();
    SceneState::initial(wait(&mut child).unwrap(), 1, 1).unwrap();
    child.tick(&tick(0)).unwrap();
    wait(&mut child).unwrap();
    child.tick(&tick(1)).unwrap();
    // The host never blocks: a poll right after queueing returns nothing.
    let started = Instant::now();
    assert_eq!(child.poll(), Ok(None));
    assert!(started.elapsed() < Duration::from_millis(20));
    assert_eq!(
        wait(&mut child).unwrap_err(),
        SceneWorkerError::Script(SceneError::BudgetExceeded)
    );
    assert_eq!(
        child.tick(&tick(2)),
        Err(SceneWorkerError::Script(SceneError::BudgetExceeded))
    );
}

#[test]
fn unsupported_api_is_refused_with_its_name() {
    let s = setup(
        LayerKind::Image,
        Binding::Visible,
        ScriptValue::Bool(true),
        "export function init(){ thisLayer.play(); }",
    );
    let mut child = SceneLiveWorker::spawn(worker(), &s, ScriptZone::Utc).unwrap();
    assert_eq!(
        wait(&mut child).unwrap_err(),
        SceneWorkerError::Script(SceneError::Unsupported("layer.play".into()))
    );
}
