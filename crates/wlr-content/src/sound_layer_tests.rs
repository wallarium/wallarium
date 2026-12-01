use serde_json::json;
use wlr_script_protocol::{SoundPlayState, SoundState};

use super::{SoundCommand, gated_off_by_condition, script_controlled_sounds, sound_commands};

fn state(state: SoundPlayState, volume: f64, starts: u32) -> SoundState {
    SoundState {
        state,
        volume,
        starts,
    }
}

use SoundCommand::{Pause, Play, SetVolume, Stop};
use SoundPlayState::{Paused, Playing, Stopped};

#[test]
fn authored_state_follows_start_silent() {
    assert_eq!(SoundState::authored(0.5, false), state(Playing, 0.5, 0));
    assert_eq!(SoundState::authored(1.0, true), state(Stopped, 1.0, 0));
}

#[test]
fn array_form_false_condition_gates_sound() {
    let mut sound = json!({
        "sound": ["a.mp3"],
        "volume": {
            "script": "export function update(value) { return value; }",
            "value": 1.0,
            "scriptproperties": [{
                "key": "play", "user": {"name": "bgm", "condition": "2"}, "value": true
            }]
        }
    });
    let mut props = json!({
        "bgm": {
            "type": "combo", "value": "1",
            "options": [{"label": "A", "value": "1"}, {"label": "B", "value": "2"}]
        }
    });
    assert!(gated_off_by_condition(&sound, &props));
    props["bgm"]["value"] = json!("2");
    assert!(!gated_off_by_condition(&sound, &props));

    props["bgm"]["value"] = json!("1");
    let entries = sound["volume"]["scriptproperties"].as_array_mut().unwrap();
    let mut invalid = entries[0].clone();
    invalid["key"] = json!(0);
    entries.splice(..0, std::iter::repeat_n(invalid, 64));
    assert!(!gated_off_by_condition(&sound, &props));
}

#[test]
fn transitions_become_isoundlayer_commands() {
    let cases = [
        // Unchanged state: nothing to do.
        (state(Playing, 1.0, 0), state(Playing, 1.0, 0), vec![]),
        // Start-silent layer started by a script.
        (state(Stopped, 1.0, 0), state(Playing, 1.0, 1), vec![Play]),
        (state(Playing, 1.0, 0), state(Paused, 1.0, 0), vec![Pause]),
        (state(Paused, 1.0, 0), state(Playing, 1.0, 0), vec![Play]),
        (state(Playing, 1.0, 0), state(Stopped, 1.0, 0), vec![Stop]),
        (state(Paused, 1.0, 3), state(Stopped, 1.0, 3), vec![Stop]),
        // stop(); play() within one tick restarts the same track.
        (
            state(Playing, 1.0, 0),
            state(Playing, 1.0, 1),
            vec![Stop, Play],
        ),
        // Started and paused before the reply.
        (
            state(Stopped, 1.0, 0),
            state(Paused, 1.0, 1),
            vec![Play, Pause],
        ),
        // Restarted and stopped again: only the stop matters.
        (state(Playing, 1.0, 0), state(Stopped, 1.0, 1), vec![Stop]),
        (state(Stopped, 1.0, 0), state(Stopped, 1.0, 1), vec![]),
        // Volume first, so a start plays at the new gain.
        (
            state(Stopped, 1.0, 0),
            state(Playing, 0.25, 1),
            vec![SetVolume(0.25), Play],
        ),
        (
            state(Playing, 1.0, 0),
            state(Playing, 0.0, 0),
            vec![SetVolume(0.0)],
        ),
        // Wrapping start counter.
        (
            state(Stopped, 1.0, u32::MAX),
            state(Playing, 1.0, 0),
            vec![Play],
        ),
    ];
    for (previous, next, expected) in cases {
        assert_eq!(
            sound_commands(&previous, &next),
            expected,
            "{previous:?} -> {next:?}"
        );
    }
}

/// Scene-wide analysis on the 2311315748 / 3047405322 patterns.
fn controlled(objects: serde_json::Value) -> (Vec<bool>, bool) {
    let result = script_controlled_sounds(objects.as_array().unwrap());
    (result.objects, result.dynamic)
}

#[test]
fn own_scripts_names_and_indices_mark_sound_objects() {
    let select =
        "export function update(v) { if (!thisLayer.isPlaying()) thisLayer.play(); return v; }";
    let identity = "export function update(value) { return value; }";
    assert_eq!(
        controlled(json!([
            {"name":"a","sound":["a.mp3"],"volume":{"script":select,"value":1.0}},
            // 2902940605: an identity script leaves autoplay alone.
            {"name":"b","sound":["a.mp3"],"mintime":{"script":identity,"value":1.0}},
            {"name":"c","sound":["a.mp3"]},
            {"name":"d","sound":["a.mp3"]},
            {"name":"btn","image":"m.json","origin":{"script":
                "export function cursorClick(){ thisScene.getLayer(\"c\").pause(); thisScene.getLayer( 3 ).stop(); }",
                "value":"0 0 0"}}
        ])),
        (vec![true, false, true, true, false], false)
    );
    // Other getLayer members and texture animations of image layers mark nothing.
    let animation = "export function init(v){ thisScene.getLayerIndex(thisLayer); \
                     thisScene.getLayer('btn').getTextureAnimation().play(); return v; }";
    assert_eq!(
        controlled(json!([
            {"name":"s","sound":["a.mp3"]},
            {"name":"btn","image":"m.json","origin":{"script":animation,"value":"0 0 0"}}
        ])),
        (vec![false, false], false)
    );
}

#[test]
fn computed_references_mark_every_sound_object() {
    for script in [
        "export function update(v){ thisScene.enumerateLayers().forEach(l => l.stop()); }",
        "export function update(v){ thisScene.getLayer(shared.track).play(); }",
        "export function update(v){ thisScene.getLayer(`t${shared.n}`).play(); }",
        "export function update(v){ thisScene.getLayer(2 + 1).play(); }",
    ] {
        assert_eq!(
            controlled(json!([
                {"name":"s","sound":["a.mp3"]},
                {"name":"i","image":"m.json","origin":{"script":script,"value":"0 0 0"}},
                {"name":"t","sound":["a.mp3"],"startsilent":true}
            ])),
            (vec![true, false, true], true),
            "{script}"
        );
    }
}
