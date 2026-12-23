//! Live SceneScript cycle on synthetic projects: a real script worker child,
//! the real loader and an offscreen renderer (no Steam assets, no window).
use super::*;
use std::{
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
};
use wlr_platform::{
    PhysicalSize, SurfaceInputEvent, SurfaceInputGeometry, SurfaceInputIdentity,
    SurfacePointerEvent, SurfacePointerKind, SurfaceSize,
};
use wlr_render::{Fit, Placement};
use wlr_script::{CursorEvent, CursorEventKind};

use crate::{scene_pointer::ScenePointer, scene_producer::script_pointer_inputs};

pub(crate) const EPOCH: u64 = 86_400_000 + 3_600_000 * 13 + 60_000 * 7;
pub(crate) const SIZE: [u32; 2] = [64, 32];
static NEXT: AtomicUsize = AtomicUsize::new(0);

/// The worker ELF beside the test binary (built with the workspace) or the
/// one specified in the environment. A missing binary is a setup error.
pub(crate) fn worker() -> PathBuf {
    if let Some(path) = std::env::var_os("WLR_APP_SCRIPT_WORKER") {
        return PathBuf::from(path);
    }
    let exe = std::env::current_exe().expect("test executable path");
    exe.ancestors()
        .flat_map(|dir| {
            [
                dir.join("wlr-script-worker"),
                dir.join("debug/wlr-script-worker"),
            ]
        })
        .find(|path| path.is_file())
        .expect(
            "build the script worker first: cargo build -p wlr-script (or set WLR_APP_SCRIPT_WORKER)",
        )
}

pub(crate) struct Project(PathBuf);
impl Project {
    pub(crate) fn new(objects: serde_json::Value) -> Self {
        Self::with_size(objects, SIZE)
    }

    fn with_size(objects: serde_json::Value, [width, height]: [u32; 2]) -> Self {
        let root = std::env::temp_dir().join(format!(
            "wlr-live-script-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        for dir in ["models", "materials", "shaders"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let write = |name: &str, bytes: &[u8]| std::fs::write(root.join(name), bytes).unwrap();
        write(
            "shaders/genericimage2.vert",
            include_bytes!("../../../wlr-content/src/shader/reference/genericimage2.vert"),
        );
        write(
            "shaders/genericimage2.frag",
            include_bytes!("../../../wlr-content/src/shader/reference/genericimage2.frag"),
        );
        write(
            "font.ttf",
            include_bytes!("../../../../fixtures/fonts/dejavu-sans/DejaVuSans.ttf"),
        );
        write(
            "project.json",
            br#"{"type":"scene","title":"live script","file":"scene.json"}"#,
        );
        write("models/sq.json", br#"{"material":"materials/sq.json"}"#);
        write(
            "materials/sq.json",
            br#"{"passes":[{"shader":"genericimage2","blending":"translucent","textures":["white"]}]}"#,
        );
        write("materials/white.tex", &white_tex());
        write(
            "scene.json",
            &serde_json::to_vec(&serde_json::json!({
                "general": {"orthogonalprojection": {"width": width, "height": height},
                            "clearcolor": "0 0 0"},
                "objects": objects
            }))
            .unwrap(),
        );
        Self(root)
    }
    pub(crate) fn write(&self, name: &str, bytes: &[u8]) {
        std::fs::write(self.0.join(name), bytes).unwrap();
    }
    pub(crate) fn root(&self) -> &std::path::Path {
        &self.0
    }
    /// A first-party authored effect that moves red coverage into green.
    pub(crate) fn with_green_effect(self) -> Self {
        self.write(
            "green-effect.json",
            br#"{"passes":[{"material":"materials/green.json"}]}"#,
        );
        self.write(
            "materials/green.json",
            br#"{"passes":[{"shader":"green","textures":[null]}]}"#,
        );
        self.write("shaders/green.vert", b"attribute vec3 a_Position; attribute vec2 a_TexCoord; uniform mat4 g_ModelViewProjectionMatrix; varying vec2 uv; void main(){gl_Position=mul(vec4(a_Position,1.0),g_ModelViewProjectionMatrix);uv=a_TexCoord;}");
        self.write("shaders/green.frag", b"uniform sampler2D g_Texture0; varying vec2 uv; void main(){vec4 c=texSample2D(g_Texture0,uv);gl_FragColor=vec4(0.0,c.r,0.0,c.a);}");
        self
    }
    pub(crate) fn resolved(&self) -> ResolvedProject {
        wlr_content::resolve_project(&self.0, &std::collections::BTreeMap::new()).unwrap()
    }
}
impl Drop for Project {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// 2x2 opaque white RGBA TEX.
fn white_tex() -> Vec<u8> {
    let mut out = b"TEXV0005\0TEXI0001\0".to_vec();
    for n in [0u32, 2, 2, 2, 2, 2, 0] {
        out.extend_from_slice(&n.to_le_bytes());
    }
    out.extend_from_slice(b"TEXB0001\0");
    for n in [1u32, 1, 2, 2, 16] {
        out.extend_from_slice(&n.to_le_bytes());
    }
    out.extend_from_slice(&[255; 16]);
    out
}

pub(crate) fn square(script: &str) -> serde_json::Value {
    square_at([8.0, 16.0], script)
}

fn square_at([x, y]: [f64; 2], script: &str) -> serde_json::Value {
    serde_json::json!({
        "image": "models/sq.json", "size": "8 8",
        "origin": {"value": format!("{x} {y} 0"), "script": script}
    })
}

/// The shader worker ELF beside the test binary or the one specified in the environment.
pub(crate) fn shader_worker() -> PathBuf {
    if let Some(path) = std::env::var_os("WLR_SHADER_WORKER") {
        return PathBuf::from(path);
    }
    let exe = std::env::current_exe().expect("test executable path");
    exe.ancestors()
        .flat_map(|dir| {
            [
                dir.join("wlr-shader-worker"),
                dir.join("debug/wlr-shader-worker"),
            ]
        })
        .find(|path| path.is_file())
        .expect(
            "build the shader worker first: cargo build -p wlr-shader-worker (or set WLR_SHADER_WORKER)",
        )
}

pub(crate) fn load_live(project: &Project) -> (wlr_content::Scene, LiveScripts) {
    load_live_with(project, None)
}

pub(crate) fn load_live_with(
    project: &Project,
    shader_worker: Option<&std::path::Path>,
) -> (wlr_content::Scene, LiveScripts) {
    let worker = worker();
    load(
        &project.resolved(),
        None,
        Some(&worker),
        Clock::Fixed(EPOCH),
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

/// One live service cycle at `runtime`: queue the tick, wait for its reply,
/// commit. Live playback does the same without the wait.
pub(crate) fn step(live: &mut LiveScripts, runtime: f64) {
    let runtime = Duration::from_secs_f64(runtime);
    let now = Instant::now();
    live.service(
        runtime,
        true,
        &Inputs::default(),
        now,
        now,
        Default::default(),
        |_, _| None,
    );
    let end = Instant::now() + Duration::from_secs(10);
    while live.worker.as_ref().is_some_and(|w| !w.is_idle()) && Instant::now() < end {
        let now = Instant::now();
        live.service(
            runtime,
            false,
            &Inputs::default(),
            now,
            now,
            Default::default(),
            |_, _| None,
        );
        std::thread::sleep(Duration::from_millis(1));
    }
}

pub(crate) fn gpu() -> wlr_render::Gpu {
    wlr_render::Gpu::new(wlr_render::Gpu::instance(), None).expect("offscreen GPU adapter")
}

fn frame(renderer: &mut wlr_render::SceneRenderer, gpu: &wlr_render::Gpu, time: f64) -> Vec<u8> {
    renderer
        .capture(gpu, SIZE, Duration::from_secs_f64(time), EPOCH)
        .unwrap()
}

/// Lit (non-black) pixel columns of the middle row.
fn lit_columns(rgba: &[u8]) -> Vec<usize> {
    let row = SIZE[1] as usize / 2;
    (0..SIZE[0] as usize)
        .filter(|x| {
            let i = (row * SIZE[0] as usize + x) * 4;
            rgba[i] > 128
        })
        .collect()
}

pub(crate) const MOVE: &str =
    "export function update(v){ v.x = 8 + engine.runtime * 16; return v; }";

#[test]
fn tick_input_carries_the_left_button_state() {
    let project = Project::new(serde_json::json!([square(MOVE)]));
    let (_scene, mut live) = load_live(&project);
    let mut inputs = Inputs {
        cursor_down: true,
        ..Inputs::default()
    };
    assert!(
        live.tick_input(0.0, &inputs, Default::default(), |_, _| None)
            .0
            .cursor_down
    );
    inputs.cursor_down = false;
    assert!(
        !live
            .tick_input(0.1, &inputs, Default::default(), |_, _| None)
            .0
            .cursor_down
    );
}

#[test]
fn tick_input_carries_events_only_for_live_cursor_candidates() {
    let project = Project::new(serde_json::json!([
        square("export function cursorDown(event) {}"),
        square(MOVE)
    ]));
    let (_scene, mut live) = load_live(&project);
    let inputs = Inputs {
        pointer: Some([0.125, 0.375]),
        pointer_inside: true,
        cursor_down: true,
        pointer_edges: vec![PointerEdge::Down {
            point: Some([0.125, 0.375]),
        }],
        ..Inputs::default()
    };
    let (capture, _) = live.tick_input(0.0, &inputs, Default::default(), |_, _| {
        panic!("capture has no hit tests")
    });
    assert!(capture.cursor_events.is_empty());

    live.clock = Clock::Wall;
    let (tick, _) = live.tick_input(0.0, &inputs, Default::default(), |image, point| {
        assert_eq!(image, 0, "only the layer naming the cursor is tested");
        assert_eq!(point, [8.0, 20.0]);
        Some([0.25, 0.75])
    });
    assert_eq!(tick.cursor, Some([8.0, 20.0]));
    assert_eq!(
        tick.cursor_events,
        [
            CursorEventKind::Enter,
            CursorEventKind::Move,
            CursorEventKind::Down
        ]
        .map(|kind| CursorEvent {
            kind,
            layer: 0,
            captured: false,
            world: [8.0, 20.0, 0.0],
            local: [2.0, 6.0, 0.0],
        })
    );
}

const CURSOR_SCENE: [u32; 2] = [200, 100];
const CURSOR_OUTPUT: [u32; 2] = [100, 100];
const CURSOR_SURFACE: SurfaceInputGeometry = SurfaceInputGeometry {
    identity: SurfaceInputIdentity {
        generation: 1,
        geometry_revision: 1,
    },
    size: SurfaceSize {
        physical: PhysicalSize {
            width: CURSOR_OUTPUT[0],
            height: CURSOR_OUTPUT[1],
        },
        css_size: CURSOR_OUTPUT,
        scale120: 120,
    },
};
const CURSOR_DOWN: &str = "export function cursorDown(event) {}";

fn cursor_surface() -> ScenePointer {
    let mut surface = ScenePointer::default();
    surface.receive(SurfaceInputEvent::Geometry(CURSOR_SURFACE));
    surface
}

fn send_cursor(surface: &mut ScenePointer, ordinal: u64, kind: SurfacePointerKind) {
    let left_pressed = match kind {
        SurfacePointerKind::LeftDown { .. } => true,
        SurfacePointerKind::LeftUp { .. } => false,
        _ => surface.left_down(),
    };
    surface.receive(SurfaceInputEvent::Pointer(SurfacePointerEvent {
        geometry: CURSOR_SURFACE,
        ordinal,
        left_pressed,
        kind,
    }));
}

fn square_quad_point([center_x, center_y]: [f64; 2], [x, y]: [f64; 2]) -> [f64; 2] {
    [0.5 + (x - center_x) / 8.0, 0.5 + (y - center_y) / 8.0]
}

#[test]
fn stationary_cursor_reuses_hits_until_geometry_changes() {
    use CursorEventKind::{Click, Down, Enter, Leave, Move, Up};
    use std::cell::Cell;

    let center = [25.0, 62.5];
    let project = Project::with_size(
        serde_json::json!([square_at(center, CURSOR_DOWN)]),
        CURSOR_SCENE,
    );
    let (_scene, mut live) = load_live(&project);
    live.clock = Clock::Wall;
    let placement = Placement::new(Fit::Cover, [0.0, 0.5]).unwrap();
    let mut surface = cursor_surface();
    let position = [25.0, 37.5];
    let calls = Cell::new(0);
    let tick = |live: &mut LiveScripts, surface: &mut ScenePointer, time, revision, center| {
        let inputs = script_pointer_inputs(
            surface,
            placement,
            CURSOR_SCENE,
            Some(CURSOR_OUTPUT),
            wlr_content::CameraZoom::ONE,
        );
        let (tick, consumed) = live.tick_input(time, &inputs, revision, |image, point| {
            assert_eq!(image, 0);
            calls.set(calls.get() + 1);
            Some(square_quad_point(center, point))
        });
        surface.consume_edges(consumed);
        tick.cursor_events
            .into_iter()
            .map(|event| event.kind)
            .collect::<Vec<_>>()
    };

    let revision = (0, 0, [0; 2]);
    send_cursor(&mut surface, 1, SurfacePointerKind::Move { position });
    assert_eq!(
        tick(&mut live, &mut surface, 0.0, revision, center),
        [Enter, Move]
    );
    assert_eq!(calls.get(), 1);
    for frame in 1..=10 {
        assert!(tick(&mut live, &mut surface, f64::from(frame), revision, center).is_empty());
    }
    assert_eq!(calls.get(), 1);

    send_cursor(&mut surface, 2, SurfacePointerKind::LeftDown { position });
    send_cursor(&mut surface, 3, SurfacePointerKind::LeftUp { position });
    assert_eq!(
        tick(&mut live, &mut surface, 11.0, revision, center),
        [Down, Up, Click]
    );
    assert_eq!(calls.get(), 1);

    assert_eq!(
        tick(&mut live, &mut surface, 12.0, (0, 1, [0; 2]), [75.0, 62.5]),
        [Leave]
    );
    assert_eq!(calls.get(), 2);
    assert_eq!(
        tick(&mut live, &mut surface, 13.0, (0, 2, [0; 2]), center),
        [Enter]
    );
    assert_eq!(calls.get(), 3);

    let revision = (0, 2, [0; 2]);
    let edge_position = [27.0, 37.5];
    for (time, ordinal) in [(14.0, 4), (15.0, 7)] {
        send_cursor(
            &mut surface,
            ordinal,
            SurfacePointerKind::LeftDown {
                position: edge_position,
            },
        );
        send_cursor(
            &mut surface,
            ordinal + 1,
            SurfacePointerKind::LeftUp {
                position: edge_position,
            },
        );
        send_cursor(
            &mut surface,
            ordinal + 2,
            SurfacePointerKind::Move { position },
        );
        assert_eq!(
            tick(&mut live, &mut surface, time, revision, center),
            [Move, Down, Up, Click, Move]
        );
        assert_eq!(calls.get(), 4);
    }
}

fn queue_cursor_tick(
    live: &mut LiveScripts,
    surface: &mut ScenePointer,
    placement: Placement,
    runtime: f64,
    centers: &[[f64; 2]],
) -> SceneTick {
    let inputs = script_pointer_inputs(
        surface,
        placement,
        CURSOR_SCENE,
        Some(CURSOR_OUTPUT),
        wlr_content::CameraZoom::ONE,
    );
    let mut queued = None;
    let consumed = live
        .queue_tick(
            runtime,
            &inputs,
            Instant::now(),
            Default::default(),
            |image, point| Some(square_quad_point(centers[image], point)),
            |_, tick| {
                queued = Some(tick.clone());
                Ok(())
            },
        )
        .unwrap();
    surface.consume_edges(consumed);
    queued.expect("the accepting queue received a tick")
}

#[test]
fn tick_input_hits_the_layer_in_the_cover_crop() {
    // Left-aligned cover shows x=0..100 at 1:1. Output (25, 37.5) hits
    // scene (25, 62.5), while the raw UV would hit the other square at x=50.
    let centers = [[25.0, 62.5], [50.0, 62.5]];
    let project = Project::with_size(
        serde_json::json!([
            square_at(centers[0], CURSOR_DOWN),
            square_at(centers[1], CURSOR_DOWN)
        ]),
        CURSOR_SCENE,
    );
    let (_scene, mut live) = load_live(&project);
    live.clock = Clock::Wall;
    let placement = Placement::new(Fit::Cover, [0.0, 0.5]).unwrap();
    let mut surface = cursor_surface();
    send_cursor(
        &mut surface,
        1,
        SurfacePointerKind::LeftDown {
            position: [25.0, 37.5],
        },
    );

    let unknown = script_pointer_inputs(
        &surface,
        placement,
        CURSOR_SCENE,
        None,
        wlr_content::CameraZoom::ONE,
    );
    assert_eq!(unknown.pointer, None);
    assert!(!unknown.pointer_inside);
    assert!(unknown.cursor_down);
    assert_eq!(unknown.pointer_edges, [PointerEdge::Down { point: None }]);

    let tick = queue_cursor_tick(&mut live, &mut surface, placement, 0.0, &centers);
    assert_eq!(tick.cursor, Some([25.0, 62.5]));
    assert_eq!(
        tick.cursor_events,
        [
            CursorEventKind::Enter,
            CursorEventKind::Move,
            CursorEventKind::Down
        ]
        .map(|kind| CursorEvent {
            kind,
            layer: 0,
            captured: false,
            world: [25.0, 62.5, 0.0],
            local: [4.0, 4.0, 0.0],
        })
    );
}

#[test]
fn press_before_motion_captures_original_layer() {
    use CursorEventKind::{Click, Down, Enter, Leave, Move, Up};

    let centers = [[24.0, 60.5], [75.0, 37.5]];
    let project = Project::with_size(
        serde_json::json!([
            square_at(centers[0], CURSOR_DOWN),
            square_at(centers[1], CURSOR_DOWN)
        ]),
        CURSOR_SCENE,
    );
    let (_scene, mut live) = load_live(&project);
    live.clock = Clock::Wall;
    let placement = Placement::new(Fit::Cover, [0.0, 0.5]).unwrap();
    let mut surface = cursor_surface();
    let a = [25.0, 37.5];
    let b = [75.0, 62.5];
    let kinds = |tick: &SceneTick| {
        tick.cursor_events
            .iter()
            .map(|event| (event.kind, event.layer))
            .collect::<Vec<_>>()
    };

    send_cursor(
        &mut surface,
        1,
        SurfacePointerKind::LeftDown { position: a },
    );
    send_cursor(&mut surface, 2, SurfacePointerKind::Move { position: b });
    let press = queue_cursor_tick(&mut live, &mut surface, placement, 0.0, &centers);
    assert_eq!(press.cursor, Some([75.0, 37.5]));
    assert!(press.cursor_down);
    assert_eq!(
        kinds(&press),
        [
            (Enter, 0),
            (Move, 0),
            (Down, 0),
            (Leave, 0),
            (Enter, 1),
            (Move, 0),
            (Move, 1)
        ]
    );
    let down = CursorEvent {
        kind: Down,
        layer: 0,
        captured: false,
        world: [25.0, 62.5, 0.0],
        local: [5.0, 6.0, 0.0],
    };
    assert_eq!(press.cursor_events[2], down);

    send_cursor(&mut surface, 3, SurfacePointerKind::LeftUp { position: b });
    let release = queue_cursor_tick(&mut live, &mut surface, placement, 1.0, &centers);
    assert!(!release.cursor_down);
    assert_eq!(kinds(&release), [(Up, 0), (Up, 1)]);

    send_cursor(
        &mut surface,
        4,
        SurfacePointerKind::LeftDown { position: a },
    );
    send_cursor(&mut surface, 5, SurfacePointerKind::LeftUp { position: a });
    let click = queue_cursor_tick(&mut live, &mut surface, placement, 2.0, &centers);
    assert!(!click.cursor_down);
    assert_eq!(
        kinds(&click),
        [
            (Leave, 1),
            (Enter, 0),
            (Move, 0),
            (Down, 0),
            (Up, 0),
            (Click, 0)
        ]
    );
    assert_eq!(
        &click.cursor_events[3..],
        &[Down, Up, Click].map(|kind| CursorEvent { kind, ..down })
    );
    assert_eq!(surface.edges().count(), 0);
}

#[test]
fn overflow_cancels_a_delivered_press_before_replaying_retained_edges() {
    use CursorEventKind::{Down, Enter, Leave, Move, Up};

    let center = [25.0, 62.5];
    let project = Project::with_size(
        serde_json::json!([square_at(center, CURSOR_DOWN)]),
        CURSOR_SCENE,
    );
    let (_scene, mut live) = load_live(&project);
    live.clock = Clock::Wall;
    let placement = Placement::new(Fit::Cover, [0.0, 0.5]).unwrap();
    let mut surface = cursor_surface();
    let a = [25.0, 37.5];
    let away = [75.0, 62.5];
    let down = CursorEvent {
        kind: Down,
        layer: 0,
        captured: false,
        world: [25.0, 62.5, 0.0],
        local: [4.0, 4.0, 0.0],
    };

    send_cursor(
        &mut surface,
        1,
        SurfacePointerKind::LeftDown { position: a },
    );
    let press = queue_cursor_tick(&mut live, &mut surface, placement, 0.0, &[center]);
    assert_eq!(press.cursor_events.last(), Some(&down));

    // The first Up in the old 16-edge window is ordinal 4, over A.
    for ordinal in 2..=18 {
        let kind = if ordinal % 2 == 0 {
            let position = if ordinal <= 4 { a } else { away };
            SurfacePointerKind::LeftUp { position }
        } else {
            SurfacePointerKind::LeftDown { position: away }
        };
        send_cursor(&mut surface, ordinal, kind);
    }
    // A second release ends the 18-edge burst over A, with no retained press there.
    send_cursor(&mut surface, 19, SurfacePointerKind::LeftUp { position: a });

    let release = queue_cursor_tick(&mut live, &mut surface, placement, 1.0, &[center]);
    assert!(!release.cursor_down);
    assert_eq!(
        release.cursor_events,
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
            CursorEvent {
                kind: Enter,
                ..down
            },
            CursorEvent { kind: Move, ..down },
            CursorEvent { kind: Up, ..down },
        ]
    );
}

#[test]
fn leave_after_motion_in_the_press_tick_releases_at_the_last_sample() {
    use CursorEventKind::{Down, Enter, Leave, Move, Up};

    let centers = [[24.0, 60.5], [75.0, 37.5]];
    let project = Project::with_size(
        serde_json::json!([
            square_at(centers[0], CURSOR_DOWN),
            square_at(centers[1], CURSOR_DOWN)
        ]),
        CURSOR_SCENE,
    );
    let (_scene, mut live) = load_live(&project);
    live.clock = Clock::Wall;
    let placement = Placement::new(Fit::Cover, [0.0, 0.5]).unwrap();
    let mut surface = cursor_surface();
    send_cursor(
        &mut surface,
        1,
        SurfacePointerKind::LeftDown {
            position: [25.0, 37.5],
        },
    );
    send_cursor(
        &mut surface,
        2,
        SurfacePointerKind::Move {
            position: [75.0, 62.5],
        },
    );
    send_cursor(&mut surface, 3, SurfacePointerKind::Leave);

    let tick = queue_cursor_tick(&mut live, &mut surface, placement, 0.0, &centers);
    assert!(!tick.cursor_down);
    let at_press = CursorEvent {
        kind: Down,
        layer: 0,
        captured: false,
        world: [25.0, 62.5, 0.0],
        local: [5.0, 6.0, 0.0],
    };
    let at_leave = CursorEvent {
        kind: Leave,
        world: [75.0, 37.5, 0.0],
        local: [55.0, -19.0, 0.0],
        ..at_press
    };
    assert_eq!(
        tick.cursor_events,
        [
            CursorEvent {
                kind: Enter,
                ..at_press
            },
            CursorEvent {
                kind: Move,
                ..at_press
            },
            at_press,
            at_leave,
            CursorEvent {
                kind: Move,
                captured: true,
                ..at_leave
            },
            CursorEvent {
                kind: Up,
                captured: true,
                ..at_leave
            },
        ]
    );
}

#[test]
fn busy_queue_keeps_the_native_edge_and_dispatch_state_for_retry() {
    let center = [50.0, 50.0];
    let project = Project::with_size(
        serde_json::json!([square_at(center, CURSOR_DOWN)]),
        CURSOR_SCENE,
    );
    let (_scene, mut live) = load_live(&project);
    live.clock = Clock::Wall;
    let placement = Placement::new(Fit::Contain, Placement::CENTER).unwrap();
    let mut surface = cursor_surface();
    send_cursor(
        &mut surface,
        1,
        SurfacePointerKind::LeftDown {
            position: [25.0, 50.0],
        },
    );
    let inputs = script_pointer_inputs(
        &surface,
        placement,
        CURSOR_SCENE,
        Some(CURSOR_OUTPUT),
        wlr_content::CameraZoom::ONE,
    );
    let mut rejected = Vec::new();
    let result = live.queue_tick(
        0.0,
        &inputs,
        Instant::now(),
        Default::default(),
        |_, point| Some(square_quad_point(center, point)),
        |_, tick| {
            rejected = tick.cursor_events.clone();
            Err(SceneWorkerError::Busy)
        },
    );
    assert_eq!(result, Err(SceneWorkerError::Busy));
    assert_eq!(surface.edges().count(), 1);
    assert_eq!(
        rejected.last().map(|event| event.kind),
        Some(CursorEventKind::Down)
    );

    let retried = queue_cursor_tick(&mut live, &mut surface, placement, 0.0, &[center]);
    assert_eq!(retried.cursor_events, rejected);
    assert_eq!(surface.edges().count(), 0);
    let follow_up = queue_cursor_tick(&mut live, &mut surface, placement, 1.0, &[center]);
    assert!(follow_up.cursor_events.is_empty());
}

#[test]
fn queue_tick_acknowledges_only_dispatched_edges() {
    use CursorEventKind::{Click, Down, Up};

    // At a stationary hit, the initial press emits Enter, Move and Down per
    // layer. The release adds Up and Click, which exceed the remaining budget.
    let layer_count = wlr_script::MAX_CURSOR_EVENTS / 5 + 1;
    let center = [100.0, 50.0];
    let centers = vec![center; layer_count];
    let project = Project::with_size(
        serde_json::Value::Array(vec![square_at(center, CURSOR_DOWN); layer_count]),
        CURSOR_SCENE,
    );
    let (_scene, mut live) = load_live(&project);
    live.clock = Clock::Wall;
    let placement = Placement::new(Fit::Contain, Placement::CENTER).unwrap();
    let mut surface = cursor_surface();
    let position = [50.0, 50.0];
    send_cursor(&mut surface, 1, SurfacePointerKind::LeftDown { position });
    send_cursor(&mut surface, 2, SurfacePointerKind::LeftUp { position });

    let press = queue_cursor_tick(&mut live, &mut surface, placement, 0.0, &centers);
    assert_eq!(
        press
            .cursor_events
            .iter()
            .filter(|event| event.kind == Down)
            .count(),
        layer_count,
        "the first tick delivers the press to every hit layer"
    );
    assert!(
        press
            .cursor_events
            .iter()
            .all(|event| !matches!(event.kind, Up | Click)),
        "the release must be deferred as a whole"
    );
    assert_eq!(
        surface.edges().collect::<Vec<_>>(),
        [PointerEdge::Up {
            point: Some([0.5, 0.5])
        }],
        "the native release stays queued until it is delivered"
    );

    let release = queue_cursor_tick(&mut live, &mut surface, placement, 1.0, &centers);
    for kind in [Up, Click] {
        assert_eq!(
            release
                .cursor_events
                .iter()
                .filter(|event| event.kind == kind)
                .count(),
            layer_count,
            "the retried release delivers {kind:?} to every hit layer"
        );
    }
    assert_eq!(
        surface.edges().count(),
        0,
        "the delivered release is acknowledged"
    );
}

#[test]
fn fixed_clock_acknowledges_edges_on_a_queued_tick() {
    let project = Project::with_size(serde_json::json!([square(CURSOR_DOWN)]), CURSOR_SCENE);
    let (_scene, mut live) = load_live(&project);
    let mut surface = cursor_surface();
    send_cursor(
        &mut surface,
        1,
        SurfacePointerKind::LeftDown {
            position: [25.0, 50.0],
        },
    );
    let placement = Placement::new(Fit::Contain, Placement::CENTER).unwrap();
    let inputs = script_pointer_inputs(
        &surface,
        placement,
        CURSOR_SCENE,
        Some(CURSOR_OUTPUT),
        wlr_content::CameraZoom::ONE,
    );
    let now = Instant::now();
    let consumed = live.service(
        Duration::ZERO,
        true,
        &inputs,
        now,
        now,
        Default::default(),
        |_, _| panic!("capture has no hit tests"),
    );
    assert_eq!(consumed, 1);
    surface.consume_edges(consumed);
    assert_eq!(surface.edges().count(), 0);
}

fn layer_output_project(
    mut reader: serde_json::Value,
    other_layers: Vec<serde_json::Value>,
    size: [u32; 2],
) -> Project {
    reader["effects"] = serde_json::json!([{
        "file": "pick-effect.json",
        "passes": [{"textures": [null, "_rt_imageLayerComposite_7_a"]}]
    }]);
    let mut objects = vec![reader];
    objects.extend(other_layers);
    let project = Project::with_size(serde_json::json!(objects), size);
    project.write(
        "pick-effect.json",
        br#"{"passes":[{"material":"materials/pick.json"}]}"#,
    );
    project.write("materials/pick.json", br#"{"passes":[{"shader":"pick"}]}"#);
    project.write(
        "shaders/pick.vert",
        b"attribute vec3 a_Position; attribute vec2 a_TexCoord;
          varying vec2 uv; void main(){uv=a_TexCoord;gl_Position=vec4(a_Position,1.0);}",
    );
    project.write(
        "shaders/pick.frag",
        b"uniform sampler2D g_Texture1; varying vec2 uv;
          void main(){gl_FragColor=texSample2D(g_Texture1,uv);}",
    );
    project
}

#[test]
fn hidden_texture_source_receives_no_down() {
    let center = [25.0, 62.5];
    let mut consumer = square_at(center, CURSOR_DOWN);
    consumer["id"] = serde_json::json!(3);
    consumer["size"] = serde_json::json!("2 2");
    let mut source = square_at(center, CURSOR_DOWN);
    source["id"] = serde_json::json!(7);
    source["visible"] = serde_json::json!(false);
    let project = layer_output_project(consumer, vec![source], CURSOR_SCENE);

    let worker = shader_worker();
    let (scene, mut live) = load_live_with(&project, Some(&worker));
    assert_eq!(scene.layer_output_producers(), [true, false]);
    assert_eq!(
        scene.draw_order.as_deref(),
        Some(
            &[
                wlr_content::SceneDraw::Image(1),
                wlr_content::SceneDraw::Image(0)
            ][..]
        )
    );
    assert!(!scene.images[0].initially_visible);
    assert_eq!(live.layers.image(0), Some(1));
    assert_eq!(live.layers.image(1), Some(0));
    let gpu = gpu();
    let mut renderer =
        wlr_render::SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm).unwrap();

    live.clock = Clock::Wall;
    let placement = Placement::new(Fit::Cover, [0.0, 0.5]).unwrap();
    let mut surface = cursor_surface();
    send_cursor(
        &mut surface,
        1,
        SurfacePointerKind::LeftDown {
            position: [25.0, 37.5],
        },
    );
    let inputs = script_pointer_inputs(
        &surface,
        placement,
        CURSOR_SCENE,
        Some(CURSOR_OUTPUT),
        wlr_content::CameraZoom::ONE,
    );
    let (tick, _) = live.tick_input(
        0.0,
        &inputs,
        renderer.hit_geometry_revision(),
        |image, point| renderer.image_quad_point(image, point),
    );
    assert_eq!(tick.cursor, Some(center));
    assert_eq!(
        tick.cursor_events
            .iter()
            .filter(|event| event.layer == 0 && event.kind == CursorEventKind::Down)
            .count(),
        1
    );
    assert!(
        tick.cursor_events.iter().all(|event| event.layer != 1),
        "the hidden texture source received cursor events: {:?}",
        tick.cursor_events
    );
    show_script_layer(&mut live, 1);
    live.commit(&mut renderer, &gpu);
    assert!(renderer.image_quad_point(0, center).is_some());
}

fn show_script_layer(live: &mut LiveScripts, layer: u32) {
    let mut shown = live.state.outcome().layers[layer as usize].clone();
    shown.changes.visible = Some(true);
    live.apply(SceneDelta {
        layers: vec![(layer, shown)],
        ..SceneDelta::default()
    })
    .unwrap();
}

#[test]
fn gpu_admission_keeps_the_hidden_multiply_source_of_a_visible_reader() {
    let mut reader = square("export function update(v) { return v; }");
    reader["id"] = serde_json::json!(3);
    // An authored effect pass needs the quad at the source texture's extent.
    reader["size"] = serde_json::json!("2 2");
    let source = serde_json::json!({
        "id": 7, "image": "models/sq.json", "size": "8 8", "origin": "10 16 0",
        "visible": false, "color": "1 0 0", "colorBlendMode": 2,
    });
    let optional = serde_json::json!({"id": 8, "image": "models/sq.json", "visible": false});
    let project = layer_output_project(reader, vec![source, optional], SIZE);
    let worker = shader_worker();
    let (scene, mut live) = load_live_with(&project, Some(&worker));
    assert_eq!(scene.images.len(), 3);
    assert_eq!(scene.layer_output_producers(), [true, false, false]);

    let gpu = gpu();
    // Leave no spare capacity for optional images, even though every layer is tiny.
    let mut renderer = wlr_render::SceneRenderer::new_with_reserved(
        &gpu,
        &scene,
        wgpu::TextureFormat::Rgba8Unorm,
        wlr_render::SCENE_GPU_PROFILE_BYTES,
    )
    .unwrap();
    assert_eq!(renderer.discarded_images(), 2..3);
    live.attach_renderer(&renderer);

    let pixel = |x: usize| {
        let offset = (SIZE[1] as usize / 2 * SIZE[0] as usize + x) * 4;
        offset..offset + 4
    };
    let before = frame(&mut renderer, &gpu, 0.0);
    assert_eq!(before[pixel(8)], [255, 255, 255, 255]);
    assert_eq!(before[pixel(13)], [0, 0, 0, 255]);

    show_script_layer(&mut live, 1);
    live.commit(&mut renderer, &gpu);
    let after = frame(&mut renderer, &gpu, 0.0);
    assert_eq!(after[pixel(8)], [255, 0, 0, 255]);
    assert_eq!(after[pixel(13)], [0, 0, 0, 255]);
}

#[test]
fn a_full_visible_scene_starts_when_the_optional_tail_exceeds_the_image_limit() {
    let limit = wlr_content::MAX_SCENE_IMAGES;
    let mut objects: Vec<_> = (1..=limit)
        .map(|id| serde_json::json!({"id": id, "image": "models/sq.json"}))
        .collect();
    objects.push(serde_json::json!({
        "id": limit + 1, "name": "Optional", "image": "models/sq.json", "visible": false,
        "alpha": {"value": 1.0, "script": "export function update(v) { return v; }"}
    }));
    let project = Project::new(serde_json::json!(objects));
    let (scene, mut live) = load_live(&project);
    assert_eq!(scene.images.len(), limit + 1);
    let gpu = gpu();
    let (renderer, warnings) = wlr_content::collect_warnings(|| {
        wlr_render::SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm)
    });
    let mut renderer = renderer.unwrap();
    assert_eq!(renderer.discarded_images(), limit..limit + 1);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].message.contains("scene image count limit"));
    live.attach_renderer(&renderer);
    assert_eq!(live.layers.image(limit - 1), Some(limit - 1));
    assert_eq!(live.layers.image(limit), Some(limit));
    show_script_layer(&mut live, limit as u32);
    assert!(live.reported_unadmitted.contains(&limit));
    live.commit(&mut renderer, &gpu);
    assert!(!lit_columns(&frame(&mut renderer, &gpu, 0.0)).is_empty());
}

#[test]
fn an_optional_layer_over_the_gpu_profile_stays_hidden() {
    let mut hidden = square_at([48.0, 16.0], "export function update(v) { return v; }");
    hidden["visible"] = serde_json::json!(false);
    let project = Project::new(serde_json::json!([
        {"image": "models/sq.json", "size": "8 8", "origin": "8 16 0"},
        hidden,
    ]));
    let (mut scene, mut live) = load_live(&project);
    let image = live.layers.image(1).unwrap();
    assert_eq!(image, 1);
    // The decoded source is 64 MiB. The native chain reserves 32 more
    // 64 MiB targets, so admission must reject it before allocating any.
    let layer = &mut scene.images[image];
    layer.source = wlr_content::ImageSource::Texture(wlr_content::DecodedImage {
        width: 4096,
        height: 4096,
        rgba: vec![255; 4096 * 4096 * 4],
    });
    layer.effects = (0..32)
        .map(|_| {
            wlr_content::ImageEffect::Tint(wlr_content::Tint {
                mask: None,
                alpha: 0.5,
                color: [1.; 3],
                slot: None,
                enabled: true,
                blend_mode: 0,
            })
        })
        .collect();
    let gpu = gpu();
    let (renderer, warnings) = wlr_content::collect_warnings(|| {
        wlr_render::SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm)
    });
    let mut renderer = renderer.unwrap();
    assert_eq!(renderer.discarded_images(), image..image + 1);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].message.contains("hidden image 1"));
    assert!(warnings[0].message.contains("GPU profile limit"));

    live.attach_renderer(&renderer);
    show_script_layer(&mut live, 1);
    assert!(live.reported_unadmitted.contains(&1));
    assert!(!live.take_visible_change());
    live.commit(&mut renderer, &gpu);
    assert_eq!(
        lit_columns(&frame(&mut renderer, &gpu, 0.0)),
        (4..12).collect::<Vec<_>>()
    );
}

#[test]
fn reattach_restores_previously_unadmitted_layer() {
    use crate::scene_producer::{Activity, SceneProducer, Start};

    let mut hidden = square_at(
        [48.0, 16.0],
        "export function update(v) { thisLayer.visible = true; return v; }",
    );
    hidden["visible"] = serde_json::json!(false);
    let project = Project::new(serde_json::json!([square(MOVE), hidden]));
    let (mut scene, live) = load_live(&project);
    let gpu = gpu();
    let mut factory = crate::scene_script_host::Factory::new(None, 30, None).unwrap();
    factory.set_live(live);
    let mut prepare = |reserved_bytes| {
        SceneProducer::prepare(
            &gpu,
            wgpu::TextureFormat::Rgba8Unorm,
            Start {
                scene: &mut scene,
                scripts: &mut factory,
                management: None,
                stop: &wlr_platform::StopToken::default(),
                monitor: None,
                sound: None,
                placement: Placement::default(),
                images: None,
            },
            reserved_bytes,
        )
        .unwrap()
    };

    let (mut first, warnings) =
        wlr_content::collect_warnings(|| prepare(wlr_render::SCENE_GPU_PROFILE_BYTES));
    assert_eq!(first.renderer_mut().discarded_images(), 1..2);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].message.contains("hidden image 1"));

    // The visible square's move signals that the worker reply containing both changes arrived.
    assert!(!first.continuous(), "the fixture requests frames on change");
    let elapsed = Duration::from_secs_f64(0.5);
    let start = Instant::now();
    first
        .update(elapsed, Activity::Running, start, start)
        .unwrap();
    loop {
        let now = Instant::now();
        if first
            .update(elapsed, Activity::Paused, now, now)
            .unwrap()
            .is_some()
        {
            break;
        }
        assert!(
            now < start + Duration::from_secs(10),
            "script reply deadline"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    first.commit_live(&gpu, 0);
    assert_eq!(
        lit_columns(&frame(first.renderer_mut(), &gpu, 0.5)),
        (12..20).collect::<Vec<_>>()
    );
    drop(first);

    let (mut second, warnings) = wlr_content::collect_warnings(|| {
        let mut second = prepare(0);
        assert!(second.renderer_mut().discarded_images().is_empty());
        second.commit_live(&gpu, 0);
        second
    });
    assert_eq!(
        lit_columns(&frame(second.renderer_mut(), &gpu, 0.5)),
        (12..20).chain(44..52).collect::<Vec<_>>()
    );
    assert!(warnings.is_empty(), "{warnings:?}");
    drop(second);
    let mut lease = factory.lease_live().unwrap().unwrap();
    let live = lease.get();
    assert!(live.reported.is_empty(), "{:?}", live.reported);
}

fn assert_script_cursor(live: &mut LiveScripts, tick: &SceneTick, expected: [f64; 3]) {
    let worker = live.worker.as_mut().expect("live script worker");
    worker.tick(tick).unwrap();
    let end = Instant::now() + Duration::from_secs(10);
    let delta = loop {
        if let Some(delta) = worker.poll().unwrap() {
            break delta;
        }
        assert!(Instant::now() < end, "script cursor reply deadline");
        std::thread::sleep(Duration::from_millis(1));
    };
    assert_eq!(delta.layers.len(), 1);
    assert_eq!(delta.layers[0].0, 0);
    assert_eq!(delta.layers[0].1.changes.origin, Some(expected));
}

#[test]
fn tick_input_in_a_contain_margin_holds_position_and_only_releases_capture() {
    // Contain draws y=25..75 on the output. At (25, 50) the scene
    // point is (50, 50). At (25, 12.5) raw UV would hit the second square.
    let on_scene = [25.0, 50.0];
    let margin = [25.0, 12.5];
    let centers = [[50.0, 50.0], [50.0, 87.5]];
    let project = Project::with_size(
        serde_json::json!([
            square_at(
                centers[0],
                "export function cursorDown(event) {}
                export function update(v) {
                    v.x = input.cursorScreenPosition.x;
                    v.y = input.cursorWorldPosition.y;
                    v.z = 1 + engine.runtime;
                    return v;
                }"
            ),
            square_at(centers[1], CURSOR_DOWN)
        ]),
        CURSOR_SCENE,
    );
    let (_scene, mut live) = load_live(&project);
    live.clock = Clock::Wall;
    let placement = Placement::new(Fit::Contain, Placement::CENTER).unwrap();
    let mut surface = cursor_surface();
    let mut tick = |live: &mut LiveScripts, runtime, ordinal, kind| {
        send_cursor(&mut surface, ordinal, kind);
        queue_cursor_tick(live, &mut surface, placement, runtime, &centers)
    };
    let hover = tick(
        &mut live,
        0.0,
        1,
        SurfacePointerKind::Move { position: on_scene },
    );
    assert_eq!(hover.cursor, Some([50.0, 50.0]));
    assert_script_cursor(&mut live, &hover, [50.0, 50.0, 1.0]);

    let press = tick(
        &mut live,
        1.0,
        2,
        SurfacePointerKind::LeftDown { position: margin },
    );
    assert_eq!(press.cursor, None, "keep the previous script position");
    assert_script_cursor(&mut live, &press, [50.0, 50.0, 2.0]);
    assert!(press.cursor_down);
    let leave = CursorEvent {
        kind: CursorEventKind::Leave,
        layer: 0,
        captured: false,
        world: [50.0, 50.0, 0.0],
        local: [4.0, 4.0, 0.0],
    };
    assert_eq!(press.cursor_events, [leave]);

    let release = tick(
        &mut live,
        2.0,
        3,
        SurfacePointerKind::LeftUp { position: margin },
    );
    assert!(!release.cursor_down);
    assert!(release.cursor_events.is_empty());

    let press = tick(
        &mut live,
        3.0,
        4,
        SurfacePointerKind::LeftDown { position: on_scene },
    );
    let down = CursorEvent {
        kind: CursorEventKind::Down,
        ..leave
    };
    assert_eq!(press.cursor_events.last(), Some(&down));
    let release = tick(
        &mut live,
        4.0,
        5,
        SurfacePointerKind::LeftUp { position: margin },
    );
    assert_eq!(release.cursor, None);
    assert!(!release.cursor_down);
    let up = CursorEvent {
        kind: CursorEventKind::Up,
        captured: true,
        ..leave
    };
    assert_eq!(release.cursor_events, [leave, up]);
}

#[test]
fn live_cycle_moves_a_layer_between_frames_without_rebuilding_the_scene() {
    let project = Project::new(serde_json::json!([square(MOVE)]));
    let (scene, mut live) = load_live(&project);
    let gpu = gpu();
    let mut renderer =
        wlr_render::SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    live.attach();
    let generation = renderer.source_generation();
    step(&mut live, 0.0);
    live.commit(&mut renderer, &gpu);
    let first = lit_columns(&frame(&mut renderer, &gpu, 0.0));
    assert_eq!(first, (4..12).collect::<Vec<_>>(), "square centred at x=8");
    step(&mut live, 0.5);
    // The reply is applied only on commit (the next frame).
    let unchanged = lit_columns(&frame(&mut renderer, &gpu, 0.5));
    assert_eq!(unchanged, first);
    live.commit(&mut renderer, &gpu);
    let moved = lit_columns(&frame(&mut renderer, &gpu, 0.5));
    assert_eq!(
        moved,
        (12..20).collect::<Vec<_>>(),
        "square centred at x=16"
    );
    step(&mut live, 1.0);
    live.commit(&mut renderer, &gpu);
    let later = lit_columns(&frame(&mut renderer, &gpu, 1.0));
    assert_eq!(
        later,
        (20..28).collect::<Vec<_>>(),
        "square centred at x=24"
    );
    assert_eq!(
        renderer.source_generation(),
        generation,
        "the same prepared renderer"
    );
    assert!(live.frozen().is_none());
}

#[test]
fn capture_shows_what_live_playback_shows_at_the_same_moment() {
    let project = Project::new(serde_json::json!([square(MOVE)]));
    let gpu = gpu();
    let (scene, mut live) = load_live(&project);
    let mut renderer =
        wlr_render::SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    live.attach();
    for runtime in [0.0, 0.3, 0.55, 1.0] {
        step(&mut live, runtime);
        live.commit(&mut renderer, &gpu);
    }
    let played = frame(&mut renderer, &gpu, 1.0);

    let (scene, mut captured) = load_live(&project);
    let mut renderer =
        wlr_render::SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    captured
        .run_capture(
            &mut renderer,
            &gpu,
            1.0,
            &wlr_platform::StopToken::default(),
        )
        .unwrap();
    assert_eq!(frame(&mut renderer, &gpu, 1.0), played);
}

#[test]
fn text_is_rasterized_again_only_when_its_string_changes() {
    let clock = "export function update(v){ return engine.runtime < 0.5 ? 'I' : 'WWWW'; }";
    let project = Project::new(serde_json::json!([
        {"text":{"value":"I","script":clock},"font":"font.ttf","pointsize":12,"origin":"32 16 0"}
    ]));
    let (scene, mut live) = load_live(&project);
    let gpu = gpu();
    let mut renderer =
        wlr_render::SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    live.attach();
    step(&mut live, 0.0);
    live.commit(&mut renderer, &gpu);
    let narrow = frame(&mut renderer, &gpu, 0.0);
    let uploads = renderer.source_upload_count().unwrap();
    // Same string: no new raster, no upload.
    step(&mut live, 0.2);
    live.commit(&mut renderer, &gpu);
    assert_eq!(renderer.source_upload_count().unwrap(), uploads);
    step(&mut live, 1.0);
    live.commit(&mut renderer, &gpu);
    let wide = frame(&mut renderer, &gpu, 1.0);
    assert!(renderer.source_upload_count().unwrap() > uploads);
    let width = |rgba: &[u8]| {
        let lit: Vec<usize> = (0..SIZE[1] as usize)
            .flat_map(|y| (0..SIZE[0] as usize).map(move |x| (x, y)))
            .filter(|(x, y)| rgba[(y * SIZE[0] as usize + x) * 4] > 64)
            .map(|(x, _)| x)
            .collect();
        lit.iter().max().unwrap() - lit.iter().min().unwrap()
    };
    assert!(
        width(&wide) > 3 * width(&narrow),
        "{} vs {}",
        width(&wide),
        width(&narrow)
    );
}

#[test]
fn slow_script_freezes_the_runtime_and_keeps_the_last_state() {
    let slow = "export function update(v){ if (engine.runtime > 0.5) { for(;;){} } v.x = 8 + engine.runtime * 16; return v; }";
    let project = Project::new(serde_json::json!([square(slow)]));
    let (scene, mut live) = load_live(&project);
    let gpu = gpu();
    let mut renderer =
        wlr_render::SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    live.attach();
    step(&mut live, 0.5);
    live.commit(&mut renderer, &gpu);
    let before = frame(&mut renderer, &gpu, 0.5);
    step(&mut live, 1.0);
    assert!(
        live.frozen()
            .is_some_and(|reason| reason.contains("budget")),
        "{:?}",
        live.frozen()
    );
    // Rendering continues with the last applied state; later ticks are no-ops.
    live.commit(&mut renderer, &gpu);
    step(&mut live, 2.0);
    live.commit(&mut renderer, &gpu);
    assert_eq!(frame(&mut renderer, &gpu, 2.0), before);
}

#[test]
fn a_live_worker_updates_on_every_144_hz_frame() {
    assert_live_update_count(144);
}

#[test]
fn a_live_worker_updates_at_the_30_fps_cap_with_144_hz_service() {
    assert_live_update_count(30);
}

fn assert_live_update_count(fps: u32) {
    let project = Project::new(serde_json::json!([square(
        "let n = 0; export function update(v) { n += 1; v.x = n; return v; }"
    )]));
    let (_scene, mut live) = load(
        &project.resolved(),
        None,
        Some(&worker()),
        Clock::Wall,
        240,
        wlr_content::SceneCpuBudget::default(),
        None,
        &wlr_platform::StopToken::default(),
        None,
    )
    .unwrap()
    .expect("not cancelled")
    .expect("scene has scripts");
    assert_eq!(live.interval(), Duration::from_secs_f64(1.0 / 240.0));
    let interval = Duration::from_secs_f64(1.0 / f64::from(fps));
    live.set_frame_interval(Some(interval));
    live.set_frame_interval(None);
    let inputs = Inputs::default();
    let (first, _) = live.tick_input(0.0, &inputs, Default::default(), |_, _| None);
    assert_eq!(first.frametime, interval.as_secs_f64());

    let service = Duration::from_secs(1) / 144;
    // Use virtual frame times for cadence and real time for the wait limit.
    let start = Instant::now()
        .checked_sub(Duration::from_secs(2))
        .expect("monotonic clock is past two seconds");
    for k in 0..144 {
        let runtime = service * k;
        let now = start + runtime;
        live.set_frame_interval(Some(interval));
        live.service_at(
            runtime,
            true,
            &inputs,
            now,
            |_| now,
            Default::default(),
            |_, _| None,
        );
        let end = Instant::now() + Duration::from_secs(10);
        while live.tick_in_flight() {
            live.service_at(
                runtime,
                false,
                &inputs,
                now,
                |_| now,
                Default::default(),
                |_, _| None,
            );
            assert!(Instant::now() < end, "worker stalled on service {k}");
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    assert_eq!(live.frozen(), None);
    assert_eq!(
        live.state.outcome().layers[0].changes.origin,
        Some([f64::from(fps), 16.0, 0.0])
    );
}

#[test]
fn held_frames_use_commit_cadence_and_wall_supervision() {
    let project = Project::new(serde_json::json!([square(MOVE)]));
    let (_scene, mut live) = load_live(&project);
    live.worker = Some(worker_with_one_gated_reply(&project));
    live.clock = Clock::Wall;
    let ms = Duration::from_millis(1);
    live.set_frame_interval(Some(200 * ms));

    let inputs = Inputs::default();
    let start = Instant::now();
    let service = |live: &mut LiveScripts, frame, wall, active| {
        live.service_at(
            frame,
            active,
            &inputs,
            start + frame,
            |_| start + wall,
            Default::default(),
            |_, _| None,
        );
    };

    service(&mut live, 80 * ms, Duration::ZERO, true);
    assert!(
        live.tick_in_flight(),
        "the first held frame admitted a tick"
    );
    let empty_at = LATE_BOUND - 5 * ms;
    let poll_frame = empty_at + 100 * ms;
    service(&mut live, poll_frame, empty_at, false);
    assert!(live.tick_in_flight(), "the reply is still gated");

    // The last empty poll was within the wall bound, but more than one
    // lateness bound after the first frame's commit instant.
    project.write("release-tick", b"");
    let wait_until = Instant::now() + Duration::from_secs(10);
    while live.tick_in_flight() {
        service(&mut live, poll_frame, LATE_BOUND - ms, false);
        assert!(
            Instant::now() < wait_until,
            "worker did not release its reply"
        );
        std::thread::sleep(ms);
    }
    assert_eq!(live.late, 0);
    assert_eq!(live.frozen(), None);

    let sent_at = 150 * ms;
    service(&mut live, 230 * ms, sent_at, true);
    assert_eq!(live.ticks, 1, "the frame cadence is not due yet");
    service(&mut live, 250 * ms, sent_at, true);
    assert_eq!(live.ticks, 2, "only the commit instant is due");
    assert!(live.tick_in_flight(), "the worker has no second reply");

    let deadline = sent_at + TICK_DEADLINE;
    let poll_lead = 80 * ms;
    service(&mut live, deadline + poll_lead, deadline, false);
    assert!(
        live.tick_in_flight(),
        "still pending at the wall deadline: {:?} ticks={} late={}",
        live.frozen(),
        live.ticks,
        live.late
    );
    assert_eq!(live.frozen(), None);

    service(&mut live, deadline + poll_lead + ms, deadline + ms, false);
    assert!(
        live.frozen()
            .is_some_and(|reason| reason.contains("wall deadline")),
        "expected a timeout just past the wall deadline, got {:?}",
        live.frozen()
    );
    assert!(!live.tick_in_flight());
}

fn worker_with_one_gated_reply(project: &Project) -> SceneLiveWorker {
    use std::os::unix::fs::PermissionsExt;

    // Use the framed worker transport with a controlled reply schedule. The
    // empty deltas keep the state loaded by the real worker intact.
    let body = serde_json::to_vec(&serde_json::json!({"delta": SceneDelta::default()})).unwrap();
    let mut reply = u32::try_from(body.len()).unwrap().to_le_bytes().to_vec();
    reply.extend(body);
    project.write("worker-reply", &reply);
    project.write(
        "gated-worker",
        br#"#!/bin/sh
set -e
dir=${0%/*}
/bin/cat "$dir/worker-reply"
while [ ! -f "$dir/release-tick" ]; do /bin/sleep 0.01; done
/bin/cat "$dir/worker-reply"
# Keep the reply pipe open on fd 3 while cat drains requests without replying.
exec /bin/cat 3>&1 >/dev/null
"#,
    );
    let executable = project.root().join("gated-worker");
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
    let plan = wlr_content::SceneScriptPlan::read(&project.resolved(), None)
        .expect("load the script plan")
        .expect("scene has scripts");
    let mut worker = SceneLiveWorker::spawn(&executable, &plan.setup(EPOCH), ScriptZone::Utc)
        .expect("spawn the gated test worker");
    wait_reply(
        &mut worker,
        Instant::now() + PREPARE_DEADLINE,
        &wlr_platform::StopToken::default(),
    )
    .expect("read the setup reply")
    .expect("setup was not cancelled");
    worker
}

#[test]
fn fast_replies_at_a_5_fps_cap_do_not_freeze() {
    assert_fast_replies_do_not_freeze(Duration::from_millis(200), Duration::from_millis(200));
}

#[test]
fn fast_replies_at_a_10_fps_cap_do_not_freeze() {
    assert_fast_replies_do_not_freeze(Duration::from_millis(100), Duration::from_millis(105));
}

fn assert_fast_replies_do_not_freeze(frame_interval: Duration, poll_delay: Duration) {
    let project = Project::new(serde_json::json!([square(MOVE)]));
    let (_scene, mut live) = load_live(&project);
    live.clock = Clock::Wall;
    live.set_frame_interval(Some(frame_interval));
    let inputs = Inputs::default();
    // The next tick starts at or after the previous reply poll.
    let service_interval = frame_interval.max(poll_delay);
    let elapsed = Duration::from_secs(2);
    let start = Instant::now()
        .checked_sub(elapsed)
        .expect("monotonic clock is past two seconds");
    for frame in 0..=LATE_LIMIT {
        // Start at scene time 2 s so the first virtual frame is also current
        // in real time, including when this test runs against the old code.
        let runtime = elapsed + service_interval * frame;
        let now = start + runtime;
        live.service_at(
            runtime,
            true,
            &inputs,
            now,
            |_| now,
            Default::default(),
            |_, _| None,
        );
        assert!(live.tick_in_flight(), "frame {frame} did not queue a tick");

        std::thread::sleep(Duration::from_millis(50));
        live.service_at(
            runtime,
            false,
            &inputs,
            now + poll_delay,
            |_| now + poll_delay,
            Default::default(),
            |_, _| None,
        );
        assert!(
            !live.tick_in_flight(),
            "frame {frame} has no reply after 50 ms"
        );
    }
    assert_eq!(live.late, 0);
    assert_eq!(live.frozen(), None);
    assert!(live.worker.is_some(), "the worker should still be alive");
}

// Aim for a few milliseconds of QuickJS work so an immediate poll finds no
// reply and the tick has headroom under the 50 ms CPU budget.
const DELAYED_MOVE: &str = r#"
    export function update(v) {
        let offset = 0;
        for (let i = 0; i < 50000; i++) {
            offset = (offset + i) & 7;
        }
        v.x = 8 + engine.runtime * 16 + offset;
        return v;
    }
"#;

#[test]
fn replies_missing_at_a_poll_past_the_bound_freeze_after_the_limit() {
    let project = Project::new(serde_json::json!([square(DELAYED_MOVE)]));
    assert_live_freezes_after_late_replies(&project);
}

#[test]
fn repeatedly_late_replies_freeze_live_scripts_but_capture_never_counts_lateness() {
    let project = Project::new(serde_json::json!([square(DELAYED_MOVE)]));
    assert_live_freezes_after_late_replies(&project);

    let (_scene, mut capture) = load_live(&project);
    poll_observably_late_replies(&mut capture, LATE_LIMIT + 1);
    assert_eq!(capture.late, 0);
    assert_eq!(capture.frozen(), None);
    assert!(
        capture.worker.is_some(),
        "the capture worker should still be alive"
    );
}

fn assert_live_freezes_after_late_replies(project: &Project) {
    let (_scene, mut live) = load_live(project);
    live.clock = Clock::Wall;
    poll_observably_late_replies(&mut live, LATE_LIMIT);
    assert!(
        live.frozen()
            .is_some_and(|reason| reason.contains("consecutive")),
        "{:?}",
        live.frozen()
    );
    assert!(live.worker.is_none(), "the worker child was retired");
    assert!(live.pending_images().len() <= 1);
}

fn poll_observably_late_replies(live: &mut LiveScripts, count: u32) {
    let inputs = Inputs::default();
    let interval = Duration::from_millis(300);
    let start = Instant::now()
        .checked_sub(Duration::from_secs(2))
        .expect("monotonic clock is past two seconds");
    for frame in 0..count {
        let runtime = interval * frame;
        let now = start + runtime;
        live.service_at(
            runtime,
            true,
            &inputs,
            now,
            |_| now,
            Default::default(),
            |_, _| None,
        );
        assert!(
            live.tick_in_flight(),
            "frame {frame} did not queue a tick: {:?}",
            live.frozen()
        );

        live.service_at(
            runtime,
            false,
            &inputs,
            now + Duration::from_millis(150),
            |_| now + Duration::from_millis(150),
            Default::default(),
            |_, _| None,
        );
        assert!(
            live.tick_in_flight(),
            "frame {frame} was not in flight after the first poll"
        );

        let end = Instant::now() + Duration::from_secs(10);
        while live.tick_in_flight() {
            assert!(Instant::now() < end, "worker stalled on frame {frame}");
            std::thread::sleep(Duration::from_millis(1));
            live.service_at(
                runtime,
                false,
                &inputs,
                now + interval,
                |_| now + interval,
                Default::default(),
                |_, _| None,
            );
        }
    }
}

/// Text with one authored effect whose string a script changes.
pub(crate) fn effect_text(script: &str) -> serde_json::Value {
    serde_json::json!({
        "text": {"value": "I", "script": script},
        "font": "font.ttf", "pointsize": 12, "origin": "40 16 0",
        "effects": [{"file": "green-effect.json", "passes": [{}]}]
    })
}

/// Pixels the green effect produced (green without red or blue).
pub(crate) fn green_pixels(rgba: &[u8]) -> Vec<usize> {
    rgba.as_chunks::<4>()
        .0
        .iter()
        .enumerate()
        .filter(|(_, p)| p[1] > 64 && p[0] <= 1 && p[2] <= 1)
        .map(|(index, _)| index)
        .collect()
}

#[test]
fn text_with_an_effect_changes_live_and_the_effect_follows_the_new_string() {
    let clock = "export function update(v){ return engine.runtime < 0.5 ? 'I' : 'WWWW'; }";
    let mut text = effect_text(clock);
    // At 300 DPI, 2.5 points leaves room for four W glyphs around x = 40.
    text["pointsize"] = serde_json::json!(2.5);
    let project = Project::new(serde_json::json!([text])).with_green_effect();
    let shader_worker = shader_worker();
    let (mut scene, mut live) = load_live_with(&project, Some(&shader_worker));
    let gpu = gpu();
    let mut renderer =
        wlr_render::SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    live.attach();
    let generation = renderer.source_generation();
    let initial_extent = renderer.image_texture_extent(0).unwrap();
    let initial_bytes = renderer.prepared_gpu_bytes();
    step(&mut live, 0.0);
    live.commit(&mut renderer, &gpu);
    let narrow = frame(&mut renderer, &gpu, 0.0);
    step(&mut live, 1.0);
    live.commit(&mut renderer, &gpu);
    let wide = frame(&mut renderer, &gpu, 1.0);
    let grown = renderer.image_texture_extent(0).unwrap();
    assert!(grown[0] > initial_extent[0]);
    assert!(renderer.prepared_gpu_bytes() > initial_bytes);
    assert!(live.dead_images.is_empty());
    assert_eq!(scene.images[0].source.extent(), initial_extent);
    let mut attached = live
        .prepare_scene(&mut scene, |scene| {
            wlr_render::SceneRenderer::new(&gpu, scene, wgpu::TextureFormat::Rgba8Unorm)
        })
        .unwrap();
    assert_eq!(scene.images[0].source.extent(), initial_extent);
    assert_eq!(attached.image_texture_extent(0), Some(grown));
    live.attach();
    live.commit(&mut attached, &gpu);
    assert_eq!(attached.image_texture_extent(0), Some(grown));
    assert_eq!(attached.prepared_gpu_bytes(), renderer.prepared_gpu_bytes());
    assert_eq!(frame(&mut attached, &gpu, 1.0), wide);
    assert!(live.frozen().is_none(), "{:?}", live.frozen());
    assert_eq!(renderer.source_generation(), generation, "same renderer");
    for (name, rgba) in [("narrow", &narrow), ("wide", &wide)] {
        let stray = rgba
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| p[0] > 1 || p[2] > 1)
            .count();
        assert_eq!(
            stray, 0,
            "{name}: every drawn pixel went through the effect"
        );
    }
    let columns =
        |pixels: &[usize]| -> Vec<usize> { pixels.iter().map(|i| i % SIZE[0] as usize).collect() };
    let width = |pixels: &[usize]| {
        let columns = columns(pixels);
        columns.iter().max().unwrap() - columns.iter().min().unwrap()
    };
    let (narrow, wide) = (green_pixels(&narrow), green_pixels(&wide));
    assert!(!narrow.is_empty(), "the loaded string is drawn");
    assert!(!wide.is_empty(), "the updated string is drawn");
    assert!(
        width(&wide) > 3 * width(&narrow),
        "the new string is drawn through the effect: {} vs {}",
        width(&wide),
        width(&narrow)
    );
    // The new string stays centred on the authored origin (x = 40).
    let wide_columns = columns(&wide);
    let left = *wide_columns.iter().min().unwrap();
    let right = *wide_columns.iter().max().unwrap();
    assert!(
        left > 0 && right < SIZE[0] as usize - 1,
        "the updated string must fit in the frame: columns {left}..={right}"
    );
    let centre = (left + right) as f32 / 2.0;
    assert!((centre - 40.0).abs() <= 2.0, "centre {centre}");
}

#[test]
fn live_text_growth_keeps_the_shadow_inside_the_canvas() {
    let clock = "export function update(v){ return engine.runtime < 0.5 ? 'I' : 'WWWW'; }";
    let mut text = effect_text(clock);
    text["pointsize"] = serde_json::json!(2.5);
    text["origin"] = serde_json::json!("32 16 0");
    let project = Project::new(serde_json::json!([text])).with_green_effect();
    project.write(
        "shaders/green.frag",
        br#"uniform sampler2D g_Texture0;
            uniform vec4 g_Texture0Resolution;
            varying vec2 uv;
            void main() {
                float ink = texSample2D(g_Texture0, uv).a;
                float shadow = texSample2D(g_Texture0, uv - vec2(8.0 / g_Texture0Resolution.x, 0.0)).a;
                gl_FragColor = vec4(ink, shadow, 0.0, max(ink, shadow));
            }"#,
    );
    let worker = shader_worker();
    let (scene, mut live) = load_live_with(&project, Some(&worker));
    let gpu = gpu();
    let mut renderer =
        wlr_render::SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    let initial = renderer.image_texture_extent(0).unwrap();
    live.attach();
    step(&mut live, 1.0);
    live.commit(&mut renderer, &gpu);
    assert!(live.dead_images.is_empty());
    let grown = renderer.image_texture_extent(0).unwrap();
    assert!(grown[0] > initial[0]);

    let rgba = frame(&mut renderer, &gpu, 1.0);
    let rightmost = |channel: usize| {
        rgba.as_chunks::<4>()
            .0
            .iter()
            .enumerate()
            .filter(|(_, pixel)| pixel[channel] > 64)
            .map(|(index, _)| index % SIZE[0] as usize)
            .max()
            .expect("the glyph and shadow must both be drawn")
    };
    assert_eq!(rightmost(1), rightmost(0) + 8, "shadow was clipped");

    let px_per_em = 2.5_f32 * 300.0 / 72.0;
    let raster = wlr_content::rasterize_text(
        "WWWW",
        include_bytes!("../../../../fixtures/fonts/dejavu-sans/DejaVuSans.ttf"),
        px_per_em,
        wlr_content::Limits::default(),
    )
    .unwrap();
    let border = 2 * px_per_em.ceil() as u32;
    assert!(grown[0] >= raster.image.width + border);
    assert!(grown[1] >= raster.image.height + border);
}

#[test]
fn pending_growth_keeps_the_latest_texture_and_placement() {
    let clock = "export function update(v){ return engine.runtime < 0.5 ? 'I' : engine.runtime < 1 ? 'WWWW' : 'IW'; }";
    let mut text = effect_text(clock);
    text["pointsize"] = serde_json::json!(2.5);
    let project = Project::new(serde_json::json!([text])).with_green_effect();
    let worker = shader_worker();
    let (scene, mut live) = load_live_with(&project, Some(&worker));
    let initial = scene.images[0].source.extent();
    step(&mut live, 0.75);
    let grown = live.pending[&0].canvas.unwrap();
    assert!(grown[0] > initial[0]);
    assert!(live.pending[&0].texture.is_some());
    step(&mut live, 1.0);
    let pending = &live.pending[&0];
    assert_eq!(pending.canvas, Some(grown));
    let pixels = pending.texture.as_ref().unwrap();
    assert_eq!([pixels.width, pixels.height], grown);

    let gpu = gpu();
    let mut renderer =
        wlr_render::SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    let unchanged = frame(&mut renderer, &gpu, 0.0);
    let reserved = renderer.prepared_gpu_bytes();
    let candidate = live
        .layers
        .canvas_image(0, &pending.state, pixels.clone())
        .unwrap();
    renderer.set_live_external_gpu_bytes(wlr_render::SCENE_GPU_PROFILE_BYTES - reserved);
    let error = renderer
        .grow_text_canvas(&gpu, 0, &candidate, &pending.state)
        .unwrap_err();
    assert!(error.to_string().contains("GPU profile"));
    renderer.set_live_external_gpu_bytes(0);

    let mut invalid_state = pending.state.clone();
    invalid_state.color[0] = f32::NAN;
    assert!(
        renderer
            .grow_text_canvas(&gpu, 0, &candidate, &invalid_state)
            .is_err()
    );
    assert_eq!(renderer.image_texture_extent(0), Some(initial));
    assert_eq!(renderer.prepared_gpu_bytes(), reserved);
    assert_eq!(frame(&mut renderer, &gpu, 0.0), unchanged);

    live.commit(&mut renderer, &gpu);
    assert!(live.dead_images.is_empty());
    assert_eq!(renderer.image_texture_extent(0), Some(grown));
    let actual = frame(&mut renderer, &gpu, 1.0);

    let (scene, mut serial) = load_live_with(&project, Some(&worker));
    let mut renderer =
        wlr_render::SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    step(&mut serial, 0.75);
    serial.commit(&mut renderer, &gpu);
    let wide = frame(&mut renderer, &gpu, 0.75);
    step(&mut serial, 1.0);
    serial.commit(&mut renderer, &gpu);
    assert_eq!(frame(&mut renderer, &gpu, 1.0), actual);
    assert!(green_pixels(&actual).len() < green_pixels(&wide).len());
}

#[test]
fn pending_growth_then_a_move_replays_the_acknowledged_text_and_placement() {
    let clock = "export function update(v){ return engine.runtime < 0.5 ? 'I' : 'WWWW'; }";
    let movement = "export function update(v){ if (engine.runtime >= 1) v.x = 24; return v; }";
    let mut text = effect_text(clock);
    text["pointsize"] = serde_json::json!(2.5);
    text["origin"] = serde_json::json!({"value": "40 16 0", "script": movement});
    let project = Project::new(serde_json::json!([text])).with_green_effect();
    let worker = shader_worker();
    let (mut scene, mut live) = load_live_with(&project, Some(&worker));
    let gpu = gpu();
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let mut renderer = wlr_render::SceneRenderer::new(&gpu, &scene, format).unwrap();
    live.attach();
    let initial = renderer.image_texture_extent(0).unwrap();
    let narrow = green_pixels(&frame(&mut renderer, &gpu, 0.0));

    step(&mut live, 0.75);
    let grown = live.pending[&0].canvas.unwrap();
    assert!(grown[0] > initial[0]);
    let long_pixels = live.pending[&0].texture.as_ref().unwrap().clone();
    step(&mut live, 1.0);
    let pending = &live.pending[&0];
    // The authored x=24 is rounded with the initial raster's centre offset.
    // Subtracting 16 from the quad centre already rounded at x=40 rounds differently.
    assert_eq!(pending.state.origin, [24.463_95, 16.0, 0.0]);
    assert_eq!(pending.canvas, Some(grown));
    assert_eq!(pending.texture.as_ref(), Some(&long_pixels));

    live.commit(&mut renderer, &gpu);
    assert!(live.dead_images.is_empty());
    assert_eq!(renderer.image_texture_extent(0), Some(grown));
    let moved = frame(&mut renderer, &gpu, 1.0);
    let ink = green_pixels(&moved);
    assert!(ink.len() > narrow.len());
    let columns: Vec<_> = ink.iter().map(|index| index % SIZE[0] as usize).collect();
    let centre = (*columns.iter().min().unwrap() + *columns.iter().max().unwrap()) as f32 * 0.5;
    assert!((centre - 24.0).abs() <= 2.0, "moved centre: {centre}");
    drop(renderer);

    let mut reconnected = live
        .prepare_scene(&mut scene, |scene| {
            let wlr_content::ImageSource::TextureWithInfo { image, .. } = &scene.images[0].source
            else {
                panic!("text with effects describes its raster");
            };
            assert_eq!([image.width, image.height], grown);
            assert_eq!(image.bytes, long_pixels.rgba);
            wlr_render::SceneRenderer::new(&gpu, scene, format)
        })
        .unwrap();
    live.attach();
    live.commit(&mut reconnected, &gpu);
    assert!(live.dead_images.is_empty());
    assert_eq!(reconnected.image_texture_extent(0), Some(grown));
    assert_eq!(frame(&mut reconnected, &gpu, 1.0), moved);
}

#[test]
fn reconnect_prepares_two_acknowledged_extents_that_cannot_be_restored_in_order() {
    use crate::scene_producer::{SceneProducer, Start};

    let mut a =
        effect_text("export function update(v){ return engine.runtime < 1 ? 'I' : 'WWWWWW'; }");
    a["pointsize"] = serde_json::json!(2.5);
    let mut b =
        effect_text("export function update(v){ return engine.runtime < 0.5 ? 'I' : 'WWWWWW'; }");
    b["pointsize"] = serde_json::json!(4);
    let project = Project::new(serde_json::json!([a, b])).with_green_effect();
    let worker = shader_worker();
    let (mut scene, mut live) = load_live_with(&project, Some(&worker));
    let gpu = gpu();
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let mut renderer = wlr_render::SceneRenderer::new(&gpu, &scene, format).unwrap();
    let mut sequential = wlr_render::SceneRenderer::new(&gpu, &scene, format).unwrap();
    let initial = [0, 1].map(|index| renderer.image_texture_extent(index).unwrap());
    let initial_bytes = renderer.prepared_gpu_bytes();
    assert!(initial[1][0] * initial[1][1] > initial[0][0] * initial[0][1]);
    live.attach();

    step(&mut live, 0.75);
    live.commit(&mut renderer, &gpu);
    let after_b = renderer.prepared_gpu_bytes();
    step(&mut live, 1.0);
    live.commit(&mut renderer, &gpu);
    assert!(live.dead_images.is_empty());
    let final_bytes = renderer.prepared_gpu_bytes();
    let grown = [0, 1].map(|index| renderer.image_texture_extent(index).unwrap());
    assert!(
        grown
            .into_iter()
            .zip(initial)
            .all(|(after, before)| after[0] > before[0])
    );
    let before = frame(&mut renderer, &gpu, 1.0);
    drop(renderer);

    // Each green effect retains its raster and output, and preparation needs
    // nothing beyond them. Both effects have identical fixed charges, so
    // A0 < average(A0, B0) < B0.
    let upload = |[width, height]: [u32; 2]| u64::from(width) * u64::from(height) * 4;
    let fixed = initial_bytes / 2 - upload(initial[0]) - upload(initial[1]);
    let retained = |extent| 2 * upload(extent) + fixed;
    assert_eq!(initial_bytes, retained(initial[0]) + retained(initial[1]));
    assert_eq!(final_bytes, retained(grown[0]) + retained(grown[1]));
    let limit = final_bytes + initial_bytes / 2;
    assert!(initial_bytes + retained(grown[1]) <= limit);
    assert!(after_b + retained(grown[0]) <= limit);
    let external = wlr_render::SCENE_GPU_PROFILE_BYTES - limit;
    sequential.set_live_external_gpu_bytes(external);

    // Reconstructing the old renderer and replaying A then B hits the peak,
    // even though the live order B then A and one-shot preparation both fit.
    let mut rebuilt = load_live_with(&project, Some(&worker)).0;
    let error = live
        .layers
        .with_applied_text(&mut rebuilt, |rebuilt, errors| {
            assert!(errors.is_empty());
            let mut states = live.layers.states();
            let (_, a) = states.next().unwrap();
            let (_, b) = states.next().unwrap();
            sequential
                .grow_text_canvas(&gpu, 0, &rebuilt.images[0], a)
                .unwrap();
            sequential
                .grow_text_canvas(&gpu, 1, &rebuilt.images[1], b)
                .unwrap_err()
        });
    assert!(error.to_string().contains("GPU profile"));
    drop(sequential);
    drop(rebuilt);

    let mut factory = crate::scene_script_host::Factory::new(None, 30, None).unwrap();
    factory.set_live(live);
    let mut reconnected = SceneProducer::prepare(
        &gpu,
        format,
        Start {
            scene: &mut scene,
            scripts: &mut factory,
            management: None,
            stop: &wlr_platform::StopToken::default(),
            monitor: None,
            sound: None,
            placement: wlr_render::Placement::default(),
            images: None,
        },
        0,
    )
    .unwrap();
    for (index, extent) in grown.into_iter().enumerate() {
        assert_eq!(scene.images[index].source.extent(), initial[index]);
        assert_eq!(
            reconnected.renderer_mut().image_texture_extent(index),
            Some(extent)
        );
    }
    assert_eq!(reconnected.prepared_gpu_bytes(), final_bytes);
    let uploads = reconnected.source_upload_count();
    reconnected.commit_live(&gpu, external);
    assert_eq!(reconnected.prepared_gpu_bytes(), final_bytes);
    assert_eq!(reconnected.source_upload_count(), uploads);
    assert_eq!(frame(reconnected.renderer_mut(), &gpu, 1.0), before);
    drop(reconnected);
    let mut lease = factory.lease_live().unwrap().unwrap();
    assert!(lease.get().dead_images.is_empty());
}

#[test]
fn a_refused_text_layer_degrades_alone_and_other_scripts_keep_running() {
    // Even the minimum grown extent cannot fit this line inside 4096 pixels.
    let long = "export function update(v){ return engine.runtime < 0.5 ? 'I' : 'W'.repeat(100); }";
    let project =
        Project::new(serde_json::json!([effect_text(long), square(MOVE)])).with_green_effect();
    let shader_worker = shader_worker();
    let (scene, mut live) = load_live_with(&project, Some(&shader_worker));
    let gpu = gpu();
    let mut renderer =
        wlr_render::SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    live.attach();
    step(&mut live, 0.0);
    live.commit(&mut renderer, &gpu);
    let first = frame(&mut renderer, &gpu, 0.0);
    assert_eq!(lit_columns(&first), (4..12).collect::<Vec<_>>());
    step(&mut live, 1.0);
    live.commit(&mut renderer, &gpu);
    let later = frame(&mut renderer, &gpu, 1.0);
    assert!(live.frozen().is_none(), "{:?}", live.frozen());
    assert_eq!(
        lit_columns(&later),
        (20..28).collect::<Vec<_>>(),
        "the square script keeps running"
    );
    assert_eq!(
        green_pixels(&later),
        green_pixels(&first),
        "the refused text keeps its last raster"
    );
    step(&mut live, 1.25);
    live.commit(&mut renderer, &gpu);
    assert_eq!(
        lit_columns(&frame(&mut renderer, &gpu, 1.25)),
        (24..32).collect::<Vec<_>>()
    );
}

#[test]
fn effect_visibility_is_baked_at_init_and_later_changes_are_a_reported_boundary() {
    // `effects/0/visible` program: init hides the effect (the loader then
    // skips it), update shows it again after 0.2 s, which live cannot apply.
    let toggle = "export function init(v){ return false; }\n\
                  export function update(v){ return engine.runtime > 0.2; }";
    let mut object = square(MOVE);
    object["effects"] = serde_json::json!([
        {"file":"effects/missing/effect.json","visible":{"value":true,"script":toggle}}
    ]);
    let project = Project::new(serde_json::json!([object]));
    let (_scene, mut live) = load_live(&project);
    assert_eq!(live.loaded_effects, [vec![false]]);
    live.attach();
    step(&mut live, 0.0);
    assert!(!live.reported.contains("effects 0"), "same as loaded");
    step(&mut live, 0.5);
    assert!(live.reported.contains("effects 0"));
    assert!(live.frozen().is_none(), "scripts keep running");
}
