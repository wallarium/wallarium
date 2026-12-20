use super::{
    tests::{Project, load_live, step, worker},
    *,
};
use crate::media::{Playback, Properties, Snapshot, Thumbnail, Update};
use serde_json::json;
use wlr_script::MediaEvent;

/// Shows the current media title; empty until the first properties event.
const TITLE: &str = r#"
    'use strict';
    let nowPlaying = '';
    export function mediaPropertiesChanged(properties) {
        nowPlaying = properties.title;
    }
    export function update() {
        return nowPlaying;
    }
"#;

fn text_project(source: &str) -> Project {
    Project::new(json!([{
        "text": {"value": "I", "script": source},
        "font": "font.ttf", "pointsize": 12, "origin": "32 16 0"
    }]))
}

fn load_wall(project: &Project) -> LiveScripts {
    load_wall_with(project, None).1
}

fn load_wall_with(
    project: &Project,
    shader_worker: Option<&std::path::Path>,
) -> (wlr_content::Scene, LiveScripts) {
    load(
        &project.resolved(),
        None,
        Some(&worker()),
        Clock::Wall,
        30,
        wlr_content::SceneCpuBudget::default(),
        shader_worker.map(crate::shader_host::ShaderWorker::uncached),
        &wlr_platform::StopToken::default(),
        None,
    )
    .unwrap()
    .expect("not cancelled")
    .expect("scene has scripts")
}

fn input(revision: u64, playback: Playback, at: Instant) -> Inputs {
    Inputs {
        media: Some(Received::new(
            Update {
                revision,
                snapshot: Snapshot {
                    playback,
                    properties: Properties {
                        title: "Song".into(),
                        ..Properties::default()
                    },
                    timeline: None,
                },
                thumbnail: None,
                previous_thumbnail_id: None,
            },
            at,
        )),
        ..Inputs::default()
    }
}

fn text(live: &LiveScripts) -> Option<&str> {
    live.state.outcome().layers[0].changes.text.as_deref()
}

#[test]
fn the_first_live_tick_uses_the_title_received_on_its_first_service_call() {
    let project = text_project(TITLE);
    let mut live = load_wall(&project);
    let now = Instant::now();
    live.service(
        Duration::ZERO,
        true,
        &input(1, Playback::Playing, now),
        now,
        now,
        Default::default(),
        |_, _| None,
    );
    assert!(live.tick_in_flight());
    step(&mut live, 0.0);
    assert_eq!(live.ticks, 1);
    assert_eq!(live.frozen(), None);
    assert_eq!(text(&live), Some("Song"));
}

#[test]
fn a_media_title_layer_recovers_when_the_next_title_can_be_rasterized() {
    let project = Project::new(json!([
        {"id": 1, "text": "Parent", "font": "font.ttf", "pointsize": 3, "origin": "0 0 0"},
        {
            "id": 2, "parent": 1, "name": "Song Title",
            "text": {"value": "Song Title", "script": TITLE},
            "font": "font.ttf", "pointsize": 15, "origin": "32 16 0",
            "limitwidth": true, "maxwidth": 651.9, "limitrows": true, "maxrows": 2,
            "horizontalalign": "left", "verticalalign": "top"
        }
    ]));
    let mut live = load_wall(&project);
    let image = live.layers.image(1).unwrap();
    let now = Instant::now();
    let mut inputs = input(1, Playback::Playing, now);
    let media = inputs.media.as_mut().unwrap();
    media.update.snapshot.properties.title = "🎵 Song".into();
    live.service_at(
        Duration::ZERO,
        true,
        &inputs,
        now,
        |_| now,
        Default::default(),
        |_, _| None,
    );
    step(&mut live, 0.0);
    assert_eq!(live.ticks, 1);
    assert_eq!(live.frozen(), None);
    assert_eq!(
        live.state.outcome().layers[1].changes.text.as_deref(),
        Some("🎵 Song")
    );
    assert!(live.reported.contains("layer 1"));
    assert!(live.dead_images.is_empty());
    assert!(!live.pending.contains_key(&image));

    let title = "Maphupho (Dreams Come True)";
    let next = now + live.interval();
    let mut inputs = input(2, Playback::Playing, next);
    let media = inputs.media.as_mut().unwrap();
    media.update.snapshot.properties.title = title.into();
    live.service_at(
        Duration::from_secs(1),
        true,
        &inputs,
        next,
        |_| next,
        Default::default(),
        |_, _| None,
    );
    step(&mut live, 1.0);
    assert_eq!(live.ticks, 2);
    assert_eq!(live.frozen(), None);
    assert_eq!(
        live.state.outcome().layers[1].changes.text.as_deref(),
        Some(title)
    );
    assert!(live.dead_images.is_empty());
    assert!(live.pending[&image].texture.is_some());
}

#[test]
fn the_first_live_tick_delivers_the_current_cover_palette() {
    let project = text_project(
        r#"
        let seen = '';
        export function mediaThumbnailChanged(event) {
            seen = `${event.hasThumbnail},${event.primaryColor.x.toFixed(3)}`;
        }
        export function update() { return seen; }
    "#,
    );
    let mut live = load_wall(&project);
    let now = Instant::now();
    let mut inputs = input(1, Playback::Playing, now);
    inputs.media.as_mut().unwrap().update.thumbnail = Some(Thumbnail {
        id: 1,
        colors: [[128, 64, 32]; 5],
    });

    live.service_at(
        Duration::ZERO,
        true,
        &inputs,
        now,
        |_| now,
        Default::default(),
        |_, _| None,
    );
    step(&mut live, 0.0);
    assert_eq!(live.ticks, 1);
    assert_eq!(live.frozen(), None);
    assert_eq!(text(&live), Some("true,0.502"));
}

#[test]
fn playback_reveals_the_album_cover_with_the_current_media_texture() {
    use super::tests::{EPOCH, SIZE, gpu, shader_worker};
    use crate::media::ThumbnailImage;
    use std::sync::Arc;
    use wlr_render::{MediaThumbnail, SceneRenderer};

    let project = Project::new(json!([
        {"id": 1, "name": "Background", "image": "models/sq.json",
         "size": "64 32", "origin": "32 16 0", "color": "0 0 1",
         "alpha": {"value": 1.0, "script": r#"
            export function mediaPlaybackChanged(event) {
                thisScene.getLayer("Album Cover").visible =
                    event.state === MediaPlaybackEvent.PLAYBACK_PLAYING;
            }
         "#}},
        {"id": 2, "name": "Album Cover", "image": "models/solid.json",
         "size": "8 8", "origin": "32 16 0", "visible": false,
         "instance": {"usertextures": [{"name": "$mediaThumbnail", "type": "system"}]}},
    ]));
    project.write(
        "models/solid.json",
        br#"{"instanced":true,"material":"materials/sq.json","solidlayer":true}"#,
    );
    let (scene, mut live) = load_wall_with(&project, Some(&shader_worker()));
    let gpu = gpu();
    let mut renderer = SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    let capture =
        |renderer: &mut SceneRenderer| renderer.capture(&gpu, SIZE, Duration::ZERO, EPOCH).unwrap();
    let pixel = |frame: &[u8], x: u32, y: u32| -> [u8; 4] {
        let offset = ((y * SIZE[0] + x) * 4) as usize;
        frame[offset..offset + 4].try_into().unwrap()
    };
    let background = [0, 0, 255, 255];
    let before = capture(&mut renderer);
    assert_eq!(pixel(&before, 32, 16), background);
    assert!(renderer.has_media_thumbnail_slots());

    let now = Instant::now();
    let color = [0, 255, 0, 255];
    let mut inputs = input(1, Playback::Playing, now);
    let media = inputs.media.as_mut().unwrap();
    media.update.thumbnail = Some(Thumbnail {
        id: 1,
        colors: [[0, 255, 0]; 5],
    });
    media.thumbnail = Some(Arc::new(ThumbnailImage {
        id: 1,
        width: 2,
        height: 2,
        rgba: color.repeat(4),
        png: Vec::new(),
    }));
    let cover = media.thumbnail.as_deref().unwrap();
    renderer
        .set_media_thumbnails(
            Some(MediaThumbnail {
                id: cover.id,
                width: cover.width,
                height: cover.height,
                rgba: &cover.rgba,
            }),
            None,
        )
        .unwrap();
    live.service_at(
        Duration::ZERO,
        true,
        &inputs,
        now,
        |_| now,
        Default::default(),
        |_, _| None,
    );
    step(&mut live, 0.0);
    assert_eq!(live.ticks, 1);
    assert_eq!(live.frozen(), None);
    live.commit(&mut renderer, &gpu);

    let after = capture(&mut renderer);
    for y in 14..=18 {
        for x in 30..=34 {
            assert_eq!(pixel(&after, x, y), color, "pixel ({x}, {y})");
        }
    }
    assert_eq!(pixel(&after, 16, 16), background);
}

#[test]
fn an_in_flight_tick_keeps_the_latest_playback_state_for_the_next_tick() {
    let project = text_project(
        r#"
        const seen = [];
        export function mediaPlaybackChanged(event) { seen.push(event.state); }
        export function update() { return seen.join(','); }
    "#,
    );
    let mut live = load_wall(&project);
    let now = Instant::now();
    live.service_at(
        Duration::ZERO,
        true,
        &Inputs::default(),
        now,
        |_| now,
        Default::default(),
        |_, _| None,
    );
    assert!(live.tick_in_flight());

    // Keep the same scene time so polling can finish the outstanding reply
    // without ever queuing a tick between these two inputs.
    for (revision, playback) in [(1, Playback::Paused), (2, Playback::Playing)] {
        live.service_at(
            Duration::ZERO,
            true,
            &input(revision, playback, now),
            now,
            |_| now,
            Default::default(),
            |_, _| None,
        );
        assert_eq!(live.ticks, 1);
    }
    step(&mut live, 0.0);
    assert_eq!(live.frozen(), None);
    assert_eq!(text(&live), Some(""));

    let interval = live.interval();
    for frame in 1..=2 {
        let frame_at = now + interval * frame as u32;
        live.service_at(
            Duration::from_secs(frame),
            true,
            &Inputs::default(),
            frame_at,
            |_| frame_at,
            Default::default(),
            |_, _| None,
        );
        assert_eq!(live.ticks, frame + 1);
        step(&mut live, frame as f64);
        assert_eq!(live.frozen(), None);
        assert_eq!(text(&live), Some("1"));
    }
}

#[test]
fn a_rejected_tick_leaves_its_media_batch_pending_until_acceptance() {
    let project = text_project(TITLE);
    let mut live = load_wall(&project);
    let now = Instant::now();
    let inputs = input(1, Playback::Playing, now);
    live.service_at(
        Duration::ZERO,
        false,
        &inputs,
        now,
        |_| now,
        Default::default(),
        |_, _| None,
    );
    assert_eq!(live.ticks, 0);
    for error in [SceneWorkerError::Busy, SceneWorkerError::InvalidInput] {
        let (tick, _) = live.tick_input(0.0, &Inputs::default(), Default::default(), |_, _| None);
        let result = media::queue_tick(tick, live.media.as_mut(), now, |tick| {
            assert!(tick.media_events.iter().any(
                |event| matches!(event, MediaEvent::Properties { title, .. } if title == "Song")
            ));
            Err(error.clone())
        });
        assert_eq!(result, Err(error));
    }
    step(&mut live, 0.0);
    assert_eq!(live.ticks, 1);
    assert_eq!(live.frozen(), None);
    assert_eq!(text(&live), Some("Song"));
}

fn assert_no_media_in_tick(live: &mut LiveScripts) {
    let now = Instant::now();
    let inputs = input(1, Playback::Playing, now);
    live.service_at(
        Duration::ZERO,
        false,
        &inputs,
        now,
        |_| now,
        Default::default(),
        |_, _| None,
    );
    assert_eq!(live.media_revision, 0);
    let (tick, _) = live.tick_input(0.0, &inputs, Default::default(), |_, _| None);
    media::queue_tick(tick, live.media.as_mut(), now, |tick| {
        assert!(tick.media_events.is_empty());
        Ok(())
    })
    .unwrap();
}

#[test]
fn fixed_clock_capture_ignores_media_input_even_when_the_script_listens() {
    let project = text_project(TITLE);
    let (_scene, mut live) = load_live(&project);
    assert_no_media_in_tick(&mut live);
}

#[test]
fn a_live_scene_without_media_references_ignores_media_input() {
    let project = text_project("export function update(value) { return value; }");
    let mut live = load_wall(&project);
    assert_no_media_in_tick(&mut live);
}
