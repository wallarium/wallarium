use super::*;
use CursorEventKind::{Click, Down, Enter, Leave, Move, Up};

const A: u32 = 1;
const B: u32 = 4;

fn geometry(_: Option<usize>, layer: u32, [x, y]: [f64; 2]) -> Option<CursorQuad> {
    let left = match layer {
        A => 0.0,
        B => 4.0,
        _ => return None,
    };
    Some(CursorQuad {
        uv: [(x - left) / 8.0, y / 8.0],
        size: [16.0, 4.0],
        inside_clip: true,
    })
}

fn at(pointer: &mut PointerDispatch, x: f64, edges: &[PointerEdge]) -> Vec<CursorEvent> {
    let (events, consumed) = pointer.events(
        Some([x, 4.0]),
        true,
        edges,
        &BTreeSet::from([B, A]),
        geometry,
    );
    assert_eq!(consumed, edges.len());
    events
}

fn down(x: f64) -> PointerEdge {
    PointerEdge::Down {
        point: Some([x, 4.0]),
    }
}

fn up(x: f64) -> PointerEdge {
    PointerEdge::Up {
        point: Some([x, 4.0]),
    }
}

fn kinds(events: &[CursorEvent]) -> Vec<(CursorEventKind, u32)> {
    events
        .iter()
        .map(|event| (event.kind, event.layer))
        .collect()
}

#[test]
fn a_press_only_captures_hit_layers_and_releases_outside() {
    let mut pointer = PointerDispatch::default();
    assert_eq!(kinds(&at(&mut pointer, 2.0, &[])), [(Enter, A), (Move, A)]);
    assert_eq!(
        at(&mut pointer, 2.0, &[down(2.0)]),
        [CursorEvent {
            kind: Down,
            layer: A,
            captured: false,
            world: [2.0, 4.0, 0.0],
            local: [4.0, 2.0, 0.0],
        }]
    );
    let outside = at(&mut pointer, -2.0, &[]);
    assert_eq!(kinds(&outside), [(Leave, A), (Move, A)]);
    assert!(outside[1].captured);
    assert_eq!(outside[1].local, [-4.0, 2.0, 0.0]);
    let release = at(&mut pointer, -2.0, &[up(-2.0)]);
    assert_eq!(kinds(&release), [(Up, A)]);
    assert!(release[0].captured);
    assert!(at(&mut pointer, -3.0, &[]).is_empty());
}

/// A cursor layer inside a passthrough composition group that clips it.
fn clipped_cursor_project() -> crate::scene_script_live::tests::Project {
    let project = crate::scene_script_live::tests::Project::new(serde_json::json!([
        {"id": 1, "image": "models/compose.json", "origin": "1 1 0", "size": "2 2"},
        {"id": 2, "image": "models/sq.json", "parent": 1, "size": "4 4",
         "origin": {"value": "1 1 0", "script": "export function cursorDown(event) {}"}}
    ]));
    project.write(
        "models/compose.json",
        br#"{"material":"materials/compose.json","passthrough":true}"#,
    );
    project.write(
        "materials/compose.json",
        br#"{"passes":[{"shader":"compose","blending":"translucent","textures":["_rt_FullFrameBuffer"]}]}"#,
    );
    project.write(
        "shaders/compose.vert",
        b"uniform mat4 g_ModelViewProjectionMatrix;
          attribute vec3 a_Position;
          attribute vec2 a_TexCoord;
          varying vec3 v_ScreenCoord;
          void main() {
              v_ScreenCoord = mul(vec4(a_Position, 1.0), g_ModelViewProjectionMatrix).xyw;
              gl_Position = vec4(a_TexCoord * 2.0 - 1.0, 0.0, 1.0);
          }",
    );
    project.write(
        "shaders/compose.frag",
        b"uniform sampler2D g_Texture0;
          varying vec3 v_ScreenCoord;
          void main() {
              vec2 uv = v_ScreenCoord.xy / v_ScreenCoord.z * 0.5 + 0.5;
              gl_FragColor = texSample2D(g_Texture0, uv);
          }",
    );
    project
}

#[test]
fn refill_cursor_geometry_reuses_layer_and_clip_buffers() {
    use crate::scene_script_live::{
        CursorGeometry,
        tests::{gpu, load_live_with, shader_worker},
    };
    use wlr_render::SceneRenderer;

    let project = clipped_cursor_project();
    let (mut scene, mut live) = load_live_with(&project, Some(&shader_worker()));
    let gpu = gpu();
    let mut renderer = live
        .prepare_scene(&mut scene, |scene| {
            SceneRenderer::new(&gpu, scene, wgpu::TextureFormat::Rgba8Unorm)
        })
        .unwrap();
    let mut geometry = CursorGeometry::default();
    live.refill_cursor_geometry(&renderer, &mut geometry);
    let capacities = geometry.capacities();
    assert!(capacities[0] > 0, "the scene has a cursor layer");
    assert!(
        capacities[1] > 0,
        "the cursor layer is clipped by its group"
    );
    let addresses = geometry.buffer_addresses();
    let revision = geometry.revision;

    // The passthrough group cannot be placed live; move the clipped cursor layer.
    assert_eq!(scene.images.len(), 2, "the group and its cursor layer");
    let layer = &scene.images[1];
    let mut moved = wlr_content::ImageLayerState {
        pivot: layer.pivot,
        origin: layer.origin,
        size: layer.size,
        scale: layer.scale,
        angles: layer.angles,
        color: layer.color,
        visible: true,
    };
    for step in [0.25_f32, 0.5, 0.75] {
        moved.origin[0] = layer.origin[0] + step;
        renderer.set_image_layer(&gpu, 1, &moved).unwrap();
        live.refill_cursor_geometry(&renderer, &mut geometry);
        assert_ne!(geometry.revision, revision, "step {step}");
        assert_eq!(geometry.capacities(), capacities, "step {step}");
        assert_eq!(geometry.buffer_addresses(), addresses, "step {step}");
    }
}

#[test]
fn group_clip_limits_hover_but_preserves_capture_coordinates() {
    use crate::scene_script_live::{
        Clock, FrameInputs, Inputs,
        tests::{SIZE, gpu, load_live_with, shader_worker},
    };
    use std::time::Duration;
    use wlr_render::SceneRenderer;

    let project = clipped_cursor_project();
    let (mut scene, mut live) = load_live_with(&project, Some(&shader_worker()));
    let gpu = gpu();
    let mut renderer = live
        .prepare_scene(&mut scene, |scene| {
            SceneRenderer::new(&gpu, scene, wgpu::TextureFormat::Rgba8Unorm)
        })
        .unwrap();
    let frame = renderer.capture(&gpu, SIZE, Duration::ZERO, 0).unwrap();
    let rgba = |x, y| {
        let start = ((SIZE[1] as usize - 1 - y) * SIZE[0] as usize + x) * 4;
        &frame[start..start + 4]
    };
    assert_eq!(rgba(1, 1), &[255, 255, 255, 255]);
    assert_eq!(rgba(3, 3), &[0, 0, 0, 255]);

    live.clock = Clock::Wall;
    assert_eq!(live.cursor_layers.len(), 1);
    let layer = *live.cursor_layers.first().unwrap();
    let [width, height] = SIZE.map(f64::from);
    let normalized = |[x, y]: [f64; 2]| [x / width, 1.0 - y / height];
    let retained = live.cursor_geometry(&renderer);
    let mut at = |renderer: &SceneRenderer, point, edge: Option<PointerEdge>| {
        let inputs = Inputs {
            pointer: Some(normalized(point)),
            pointer_inside: true,
            pointer_edges: edge.into_iter().collect(),
            ..Inputs::default()
        };
        let (tick, consumed) = live.tick_input(
            0.0,
            FrameInputs {
                inputs: &inputs,
                clip_renderer: Some(renderer),
                surface: None,
            },
            renderer.hit_geometry_revision(),
            |image, point| renderer.image_quad_point(image, point),
        );
        assert_eq!(consumed, inputs.pointer_edges.len());
        tick.cursor_events
    };
    let inside = [1.0, 1.0];
    let outside = [3.0, 3.0];
    assert!(retained.quad(layer, inside).unwrap().inside_clip);
    assert!(!retained.quad(layer, outside).unwrap().inside_clip);
    let down = |point| {
        Some(PointerEdge::Down {
            point: Some(normalized(point)),
        })
    };
    assert!(at(&renderer, outside, down(outside)).is_empty());
    let press = at(&renderer, inside, down(inside));
    assert_eq!(
        kinds(&press),
        [(Enter, layer), (Move, layer), (Down, layer)]
    );
    assert_eq!(press[2].local, [1.0, 1.0, 0.0]);
    let release = at(
        &renderer,
        outside,
        Some(PointerEdge::Up {
            point: Some(normalized(outside)),
        }),
    );
    assert_eq!(
        kinds(&release),
        [(Leave, layer), (Move, layer), (Up, layer)]
    );
    for event in &release[1..] {
        assert!(event.captured);
        assert_eq!(event.local, [3.0, 3.0, 0.0]);
    }

    assert_eq!(
        kinds(&at(&renderer, inside, None)),
        [(Enter, layer), (Move, layer)]
    );
    let group = &scene.images[0];
    let hidden = wlr_content::ImageLayerState {
        pivot: group.pivot,
        origin: group.origin,
        size: group.size,
        scale: group.scale,
        angles: group.angles,
        color: group.color,
        visible: false,
    };
    renderer.set_image_layer(&gpu, 0, &hidden).unwrap();
    assert_eq!(kinds(&at(&renderer, inside, None)), [(Leave, layer)]);
    assert!(retained.quad(layer, inside).unwrap().inside_clip);
    assert!(
        !live
            .cursor_geometry(&renderer)
            .quad(layer, inside)
            .unwrap()
            .inside_clip
    );
}

#[test]
fn overlapping_layers_both_receive_events_and_only_the_matching_release_clicks() {
    let mut pointer = PointerDispatch::default();
    assert_eq!(
        kinds(&at(&mut pointer, 6.0, &[down(6.0)])),
        [
            (Enter, A),
            (Enter, B),
            (Move, A),
            (Move, B),
            (Down, A),
            (Down, B)
        ]
    );
    let release = at(&mut pointer, 2.0, &[up(2.0)]);
    assert_eq!(
        kinds(&release),
        [
            (Leave, B),
            (Move, A),
            (Move, B),
            (Up, A),
            (Up, B),
            (Click, A)
        ]
    );
    assert!(!release[3].captured);
    assert_eq!(kinds(&at(&mut pointer, 3.0, &[])), [(Move, A)]);
}

#[test]
fn crossing_to_another_layer_leaves_before_entering_and_releases_to_both() {
    let mut pointer = PointerDispatch::default();
    at(&mut pointer, 2.0, &[down(2.0)]);
    assert_eq!(
        kinds(&at(&mut pointer, 10.0, &[up(10.0)])),
        [
            (Leave, A),
            (Enter, B),
            (Move, A),
            (Move, B),
            (Up, A),
            (Up, B)
        ]
    );
    assert!(at(&mut pointer, 10.0, &[]).is_empty());
}

#[test]
fn lost_pointer_releases_using_its_last_position_even_if_the_quad_disappeared() {
    let mut pointer = PointerDispatch::default();
    at(&mut pointer, 2.0, &[down(2.0)]);
    // The quad shifts right while the cursor stays at the press position.
    let (events, consumed) = pointer.events(
        Some([2.0, 4.0]),
        true,
        &[],
        &BTreeSet::from([A, B]),
        |edge, layer, [x, y]| geometry(edge, layer, [x - 1.0, y]),
    );
    assert!(events.is_empty());
    assert_eq!(consumed, 0);

    let (events, consumed) = pointer.events(
        None,
        false,
        &[PointerEdge::Cancel { point: None }],
        &BTreeSet::from([A, B]),
        |_, _, _| None,
    );
    assert_eq!(consumed, 1);
    assert_eq!(kinds(&events), [(Leave, A), (Up, A)]);
    assert!(events[1].captured);
    assert_eq!(events[1].world, [2.0, 4.0, 0.0]);
    assert_eq!(events[1].local, [2.0, 2.0, 0.0]);
    assert_eq!(kinds(&at(&mut pointer, 2.0, &[])), [(Enter, A)]);
}

#[test]
fn a_new_down_releases_a_capture_whose_up_was_dropped() {
    let mut pointer = PointerDispatch::default();
    at(&mut pointer, 2.0, &[down(2.0)]);
    let events = at(&mut pointer, 10.0, &[down(10.0)]);
    assert_eq!(
        kinds(&events),
        [(Leave, A), (Enter, B), (Move, B), (Up, A), (Down, B)]
    );
    assert!(events[3].captured);
    assert_eq!(events[3].world, [2.0, 4.0, 0.0]);
    assert_eq!(events[3].local, [4.0, 2.0, 0.0]);
    assert_eq!(
        kinds(&at(&mut pointer, 10.0, &[up(10.0)])),
        [(Up, B), (Click, B)]
    );
}

#[test]
fn an_up_whose_down_was_dropped_reaches_hovered_layers_without_a_click() {
    let mut pointer = PointerDispatch::default();
    assert_eq!(
        kinds(&at(&mut pointer, 6.0, &[up(6.0)])),
        [
            (Enter, A),
            (Enter, B),
            (Move, A),
            (Move, B),
            (Up, A),
            (Up, B)
        ]
    );
}

#[test]
fn the_event_cap_defers_the_last_release_of_six_clicks() {
    let mut pointer = PointerDispatch::default();
    let candidates: BTreeSet<_> = (0..128).collect();
    let layer_count = candidates.len();
    let point = Some([2.0, 4.0]);
    let geometry = |_, _, _| {
        Some(CursorQuad {
            uv: [0.5; 2],
            size: [1.0; 2],
            inside_clip: true,
        })
    };
    let (hover, consumed) = pointer.events(point, true, &[], &candidates, geometry);
    assert_eq!(consumed, 0);
    assert_eq!(
        kinds(&hover),
        [Enter, Move]
            .into_iter()
            .flat_map(|kind| candidates.iter().map(move |&layer| (kind, layer)))
            .collect::<Vec<_>>()
    );

    let edges = [down(2.0), up(2.0)].repeat(6);
    let (mut events, consumed) =
        pointer.events(Some([3.0, 4.0]), true, &edges, &candidates, geometry);
    assert_eq!(consumed, 11);
    assert_eq!(events.len(), MAX_CURSOR_EVENTS);
    assert!(
        events[events.len() - layer_count..]
            .iter()
            .all(|event| event.kind == Down)
    );
    assert_eq!(pointer.pressed.len(), layer_count);
    assert_eq!(pointer.last_position, point);

    let (release, consumed) =
        pointer.events(point, true, &edges[consumed..], &candidates, geometry);
    assert_eq!(consumed, 1);
    assert_eq!(
        kinds(&release),
        [Up, Click]
            .into_iter()
            .flat_map(|kind| candidates.iter().map(move |&layer| (kind, layer)))
            .collect::<Vec<_>>()
    );
    events.extend(release);
    for layer in candidates {
        let delivered: Vec<_> = events
            .iter()
            .filter(|event| event.layer == layer)
            .map(|event| event.kind)
            .collect();
        assert_eq!(delivered, [Down, Up, Click].repeat(6), "layer {layer}");
    }
    assert!(pointer.pressed.is_empty());
}

#[test]
fn oversized_first_steps_still_drain_the_edge_queue() {
    let mut pointer = PointerDispatch::default();
    let candidates: BTreeSet<_> = (0..MAX_CURSOR_EVENTS as u32).collect();
    let point = Some([2.0, 4.0]);
    let cancel_point = Some([3.0, 4.0]);
    let geometry = |_, _, _| {
        Some(CursorQuad {
            uv: [0.5; 2],
            size: [1.0; 2],
            inside_clip: true,
        })
    };
    let edges = [
        down(2.0),
        PointerEdge::Cancel {
            point: cancel_point,
        },
        PointerEdge::Cancel { point: None },
    ];

    let (events, consumed) = pointer.events(point, true, &edges, &candidates, geometry);
    assert_eq!(consumed, 1);
    assert_eq!(events.len(), MAX_CURSOR_EVENTS);
    assert_eq!(pointer.pressed.len(), candidates.len());
    assert_eq!(pointer.last_position, point);

    let mut pending = &edges[consumed..];
    while !pending.is_empty() {
        let (events, consumed) = pointer.events(point, true, pending, &candidates, geometry);
        assert!((1..=pending.len()).contains(&consumed));
        assert!(events.len() <= MAX_CURSOR_EVENTS);
        pending = &pending[consumed..];
    }
    assert!(pointer.pressed.is_empty());
    assert!(pointer.hovered.is_empty());
    assert_eq!(pointer.last_position, cancel_point);
}
