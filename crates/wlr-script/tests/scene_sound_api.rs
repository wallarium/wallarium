//! `ISoundLayer` on synthetic scripts (no Steam assets): `play`, `pause`,
//! `stop`, `isPlaying`, `volume`, a `volume` program shared with
//! `thisLayer.volume`, and host-reported natural ends. Patterns follow the
//! corpus: one looping track selected by a script property,
//! 2866203962/3047405322 (music player: `layer.volume` written every frame,
//! `stop(); play()` to skip).
use serde_json::{Map, json};
use wlr_script::{
    Binding, LayerInit, LayerKind, ProgramInit, SceneError, SceneLimits, SceneOutcome, SceneSetup,
    SceneTick, SceneVm, ScriptValue, SoundEnded, SoundPlayState, SoundState,
};

fn layer(name: &str, kind: LayerKind, sound: Option<SoundState>) -> LayerInit {
    LayerInit {
        name: name.into(),
        kind,
        origin: [0.0; 3],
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
        solid: None,
        sound,
    }
}

fn sound(state: SoundPlayState, volume: f64, starts: u32) -> SoundState {
    SoundState {
        state,
        volume,
        starts,
    }
}

fn track(name: &str, playing: bool) -> LayerInit {
    let state = if playing {
        SoundPlayState::Playing
    } else {
        SoundPlayState::Stopped
    };
    layer(name, LayerKind::Sound, Some(sound(state, 1.0, 0)))
}

fn program(layer: u32, binding: Binding, value: ScriptValue, source: &str) -> ProgramInit {
    ProgramInit {
        layer,
        property: format!("objects/{layer}/volume"),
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
        epoch_millis: 0,
        seed: 1,
        layers,
        programs,
        user_properties: Map::new(),
    }
}

fn tick(frame: u32, ended: Vec<SoundEnded>) -> SceneTick {
    SceneTick {
        runtime: f64::from(frame) / 30.0,
        frametime: 1.0 / 30.0,
        epoch_millis: u64::from(frame) * 33,
        cursor: None,
        cursor_down: false,
        cursor_events: Vec::new(),
        media_events: Vec::new(),
        audio: None,
        sound_ended: ended,
    }
}

fn run(setup: &SceneSetup, frames: u32) -> Result<SceneOutcome, SceneError> {
    let mut vm = SceneVm::prepare(setup, SceneLimits::default())?;
    for frame in 0..frames {
        vm.tick(&tick(frame, Vec::new()))?;
    }
    vm.outcome()
}

/// Track selection: several looping tracks bound to `volume`; each keeps
/// playing only while its `selected` property is set, and is paused (with
/// `pauseInstead`) or stopped otherwise. A track already in the wanted state
/// is left alone.
const SELECT: &str = r"
    export var scriptProperties = createScriptProperties()
        .addCheckbox({ name: 'selected', value: false })
        .addCheckbox({ name: 'pauseInstead', value: false })
        .finish();
    export function update(value) {
        const wanted = scriptProperties.selected;
        if (wanted === thisLayer.isPlaying()) {
            return value;
        }
        if (wanted) {
            thisLayer.play();
        } else if (scriptProperties.pauseInstead) {
            thisLayer.pause();
        } else {
            thisLayer.stop();
        }
        return value;
    }";

#[test]
fn a_selected_track_keeps_playing_and_the_others_stop_or_pause() {
    let mut programs = Vec::new();
    for (index, (selected, pause_instead)) in [(true, false), (false, false), (false, true)]
        .into_iter()
        .enumerate()
    {
        let mut p = program(
            u32::try_from(index).unwrap(),
            Binding::Volume,
            ScriptValue::Number(1.0),
            SELECT,
        );
        p.properties.insert("selected".into(), json!(selected));
        p.properties
            .insert("pauseInstead".into(), json!(pause_instead));
        programs.push(p);
    }
    let outcome = run(
        &setup(
            vec![track("a", true), track("b", true), track("c", true)],
            programs,
        ),
        3,
    )
    .unwrap();
    assert!(outcome.programs.iter().all(|p| p.live && p.value.is_none()));
    // The selected track was never touched: it reports nothing.
    assert_eq!(outcome.layers[0].changes.sound, None);
    assert_eq!(
        outcome.layers[1].changes.sound,
        Some(sound(SoundPlayState::Stopped, 1.0, 0))
    );
    assert_eq!(
        outcome.layers[2].changes.sound,
        Some(sound(SoundPlayState::Paused, 1.0, 0))
    );
}

#[test]
fn play_starts_or_resumes_stop_resets_and_volume_is_clamped() {
    let source = r"
        export function init(value) {
            const silent = thisScene.getLayer('silent');
            const looping = thisScene.getLayer('loop');
            const log = [silent.isPlaying(), looping.isPlaying(), silent.volume];
            silent.play();                     // start #1
            log.push(silent.isPlaying());
            silent.pause(); silent.play();     // resume: no new start
            looping.stop(); looping.play();    // restart: start #1
            looping.pause();
            log.push(looping.isPlaying(), 'volume' in silent, 'volume' in thisLayer);
            silent.volume = 9;
            looping.volume = -1;
            shared.log = log.join(',');
        }
        export function update(value) { return shared.log; }";
    let outcome = run(
        &setup(
            vec![
                track("silent", false),
                track("loop", true),
                layer("log", LayerKind::Text, None),
            ],
            vec![program(
                2,
                Binding::Text,
                ScriptValue::Text("init".into()),
                source,
            )],
        ),
        1,
    )
    .unwrap();
    assert!(outcome.programs[0].live, "{:?}", outcome.diagnostics);
    assert_eq!(
        outcome.layers[2].changes.text.as_deref(),
        Some("false,true,1,true,false,true,false")
    );
    assert_eq!(
        outcome.layers[0].changes.sound,
        Some(sound(SoundPlayState::Playing, 4.0, 1))
    );
    assert_eq!(
        outcome.layers[1].changes.sound,
        Some(sound(SoundPlayState::Paused, 0.0, 1))
    );
}

#[test]
fn a_volume_program_shares_its_value_with_this_layer_volume() {
    // The program's result and a write through the handle are one value.
    let source = r"
        export function update(value) {
            shared.seen = value;
            thisLayer.volume = 0.25;
            return thisLayer.volume * 2;
        }";
    let outcome = run(
        &setup(
            vec![track("music", true)],
            vec![program(
                0,
                Binding::Volume,
                ScriptValue::Number(1.0),
                source,
            )],
        ),
        2,
    )
    .unwrap();
    assert!(outcome.programs[0].live);
    assert_eq!(outcome.programs[0].value, None);
    assert_eq!(
        outcome.layers[0].changes.sound,
        Some(sound(SoundPlayState::Playing, 0.5, 0))
    );
}

#[test]
fn sound_api_on_other_layers_is_an_explicit_refusal() {
    for source in [
        "export function update(v) { thisLayer.play(); return v; }",
        "export function update(v) { thisLayer.isPlaying(); return v; }",
        "export function update(v) { thisLayer.volume = 1; return v; }",
    ] {
        let error = run(
            &setup(
                vec![layer("image", LayerKind::Image, None)],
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
        assert!(
            matches!(&error, SceneError::Unsupported(api) if api.starts_with("layer.")),
            "{source}: {error:?}"
        );
    }
}

#[test]
fn a_natural_end_stops_only_the_start_it_belongs_to() {
    let source = r"
        export function update(value) {
            const t = thisScene.getLayer('single');
            if (shared.restart) { t.stop(); t.play(); shared.restart = false; }
            shared.log = (shared.log || '') + (t.isPlaying() ? 'p' : 's');
            return shared.log;
        }";
    let mut silent = track("single", false);
    silent.sound = Some(sound(SoundPlayState::Playing, 1.0, 1));
    let mut vm = SceneVm::prepare(
        &setup(
            vec![silent, layer("log", LayerKind::Text, None)],
            vec![program(
                1,
                Binding::Text,
                ScriptValue::Text("init".into()),
                source,
            )],
        ),
        SceneLimits::default(),
    )
    .unwrap();
    vm.tick(&tick(0, Vec::new())).unwrap();
    // A stale end (start 0) changes nothing; the current one (1) stops it.
    vm.tick(&tick(
        1,
        vec![SoundEnded {
            layer: 0,
            starts: 0,
        }],
    ))
    .unwrap();
    vm.tick(&tick(
        2,
        vec![SoundEnded {
            layer: 0,
            starts: 1,
        }],
    ))
    .unwrap();
    let outcome = vm.outcome().unwrap();
    assert_eq!(outcome.layers[1].changes.text.as_deref(), Some("pps"));
    assert_eq!(
        outcome.layers[0].changes.sound,
        Some(sound(SoundPlayState::Stopped, 1.0, 1))
    );
}

#[test]
fn invalid_sound_setup_is_rejected() {
    let image_with_sound = layer(
        "image",
        LayerKind::Image,
        Some(sound(SoundPlayState::Playing, 1.0, 0)),
    );
    let loud = layer(
        "loud",
        LayerKind::Sound,
        Some(sound(SoundPlayState::Playing, 5.0, 0)),
    );
    let source = "export function update(v) { return v; }";
    for layers in [vec![image_with_sound], vec![loud]] {
        assert!(matches!(
            SceneVm::prepare(
                &setup(
                    layers,
                    vec![program(
                        0,
                        Binding::Detached,
                        ScriptValue::Number(1.0),
                        source
                    )]
                ),
                SceneLimits::default()
            ),
            Err(SceneError::Invalid(_))
        ));
    }
    // A volume program needs a sound layer.
    let image = layer("image", LayerKind::Image, None);
    assert!(matches!(
        SceneVm::prepare(
            &setup(
                vec![image],
                vec![program(
                    0,
                    Binding::Volume,
                    ScriptValue::Number(1.0),
                    source
                )]
            ),
            SceneLimits::default()
        ),
        Err(SceneError::Invalid(_))
    ));
}
