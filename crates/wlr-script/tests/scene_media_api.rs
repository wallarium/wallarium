//! Media callbacks on synthetic SceneScript modules.
use serde_json::{Map, json};
use wlr_script::{
    Binding, CursorEvent, CursorEventKind, LayerInit, LayerKind, MAX_MEDIA_EVENTS,
    MAX_SCENE_TEXT_BYTES, MediaEvent, ProgramInit, SceneError, SceneLimits, SceneSetup, SceneTick,
    SceneVm, ScriptValue,
};

fn text_layer(name: &str, text: &str, visible: bool) -> LayerInit {
    LayerInit {
        name: name.into(),
        kind: LayerKind::Text,
        origin: [0.0; 3],
        scale: [1.0; 3],
        angles: [0.0; 3],
        alpha: 1.0,
        color: [1.0; 3],
        visible,
        text: Some(text.into()),
        pointsize: Some(32.0),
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

fn detached(layer: u32, source: &str) -> ProgramInit {
    program(
        layer,
        Binding::Detached,
        ScriptValue::Text(String::new()),
        source,
    )
}

fn prepare(layers: Vec<LayerInit>, programs: Vec<ProgramInit>) -> SceneVm {
    let setup = SceneSetup {
        canvas: [1920.0, 1080.0],
        epoch_millis: 86_400_000,
        seed: 1,
        layers,
        programs,
        user_properties: Map::new(),
    };
    SceneVm::prepare(&setup, SceneLimits::default()).unwrap()
}

fn tick(frame: u32, media_events: Vec<MediaEvent>) -> SceneTick {
    SceneTick {
        runtime: f64::from(frame) / 30.0,
        frametime: 1.0 / 30.0,
        epoch_millis: 86_400_000 + u64::from(frame) * 33,
        cursor: None,
        cursor_down: false,
        cursor_events: Vec::new(),
        media_events,
        audio: None,
        sound_ended: Vec::new(),
    }
}

fn properties(title: &str) -> MediaEvent {
    MediaEvent::Properties {
        title: title.into(),
        artist: "Band".into(),
        sub_title: "Live".into(),
        album_title: "Album".into(),
        album_artist: "Various".into(),
        genres: "Rock".into(),
        content_type: "Music".into(),
    }
}

#[test]
fn property_scripts_display_the_current_title_and_hide_the_placeholder_during_playback() {
    // A common authoring slip: `=` instead of `===` inside the conditions. The
    // event object must accept the writes in strict mode; only the truthy
    // (PLAYING) assignment selects its branch.
    let assigning = r#"
        'use strict';
        export function mediaPlaybackChanged(change) {
            if ((change.state = MediaPlaybackEvent.PLAYBACK_STOPPED)) {
                thisLayer.visible = false;
            } else if ((change.state = MediaPlaybackEvent.PLAYBACK_PLAYING)) {
                thisLayer.visible = true;
            }
        }
    "#;
    let title = r#"
        'use strict';
        let caption = '';
        export function mediaPropertiesChanged({ title }) { caption = title; }
        export function update() { return caption; }
    "#;
    let placeholder = r#"
        'use strict';
        let idle = true;
        export function mediaPlaybackChanged(change) {
            idle = change.state === MediaPlaybackEvent.PLAYBACK_STOPPED;
        }
        export function update() { thisLayer.visible = idle; }
    "#;
    let mut vm = prepare(
        vec![
            text_layer("assigning", "Indicator", false),
            text_layer("title", "", true),
            text_layer("placeholder", "Idle", true),
        ],
        vec![
            program(0, Binding::Visible, ScriptValue::Bool(false), assigning),
            program(1, Binding::Text, ScriptValue::Text(String::new()), title),
            program(2, Binding::Visible, ScriptValue::Bool(true), placeholder),
        ],
    );
    vm.tick(&tick(
        0,
        vec![properties("Song"), MediaEvent::Playback { state: 1 }],
    ))
    .unwrap();
    let outcome = vm.outcome().unwrap();
    assert!(outcome.diagnostics.is_empty(), "{:?}", outcome.diagnostics);
    assert_eq!(outcome.layers[0].changes.visible, Some(true));
    assert_eq!(outcome.layers[1].changes.text.as_deref(), Some("Song"));
    assert_eq!(outcome.layers[2].changes.visible, Some(false));

    vm.tick(&tick(1, vec![MediaEvent::Playback { state: 0 }]))
        .unwrap();
    assert_eq!(vm.outcome().unwrap().layers[2].changes.visible, Some(true));

    vm.tick(&tick(2, vec![MediaEvent::Playback { state: 2 }]))
        .unwrap();
    assert_eq!(vm.outcome().unwrap().layers[2].changes.visible, Some(false));
}

#[test]
fn each_module_receives_a_distinct_mutable_plain_object() {
    let first = r#"
        'use strict';
        export function mediaPlaybackChanged(event) {
            shared.first = event;
            event.state = 0;
        }
    "#;
    let second = r#"
        let seen;
        export function mediaPlaybackChanged(event) {
            seen = JSON.stringify([event.state, shared.first.state, shared.first !== event,
                Object.getPrototypeOf(event) === Object.prototype]);
        }
        export function update() { return seen; }
    "#;
    let mut vm = prepare(
        vec![
            text_layer("first", "", true),
            text_layer("second", "", true),
        ],
        vec![detached(0, first), detached(1, second)],
    );
    vm.tick(&tick(0, vec![MediaEvent::Playback { state: 1 }]))
        .unwrap();
    let outcome = vm.outcome().unwrap();
    assert!(outcome.diagnostics.is_empty(), "{:?}", outcome.diagnostics);
    assert_eq!(
        outcome.programs[1].value,
        Some(ScriptValue::Text("[1,0,true,true]".into()))
    );
}

#[test]
fn thumbnail_callbacks_receive_fresh_events_and_color_vectors() {
    let first = r#"
        export function mediaThumbnailChanged(event) {
            shared.thumbnail = event;
            event.hasThumbnail = !event.hasThumbnail;
            event.primaryColor.x = -1;
        }
    "#;
    let second = r#"
        let previous, seen;
        export function mediaThumbnailChanged(event) {
            const colors = [event.primaryColor, event.secondaryColor, event.tertiaryColor,
                event.textColor, event.highContrastColor];
            const fresh = shared.thumbnail !== event && shared.thumbnail.primaryColor !== colors[0]
                && (!previous || (previous !== event && previous.primaryColor !== colors[0]));
            seen = JSON.stringify([event.hasThumbnail,
                colors.map(color => [color.x, color.y, color.z]),
                colors.every(color => color instanceof Vec3), fresh]);
            previous = event;
        }
        export function update() { return seen; }
    "#;
    let colors = [
        [1.0, 0.25, 0.0],
        [0.0, 1.0, 0.5],
        [0.75, 0.0, 1.0],
        [1.0; 3],
        [0.5; 3],
    ];
    let mut vm = prepare(
        vec![
            text_layer("first", "", true),
            text_layer("second", "", true),
        ],
        vec![detached(0, first), detached(1, second)],
    );
    for (frame, has_thumbnail, colors) in [(0, true, colors), (1, false, [[0.0; 3]; 5])] {
        let [primary, secondary, tertiary, text, high_contrast] = colors;
        vm.tick(&tick(
            frame,
            vec![MediaEvent::Thumbnail {
                has_thumbnail,
                primary,
                secondary,
                tertiary,
                text,
                high_contrast,
            }],
        ))
        .unwrap();
        let outcome = vm.outcome().unwrap();
        assert!(outcome.diagnostics.is_empty(), "{:?}", outcome.diagnostics);
        let Some(ScriptValue::Text(seen)) = &outcome.programs[1].value else {
            panic!("missing thumbnail callback output");
        };
        let actual: (bool, [[f64; 3]; 5], bool, bool) = serde_json::from_str(seen).unwrap();
        assert_eq!(actual, (has_thumbnail, colors, true, true));
    }
}

#[test]
fn media_events_run_in_input_order_before_cursor_timers_and_update() {
    let source = r#"
        const order = [];
        setTimeout(() => order.push("timer"), 0);
        export function mediaStatusChanged(event) { order.push(event); }
        export function mediaPropertiesChanged(event) { order.push(event); }
        export function mediaPlaybackChanged(event) { order.push(event); }
        export function mediaTimelineChanged(event) { order.push(event); }
        export function cursorMove() { order.push("cursor"); }
        export function update() { return JSON.stringify([...order, "update"]); }
    "#;
    let mut vm = prepare(
        vec![text_layer("trace", "", true)],
        vec![detached(0, source)],
    );
    let mut input = tick(
        0,
        vec![
            MediaEvent::Status { enabled: true },
            MediaEvent::Timeline {
                position: 3.25,
                duration: 100.5,
            },
            properties("Song"),
            MediaEvent::Playback { state: 1 },
        ],
    );
    input.cursor_events.push(CursorEvent {
        kind: CursorEventKind::Move,
        layer: 0,
        captured: false,
        world: [0.0; 3],
        local: [0.0; 3],
    });
    vm.tick(&input).unwrap();
    let outcome = vm.outcome().unwrap();
    let Some(ScriptValue::Text(trace)) = &outcome.programs[0].value else {
        panic!("missing callback trace");
    };
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(trace).unwrap(),
        json!([
            {"enabled": true},
            {"position": 3.25, "duration": 100.5},
            {"title": "Song", "artist": "Band", "subTitle": "Live", "albumTitle": "Album",
                "albumArtist": "Various", "genres": "Rock", "contentType": "Music"},
            {"state": 1},
            "cursor",
            "timer",
            "update"
        ])
    );
}

#[test]
fn thumbnail_colors_must_be_finite_and_normalized() {
    let mut vm = prepare(
        vec![text_layer("listener", "", true)],
        vec![detached(0, "export function mediaThumbnailChanged() {}")],
    );
    for invalid in [1.5, f64::NAN] {
        let event = MediaEvent::Thumbnail {
            has_thumbnail: true,
            primary: [0.0; 3],
            secondary: [0.0; 3],
            tertiary: [0.0; 3],
            text: [0.0; 3],
            high_contrast: [0.0, invalid, 0.0],
        };
        assert_eq!(
            vm.tick(&tick(0, vec![event])),
            Err(SceneError::Invalid("media event thumbnail color"))
        );
    }
}

#[test]
fn playback_constants_are_frozen_on_the_global_object() {
    let source = r#"
        export function update() {
            const descriptor = Object.getOwnPropertyDescriptor(globalThis, "MediaPlaybackEvent");
            return JSON.stringify([MediaPlaybackEvent.PLAYBACK_STOPPED,
                MediaPlaybackEvent.PLAYBACK_PLAYING, MediaPlaybackEvent.PLAYBACK_PAUSED,
                Object.isFrozen(MediaPlaybackEvent), descriptor.writable, descriptor.configurable]);
        }
    "#;
    let mut vm = prepare(
        vec![text_layer("constants", "", true)],
        vec![detached(0, source)],
    );
    vm.tick(&tick(0, Vec::new())).unwrap();
    assert_eq!(
        vm.outcome().unwrap().programs[0].value,
        Some(ScriptValue::Text("[0,1,2,true,false,false]".into()))
    );
}

#[test]
fn a_throwing_media_handler_disables_only_its_module() {
    let throws = r#"
        export function mediaPlaybackChanged() { throw new Error('broken'); }
        export function mediaTimelineChanged() { thisLayer.visible = false; }
    "#;
    let listens = "export function mediaPlaybackChanged() { thisLayer.visible = false; }";
    let mut vm = prepare(
        vec![
            text_layer("broken", "", true),
            text_layer("listener", "", true),
        ],
        vec![detached(0, throws), detached(1, listens)],
    );
    vm.tick(&tick(
        0,
        vec![
            MediaEvent::Playback { state: 1 },
            MediaEvent::Timeline {
                position: 0.0,
                duration: 10.0,
            },
        ],
    ))
    .unwrap();
    let outcome = vm.outcome().unwrap();
    assert!(!outcome.programs[0].live);
    assert!(outcome.programs[1].live);
    assert_eq!(outcome.layers[0].changes.visible, None);
    assert_eq!(outcome.layers[1].changes.visible, Some(false));
}

#[test]
fn media_events_validate_count_state_timeline_and_text_bytes() {
    let mut vm = prepare(
        vec![text_layer("listener", "", true)],
        vec![detached(0, "export function mediaPlaybackChanged() {}")],
    );
    for (events, error) in [
        (
            vec![MediaEvent::Playback { state: 3 }],
            "media event playback state",
        ),
        (
            vec![MediaEvent::Timeline {
                position: f64::NAN,
                duration: 1.0,
            }],
            "media event timeline",
        ),
        (
            vec![MediaEvent::Timeline {
                position: 0.0,
                duration: -1.0,
            }],
            "media event timeline",
        ),
        (
            vec![properties(&"é".repeat(MAX_SCENE_TEXT_BYTES / 2 + 1))],
            "media event text",
        ),
        (
            vec![MediaEvent::Status { enabled: true }; MAX_MEDIA_EVENTS + 1],
            "media event count",
        ),
    ] {
        assert_eq!(vm.tick(&tick(0, events)), Err(SceneError::Invalid(error)));
    }
}
