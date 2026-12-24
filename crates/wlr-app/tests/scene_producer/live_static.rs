use std::time::{Duration, Instant};

use wlr_platform::{
    PhysicalSize, SurfaceInputEvent, SurfaceInputGeometry, SurfaceInputIdentity,
    SurfacePointerEvent, SurfacePointerKind, SurfaceSize,
};
use wlr_render::{Fit, Placement};
use wlr_script::{CursorEvent, CursorEventKind};

use super::{Activity, AudioClock, SceneProducer, Start, scene_service_interval};
use crate::presentation::Content;
use crate::scene_script_host::Factory;
use crate::scene_script_live::{
    Clock, LiveScripts, load,
    tests::{
        EPOCH, Project, SIZE, effect_text, gpu, green_pixels, load_live, load_live_with,
        shader_worker, worker,
    },
};

const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;

fn prepare(gpu: &wlr_render::Gpu, scene: wlr_content::Scene, live: LiveScripts) -> SceneProducer {
    prepare_as(gpu, scene, live, FORMAT)
}

pub(crate) fn prepare_as(
    gpu: &wlr_render::Gpu,
    mut scene: wlr_content::Scene,
    live: LiveScripts,
    format: wgpu::TextureFormat,
) -> SceneProducer {
    let mut scripts = Factory::new(None, 60, None).unwrap();
    scripts.set_live(live);
    let stop = wlr_platform::StopToken::default();
    SceneProducer::prepare(
        gpu,
        format,
        Start {
            scene: &mut scene,
            scripts: &mut scripts,
            management: None,
            stop: &stop,
            monitor: None,
            sound: None,
            placement: wlr_render::Placement::default(),
            images: None,
        },
        0,
    )
    .unwrap()
}

fn tick_in_flight(producer: &mut SceneProducer) -> bool {
    let live = producer.live.as_mut().expect("live script lease").get();
    assert_eq!(live.frozen(), None, "live script worker froze");
    live.tick_in_flight()
}

pub(crate) fn cursor_scene(
    gpu: &wlr_render::Gpu,
    size: [u32; 2],
    centers: &[[u32; 2]],
) -> (SceneProducer, Vec<wlr_content::ImageLayerState>) {
    cursor_scene_with_shake(gpu, size, centers, None)
}

fn cursor_scene_with_shake(
    gpu: &wlr_render::Gpu,
    [width, height]: [u32; 2],
    centers: &[[u32; 2]],
    shake: Option<wlr_content::CameraShake>,
) -> (SceneProducer, Vec<wlr_content::ImageLayerState>) {
    let objects: Vec<_> = centers
        .iter()
        .map(|[x, y]| {
            serde_json::json!({
                "image": "models/sq.json", "size": "8 8",
                "origin": {"value": format!("{x} {y} 0"),
                           "script": "export function cursorDown(event) {}"}
            })
        })
        .collect();
    let project = Project::new(serde_json::json!([]));
    project.write(
        "scene.json",
        &serde_json::to_vec(&serde_json::json!({
            "general": {"orthogonalprojection": {"width": width, "height": height},
                        "clearcolor": "0 0 0"},
            "objects": objects
        }))
        .unwrap(),
    );
    let (mut scene, live) = load(
        &project.resolved(),
        None,
        Some(&worker()),
        Clock::Wall,
        30,
        wlr_content::SceneCpuBudget::default(),
        None,
        &wlr_platform::StopToken::default(),
        None,
    )
    .unwrap()
    .unwrap()
    .unwrap();
    scene.shake = shake;
    let layers = scene
        .images
        .iter()
        .map(|image| wlr_content::ImageLayerState {
            pivot: image.pivot,
            origin: image.origin,
            size: image.size,
            scale: image.scale,
            angles: image.angles,
            color: image.color,
            visible: true,
        })
        .collect();
    let mut producer = prepare(gpu, scene, live);
    producer
        .renderer
        .set_placement(Placement::new(Fit::Cover, [0.0, 0.5]).unwrap());
    producer.commit_live(gpu, 0);
    (producer, layers)
}

pub(crate) fn cursor_geometry(geometry_revision: u64, css_size: [u32; 2]) -> SurfaceInputGeometry {
    let [width, height] = css_size;
    SurfaceInputGeometry {
        identity: SurfaceInputIdentity {
            generation: 1,
            geometry_revision,
        },
        size: SurfaceSize {
            physical: PhysicalSize { width, height },
            css_size,
            scale120: 120,
        },
    }
}

fn cursor_button(
    producer: &mut SceneProducer,
    geometry: SurfaceInputGeometry,
    ordinal: u64,
    kind: SurfacePointerKind,
) {
    producer.surface_input(SurfaceInputEvent::Pointer(SurfacePointerEvent {
        geometry,
        ordinal,
        left_pressed: matches!(kind, SurfacePointerKind::LeftDown { .. }),
        kind,
    }));
}

pub(crate) fn cursor_tick(producer: &mut SceneProducer) -> Vec<CursorEvent> {
    let (tick, consumed) = producer
        .live
        .as_mut()
        .unwrap()
        .get()
        .cursor_tick_for_test(&producer.pointer, &producer.renderer);
    producer.pointer.consume_edges(consumed);
    tick.cursor_events
}

#[test]
fn changing_shake_reuses_cursor_geometry_after_presentation() {
    let gpu = gpu();
    let shake = wlr_content::CameraShake {
        amplitude: 2.0,
        roughness: 0.0,
        speed: 1.0,
    };
    let (mut producer, _) = cursor_scene_with_shake(&gpu, SIZE, &[[8, 16]], Some(shake));
    let mut previous_revision = None;
    let mut initial_capacities = None;
    let mut layer_buffers = std::collections::BTreeSet::new();
    for index in 0..12 {
        let frame = producer
            .produce(&gpu, Duration::from_millis(index * 16), 0, Some(SIZE))
            .unwrap();
        producer.presented(frame.publication());
        let revision = producer.renderer.hit_geometry_revision();
        assert_ne!(previous_revision, Some(revision), "frame {index}");
        previous_revision = Some(revision);

        let geometry = producer.pointer.presented_geometry().unwrap();
        assert_eq!(geometry.revision, revision);
        let capacities = geometry.capacities();
        assert!(capacities[0] > 0, "the scene has a cursor layer");
        assert_eq!(*initial_capacities.get_or_insert(capacities), capacities);
        layer_buffers.insert(geometry.buffer_addresses()[0]);
    }
    // Refilling a recycled snapshot keeps its layer buffer: no buffer per frame.
    assert!(
        layer_buffers.len() <= producer.cursor_geometry_allocations,
        "{} layer buffers for {} snapshots",
        layer_buffers.len(),
        producer.cursor_geometry_allocations,
    );
    assert!(
        producer.cursor_geometry_allocations <= 3,
        "allocated {} cursor snapshots for 12 frames",
        producer.cursor_geometry_allocations,
    );
}

#[test]
fn queued_down_pins_cursor_geometry_across_presentations() {
    let gpu = gpu();
    let (mut producer, mut layers) = cursor_scene(&gpu, SIZE, &[[8, 16]]);
    let geometry = cursor_geometry(1, SIZE);
    producer.surface_input(SurfaceInputEvent::Geometry(geometry));
    let first = producer
        .produce(&gpu, Duration::ZERO, 0, Some(SIZE))
        .unwrap();
    producer.presented(first.publication());
    let down_revision = producer.pointer.presented_geometry().unwrap().revision;
    cursor_button(
        &mut producer,
        geometry,
        1,
        SurfacePointerKind::LeftDown {
            position: [9.0, 16.0],
        },
    );

    // The second frame displaces the snapshot held by the queued Down. The
    // third needs another allocation because the first two are still in use.
    for (millis, x, allocations) in [(16, 40.0, 2), (32, 48.0, 3)] {
        layers[0].origin[0] = x;
        producer
            .renderer
            .set_image_layer(&gpu, 0, &layers[0])
            .unwrap();
        let frame = producer
            .produce(&gpu, Duration::from_millis(millis), 0, Some(SIZE))
            .unwrap();
        assert_eq!(producer.cursor_geometry_allocations, allocations);
        producer.presented(frame.publication());
    }

    let edge = producer.pointer.scene_edges().front().unwrap();
    assert_eq!(edge.geometry.as_ref().unwrap().revision, down_revision);
    assert_ne!(
        producer.pointer.presented_geometry().unwrap().revision,
        down_revision
    );
    let events = cursor_tick(&mut producer);
    assert_eq!(
        events
            .iter()
            .find(|event| event.kind == CursorEventKind::Down),
        Some(&CursorEvent {
            kind: CursorEventKind::Down,
            layer: 0,
            captured: false,
            world: [9.0, 16.0, 0.0],
            local: [5.0, 4.0, 0.0],
        }),
    );
}

#[test]
fn deferred_down_uses_presented_geometry() {
    use CursorEventKind::{Click, Down, Up};

    let gpu = gpu();
    let (mut producer, mut layers) = cursor_scene(&gpu, SIZE, &[[8, 16], [40, 16]]);
    let geometry = cursor_geometry(1, SIZE);
    producer.surface_input(SurfaceInputEvent::Geometry(geometry));
    let frame = producer
        .produce(&gpu, Duration::ZERO, 0, Some(SIZE))
        .unwrap();
    producer.presented(frame.publication());

    // A write to the live renderer can precede the frame that shows it.
    layers[1].origin[0] = 8.0;
    producer
        .renderer
        .set_image_layer(&gpu, 1, &layers[1])
        .unwrap();
    let position = [9.0, 16.0];
    cursor_button(
        &mut producer,
        geometry,
        1,
        SurfacePointerKind::LeftDown { position },
    );

    layers[0].origin[0] = 40.0;
    producer
        .renderer
        .set_image_layer(&gpu, 0, &layers[0])
        .unwrap();
    let frame = producer
        .produce(&gpu, Duration::from_millis(16), 0, Some(SIZE))
        .unwrap();
    producer.presented(frame.publication());

    let down = CursorEvent {
        kind: Down,
        layer: 0,
        captured: false,
        world: [9.0, 16.0, 0.0],
        local: [5.0, 4.0, 0.0],
    };
    let events = cursor_tick(&mut producer);
    assert_eq!(
        events
            .iter()
            .filter(|event| event.kind == Down)
            .collect::<Vec<_>>(),
        [&down]
    );

    cursor_button(
        &mut producer,
        geometry,
        2,
        SurfacePointerKind::LeftUp { position },
    );
    // Deliver the queued release after A moves again.
    layers[0].origin[0] = 48.0;
    producer
        .renderer
        .set_image_layer(&gpu, 0, &layers[0])
        .unwrap();
    let frame = producer
        .produce(&gpu, Duration::from_millis(32), 0, Some(SIZE))
        .unwrap();
    producer.presented(frame.publication());

    let events = cursor_tick(&mut producer);
    assert_eq!(
        events
            .into_iter()
            .filter(|event| matches!(event.kind, Up | Click))
            .collect::<Vec<_>>(),
        [
            CursorEvent {
                kind: Up,
                captured: true,
                // At Up, A's 8-unit quad was centered at x = 40.
                local: [-27.0, 4.0, 0.0],
                ..down
            },
            CursorEvent {
                kind: Up,
                layer: 1,
                ..down
            },
        ]
    );
}

#[test]
fn captured_move_uses_presented_geometry() {
    use CursorEventKind::{Down, Leave, Move};

    let gpu = gpu();
    let (mut producer, mut layers) = cursor_scene(&gpu, SIZE, &[[8, 16]]);
    let geometry = cursor_geometry(1, SIZE);
    producer.surface_input(SurfaceInputEvent::Geometry(geometry));
    let frame = producer
        .produce(&gpu, Duration::ZERO, 0, Some(SIZE))
        .unwrap();
    producer.presented(frame.publication());
    cursor_button(
        &mut producer,
        geometry,
        1,
        SurfacePointerKind::LeftDown {
            position: [9.0, 16.0],
        },
    );
    assert_eq!(cursor_tick(&mut producer).last().unwrap().kind, Down);

    layers[0].origin[0] = 40.0;
    producer
        .renderer
        .set_image_layer(&gpu, 0, &layers[0])
        .unwrap();
    producer.surface_input(SurfaceInputEvent::Pointer(SurfacePointerEvent {
        geometry,
        ordinal: 2,
        left_pressed: true,
        kind: SurfacePointerKind::Move {
            position: [14.0, 16.0],
        },
    }));

    let movement = CursorEvent {
        kind: Move,
        layer: 0,
        captured: true,
        world: [14.0, 16.0, 0.0],
        local: [10.0, 4.0, 0.0],
    };
    assert_eq!(
        cursor_tick(&mut producer),
        [
            CursorEvent {
                kind: Leave,
                captured: false,
                ..movement
            },
            movement,
        ]
    );
}

#[test]
fn resize_cancel_keeps_last_world_position() {
    use CursorEventKind::{Down, Leave, Up};

    let gpu = gpu();
    let original = [200, 100];
    let (mut producer, _) = cursor_scene(&gpu, original, &[[50, 50]]);
    let geometry = cursor_geometry(1, original);
    producer.surface_input(SurfaceInputEvent::Geometry(geometry));
    let frame = producer
        .produce(&gpu, Duration::ZERO, 0, Some(original))
        .unwrap();
    producer.presented(frame.publication());
    cursor_button(
        &mut producer,
        geometry,
        1,
        SurfacePointerKind::LeftDown {
            position: [50.0, 50.0],
        },
    );
    let down = CursorEvent {
        kind: Down,
        layer: 0,
        captured: false,
        world: [50.0, 50.0, 0.0],
        local: [4.0, 4.0, 0.0],
    };
    assert_eq!(cursor_tick(&mut producer).last(), Some(&down));

    let resized = [100, 100];
    producer.surface_input(SurfaceInputEvent::Geometry(cursor_geometry(2, resized)));
    let frame = producer
        .produce(&gpu, Duration::from_millis(16), 0, Some(resized))
        .unwrap();
    producer.presented(frame.publication());
    assert_eq!(
        cursor_tick(&mut producer),
        [
            CursorEvent {
                kind: Leave,
                ..down
            },
            CursorEvent {
                kind: Up,
                captured: true,
                ..down
            },
        ]
    );
}

#[test]
fn leave_after_a_presented_resize_cancels_at_the_presented_point() {
    use crate::scene_pointer::{PointerEdge, SceneEdge};

    let gpu = gpu();
    let original = [200, 100];
    let (mut producer, _) = cursor_scene(&gpu, original, &[[50, 50]]);
    producer.surface_input(SurfaceInputEvent::Geometry(cursor_geometry(1, original)));
    let frame = producer
        .produce(&gpu, Duration::ZERO, 0, Some(original))
        .unwrap();
    producer.presented(frame.publication());

    // The press for the resized surface arrives before the resized frame is shown.
    let resized = [100, 100];
    let geometry = cursor_geometry(2, resized);
    producer.surface_input(SurfaceInputEvent::Geometry(geometry));
    let frame = producer
        .produce(&gpu, Duration::from_millis(16), 0, Some(resized))
        .unwrap();
    cursor_button(
        &mut producer,
        geometry,
        1,
        SurfacePointerKind::LeftDown {
            position: [20.0, 50.0],
        },
    );
    let before = producer.pointer.script_sample();
    producer.presented(frame.publication());
    let presented = producer.pointer.script_sample();
    assert!(presented.is_some());
    assert_ne!(
        before, presented,
        "the resized placement maps the sample elsewhere"
    );

    producer.surface_input(SurfaceInputEvent::Pointer(SurfacePointerEvent {
        geometry,
        ordinal: 2,
        left_pressed: false,
        kind: SurfacePointerKind::Leave,
    }));
    let Some(SceneEdge {
        edge: PointerEdge::Cancel { point },
        ..
    }) = producer.pointer.scene_edges().back()
    else {
        panic!("Leave ends the held press with a Cancel edge");
    };
    assert_eq!(*point, presented);
}

fn update_tick(producer: &mut SceneProducer, time: Duration) -> Vec<Content> {
    let mut publications = Vec::new();
    let now = Instant::now();
    publications.extend(producer.update(time, Activity::Running, now, now).unwrap());
    assert!(
        tick_in_flight(producer),
        "expected a script tick at {time:?}"
    );

    let deadline = Instant::now() + Duration::from_secs(2);
    while tick_in_flight(producer) {
        assert!(Instant::now() < deadline, "no script reply at {time:?}");
        std::thread::sleep(Duration::from_millis(1));
        // The fixed scene time prevents sending a second tick while we poll.
        let now = Instant::now();
        publications.extend(producer.update(time, Activity::Running, now, now).unwrap());
    }
    publications
}

#[test]
fn same_live_text_every_tick_publishes_no_frame_and_a_new_string_publishes_one() {
    let script = "export function update(v){ return engine.runtime < 1.0 ? 'A' : 'B'; }";
    let project = Project::new(serde_json::json!([
        {"text":{"value":"A","script":script},"font":"font.ttf","pointsize":12,"origin":"32 16 0"}
    ]));
    let (scene, live) = load_live(&project);
    let gpu = gpu();
    let mut producer = prepare(&gpu, scene, live);
    assert!(!producer.continuous(), "live text can reuse its last frame");
    let cap = Duration::from_micros(8_333);
    assert_eq!(producer.update_interval(AudioClock::Local, cap), cap);

    producer.commit_live(&gpu, 0);
    producer.produce(&gpu, Duration::ZERO, 0, None).unwrap();
    let initial_uploads = producer.source_upload_count().unwrap();

    for millis in [0, 200, 400, 800] {
        let time = Duration::from_millis(millis);
        assert!(
            update_tick(&mut producer, time).is_empty(),
            "unchanged A at {time:?}"
        );
    }
    let transition = Duration::from_secs(1);
    assert_eq!(update_tick(&mut producer, transition), [Content::Scene]);
    assert_eq!(producer.source_upload_count().unwrap(), initial_uploads);
    producer.commit_live(&gpu, 0);
    assert!(
        producer.source_upload_count().unwrap() > initial_uploads,
        "commit uploads the new text B"
    );
    producer.produce(&gpu, transition, 0, None).unwrap();

    for millis in [1200, 1400, 1600] {
        let time = Duration::from_millis(millis);
        assert!(
            update_tick(&mut producer, time).is_empty(),
            "unchanged B at {time:?}"
        );
    }
}

fn produce_pixels(producer: &mut SceneProducer, gpu: &wlr_render::Gpu, time: Duration) -> Vec<u8> {
    producer.commit_live(gpu, 0);
    let production = producer.produce(gpu, time, EPOCH, None).unwrap();
    let output = gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("static-authored-test-output"),
        size: wgpu::Extent3d {
            width: SIZE[0],
            height: SIZE[1],
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: FORMAT,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    producer
        .compose_current(gpu, &output, production.publication(), None)
        .unwrap();

    let row = SIZE[0] * 4;
    assert_eq!(row % wgpu::COPY_BYTES_PER_ROW_ALIGNMENT, 0);
    let buffer = gpu.device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("static-authored-test-readback"),
        size: u64::from(row) * u64::from(SIZE[1]),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = gpu.device.create_command_encoder(&Default::default());
    encoder.copy_texture_to_buffer(
        output.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &buffer,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(row),
                rows_per_image: Some(SIZE[1]),
            },
        },
        output.size(),
    );
    let submission = gpu.queue.submit([encoder.finish()]);
    let (sender, mapped) = std::sync::mpsc::sync_channel(1);
    buffer
        .slice(..)
        .map_async(wgpu::MapMode::Read, move |result| {
            let _ = sender.send(result);
        });
    gpu.device
        .poll(wgpu::PollType::Wait {
            submission_index: Some(submission),
            timeout: Some(Duration::from_secs(20)),
        })
        .expect("frame readback submission completed");
    mapped
        .recv_timeout(Duration::from_secs(1))
        .expect("frame readback callback")
        .expect("mapped frame readback");
    buffer.slice(..).get_mapped_range().unwrap().to_vec()
}

#[test]
fn live_text_under_a_static_authored_effect_is_not_continuous() {
    let clock = "export function update(v){ return engine.runtime < 1 ? 'I' : 'WWWW'; }";
    let mut text = effect_text(clock);
    // Fit the new string within the synthetic scene at 300 DPI.
    text["pointsize"] = serde_json::json!(2.5);
    let project = Project::new(serde_json::json!([text])).with_green_effect();
    let (scene, live) = load_live_with(&project, Some(&shader_worker()));
    let gpu = gpu();
    let mut producer = prepare(&gpu, scene, live);
    assert!(!producer.continuous());

    let initial = produce_pixels(&mut producer, &gpu, Duration::ZERO);
    let initial_width = producer.renderer.image_texture_extent(0).unwrap()[0];
    assert!(
        !green_pixels(&initial).is_empty(),
        "the authored effect draws green text"
    );
    for time in [Duration::ZERO, Duration::from_millis(500)] {
        assert!(update_tick(&mut producer, time).is_empty());
    }
    let transition = Duration::from_secs(1);
    assert_eq!(update_tick(&mut producer, transition), [Content::Scene]);
    let changed = produce_pixels(&mut producer, &gpu, transition);
    assert!(producer.renderer.image_texture_extent(0).unwrap()[0] > initial_width);
    assert!(!producer.continuous());
    assert_ne!(
        changed, initial,
        "the published frame contains the new text"
    );
    assert!(!green_pixels(&changed).is_empty(), "the effect still draws");
    assert!(update_tick(&mut producer, Duration::from_millis(1500)).is_empty());
}

#[test]
fn live_text_under_a_time_dependent_authored_effect_is_continuous() {
    let text = effect_text("export function update(v){ return v; }");
    let project = Project::new(serde_json::json!([text])).with_green_effect();
    project.write(
        "shaders/green.frag",
        br#"uniform sampler2D g_Texture0;
uniform float g_Time;
varying vec2 uv;
void main() {
    vec4 c = texSample2D(g_Texture0, uv);
    gl_FragColor = vec4(0.0, c.r * (0.5 + 0.5 * sin(g_Time)), 0.0, c.a);
}"#,
    );
    let (scene, live) = load_live_with(&project, Some(&shader_worker()));
    assert!(scene.images[0].effects.iter().any(|effect| {
        matches!(effect, wlr_content::ImageEffect::AuthoredPass(pass)
            if pass.uniforms.iter().any(|uniform| !uniform.time_offsets.is_empty()))
    }));
    let gpu = gpu();
    assert!(prepare(&gpu, scene, live).continuous());
}

#[test]
fn active_camera_shake_keeps_static_text_continuous() {
    let text = effect_text("export function update(v){ return v; }");
    let project = Project::new(serde_json::json!([text])).with_green_effect();
    let (mut scene, live) = load_live_with(&project, Some(&shader_worker()));
    scene.shake = Some(wlr_content::CameraShake {
        amplitude: 2.0,
        roughness: 0.0,
        speed: 1.0,
    });
    let gpu = gpu();
    assert!(prepare(&gpu, scene, live).continuous());
}

/// Neither changes the picture: sound never reaches it, and bloom only processes
/// the finished frame.
#[test]
fn sound_and_bloom_do_not_make_a_still_picture_continuous() {
    let project = Project::new(serde_json::json!([
        effect_text("export function update(v){ return v; }"),
        {"sound": ["tone.ogg"], "playbackmode": "loop", "volume": 1.0}
    ]))
    .with_green_effect();
    project.write(
        "tone.ogg",
        include_bytes!("../../../../fixtures/web/audio-codecs/tone.ogg"),
    );
    let (mut scene, live) = load_live_with(&project, Some(&shader_worker()));
    assert_eq!(scene.sounds.len(), 1);
    scene.bloom = Some(wlr_content::BloomSettings {
        strength: 2.0,
        threshold: 0.65,
    });
    let gpu = gpu();
    let mut producer = prepare(&gpu, scene, live);
    assert!(!producer.continuous());
    let first = produce_pixels(&mut producer, &gpu, Duration::ZERO);
    assert!(!producer.continuous());
    let later = produce_pixels(&mut producer, &gpu, Duration::from_secs(3));
    assert_eq!(first, later, "the frames it no longer draws were the same");
}

/// The answer follows what is drawn: an animated layer costs frames only while
/// it is shown.
#[test]
fn an_animated_layer_makes_frames_continuous_only_while_it_is_shown() {
    let mut text = effect_text(
        "export function update(v){ return engine.runtime < 1 || engine.runtime >= 2; }",
    );
    let script = text["text"]["script"].take();
    text["text"] = serde_json::json!("I");
    text["visible"] = serde_json::json!({"value": true, "script": script});
    let project =
        Project::new(serde_json::json!([{"image": "models/sq.json"}, text])).with_green_effect();
    project.write(
        "shaders/green.frag",
        br#"uniform sampler2D g_Texture0;
uniform float g_Time;
varying vec2 uv;
void main() {
    vec4 c = texSample2D(g_Texture0, uv);
    gl_FragColor = vec4(0.0, c.r * (0.5 + 0.5 * sin(g_Time)), 0.0, c.a);
}"#,
    );
    let (scene, live) = load_live_with(&project, Some(&shader_worker()));
    let gpu = gpu();
    let mut producer = prepare(&gpu, scene, live);
    for (time, shown) in [(0, true), (1, false), (2, true)] {
        let time = Duration::from_secs(time);
        update_tick(&mut producer, time);
        produce_pixels(&mut producer, &gpu, time);
        assert_eq!(producer.continuous(), shown, "at {time:?}");
    }
}

#[test]
fn a_static_effect_can_reuse_still_raw_but_needs_frames_for_animated_raw() {
    use image::ImageEncoder;
    use std::{collections::BTreeMap, fs};
    use wlr_content::{ImageEffect, ImageSource, SceneCpuBudget};

    const SIDE: u32 = 2;
    let project = Project::new(serde_json::json!([{
        "image": "models/sq.json",
        "size": [SIDE, SIDE],
        "effects": [{"file": "green-effect.json", "passes": [{}]}]
    }]))
    .with_green_effect();
    project.write(
        "project.json",
        br#"{"type":"scene","file":"scene.json","general":{"properties":{"picture":{"type":"scenetexture","value":""}}}}"#,
    );
    project.write(
        "materials/sq.json",
        br#"{"passes":[{"shader":"genericimage2","blending":"translucent","textures":["white"],"usertextures":["picture"]}]}"#,
    );

    let mut png = Vec::new();
    image::codecs::png::PngEncoder::new(&mut png)
        .write_image(
            &[255; (SIDE * SIDE * 4) as usize],
            SIDE,
            SIDE,
            image::ExtendedColorType::Rgba8,
        )
        .unwrap();
    let mut gif = Vec::new();
    image::codecs::gif::GifEncoder::new(&mut gif)
        .encode_frames([[255, 255, 255, 255], [0, 0, 255, 255]].map(|pixel| {
            image::Frame::from_parts(
                image::RgbaImage::from_pixel(SIDE, SIDE, image::Rgba(pixel)),
                0,
                0,
                image::Delay::from_numer_denom_ms(20, 1),
            )
        }))
        .unwrap();

    let preset = project.root().join("preset");
    fs::create_dir_all(preset.join("files")).unwrap();
    let shader_worker = shader_worker();
    let gpu = gpu();
    let stop = wlr_platform::StopToken::default();
    for (path, bytes, count) in [("files/still.png", png, 1), ("files/animated.gif", gif, 2)] {
        fs::write(preset.join(path), bytes).unwrap();
        fs::write(
            preset.join("project.json"),
            serde_json::to_vec(&serde_json::json!({
                "dependency": "base",
                "preset": {"picture": path}
            }))
            .unwrap(),
        )
        .unwrap();
        let resolved =
            wlr_content::resolve_project_with_preset(project.root(), &preset, &BTreeMap::new())
                .expect("resolve the preset with a scene texture import");
        let mut scene = crate::shader_host::load_scene_with_budget(
            &resolved,
            None,
            crate::shader_host::ShaderWorker::uncached(&shader_worker),
            &stop,
            None,
            SceneCpuBudget::default(),
        )
        .expect("load the image layer and compile its authored effect")
        .expect("scene preparation was not cancelled");

        let layer = &scene.images[0];
        let ImageSource::Raw(source) = &layer.source else {
            panic!("expected a Raw source for {path}");
        };
        assert_eq!(source.frame_count(), count, "{path}");
        assert!(
            matches!(layer.effects.as_slice(), [ImageEffect::AuthoredPass(_)]),
            "expected the green authored effect on {path}"
        );

        let mut scripts = Factory::new(None, 60, None).unwrap();
        let producer = SceneProducer::prepare(
            &gpu,
            FORMAT,
            Start {
                scene: &mut scene,
                scripts: &mut scripts,
                management: None,
                stop: &stop,
                monitor: None,
                sound: None,
                placement: wlr_render::Placement::default(),
                images: None,
            },
            0,
        )
        .unwrap();
        assert_eq!(producer.continuous(), count > 1, "{path}");
    }
}

#[test]
fn discarded_animation_does_not_force_continuous_frames() {
    use wlr_content::{
        ImageSource, RawImageSource, TextureAddress, TextureFilter, TextureSampling,
    };

    let project = Project::new(serde_json::json!([
        {"image": "models/sq.json"},
        {"image": "models/sq.json", "alpha": {
            "value": 1.0,
            "animation": {
                "c0": [{"frame": 0, "value": 1.0}, {"frame": 1, "value": 0.5}],
                "options": {"fps": 1, "length": 1, "mode": "single"}
            }
        }}
    ]));
    let mut scene = wlr_content::load_scene(project.root(), None).unwrap();
    assert!(matches!(scene.property_animations.as_slice(), [binding] if binding.image == 1));

    let mut gif = Vec::new();
    image::codecs::gif::GifEncoder::new(&mut gif)
        .encode_frames(
            [[255, 0, 0, 255], [0, 0, 255, 255]].map(|pixel| {
                image::Frame::new(image::RgbaImage::from_pixel(2, 2, image::Rgba(pixel)))
            }),
        )
        .unwrap();
    let raw = wlr_content::decode_raw_image(&gif, "layer.gif", Default::default(), &mut || Ok(()))
        .unwrap();
    assert_eq!(raw.frame_count(), 2);
    scene.images[1].source = ImageSource::Raw(RawImageSource::new(
        raw,
        TextureSampling {
            address: TextureAddress::ClampToEdge,
            mag: TextureFilter::Linear,
            min: TextureFilter::Linear,
            mip: TextureFilter::Linear,
        },
    ));
    // The script-free loader omits hidden layers, so hide the optional image after loading.
    scene.images[1].initially_visible = false;

    let gpu = gpu();
    let mut scripts = Factory::new(None, 60, None).unwrap();
    let stop = wlr_platform::StopToken::default();
    for (reserved_bytes, discarded) in [(0, 2..2), (wlr_render::SCENE_GPU_PROFILE_BYTES, 1..2)] {
        let mut producer = SceneProducer::prepare(
            &gpu,
            FORMAT,
            Start {
                scene: &mut scene,
                scripts: &mut scripts,
                management: None,
                stop: &stop,
                monitor: None,
                sound: None,
                placement: wlr_render::Placement::default(),
                images: None,
            },
            reserved_bytes,
        )
        .unwrap();
        assert_eq!(producer.renderer.discarded_images(), discarded);
        producer.produce(&gpu, Duration::ZERO, EPOCH, None).unwrap();
        assert_eq!(
            producer.continuous(),
            discarded.is_empty(),
            "discarded images {discarded:?}"
        );
    }
}

#[test]
fn live_script_service_is_capped_like_continuous_rendering() {
    let service = Duration::from_millis(100);
    let normal = Duration::from_secs(1) / 144;
    let reduced = Duration::from_secs(1) / 15;
    let low = Duration::from_secs(1) / 5;
    assert_eq!(scene_service_interval(None, normal, true, false), normal);
    assert_eq!(scene_service_interval(None, normal, false, true), normal);
    assert_eq!(scene_service_interval(None, reduced, false, true), reduced);
    assert_eq!(scene_service_interval(None, low, false, true), low);
    assert_eq!(scene_service_interval(None, normal, false, false), service);

    let audio = Duration::from_millis(34);
    assert_eq!(
        scene_service_interval(Some(audio), reduced, false, true),
        audio
    );
}
