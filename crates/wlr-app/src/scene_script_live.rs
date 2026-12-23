//! Live whole-scene SceneScript: one persistent script worker beside the
//! scene, ticked asynchronously; its per-layer changes become renderer layer
//! state without rebuilding the scene.
//!
//! Lifecycle: [`load`] spawns the worker, waits for `init`, loads the scene
//! with that state (created layers, order, every property) and binds script
//! layers to images. Then, per service, [`LiveScripts::service`] polls the
//! worker (never blocks), merges a reply into the cumulative state, turns it
//! into pending image states and queues the next tick at the applied frame
//! cadence when the worker is idle; [`LiveScripts::commit`]
//! writes pending states into the renderer right before the next production.
//! Capture drives the same two calls on a fixed 30 fps scene clock and waits
//! for each reply.
//!
//! Only one tick can be in flight. A live reply counts as late if a poll
//! found it still pending past the lateness bound. Lateness has one service
//! interval of resolution. A reply arriving between polls is credited to
//! the earlier poll. Capture skips the lateness count. An empty poll past
//! [`TICK_DEADLINE`], [`LATE_LIMIT`] consecutive late replies, or a worker
//! fault freezes the scripts. The worker is killed, the last applied state
//! stays on screen, rendering continues and one warning is printed.
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    ops::Range,
    path::Path,
    time::{Duration, Instant, SystemTime},
};

use anyhow::{Result, bail};
use wlr_content::{LayerChange, LiveLayerUpdate, LiveLayers, ResolvedProject};
use wlr_render::{HitGeometryRevision, SceneRenderer};
use wlr_script::{
    AudioBands, LayerChanges, MAX_DIAGNOSTIC_BYTES, SceneAudio, SceneDelta, SceneError,
    SceneLiveWorker, SceneSetup, SceneState, SceneTick, SceneWorkerError, ScriptZone,
};

use crate::media::{Delivery, Received};
use crate::scene_pointer::{PointerEdge, ScenePointer};
use crate::scene_sound_control::{SceneSoundControl, SilentSoundControl, SoundSeam};
use crate::trusted_worker::Executable;

mod cursor;
mod media;
use cursor::{CursorQuad, PointerDispatch};

/// Wall deadline of module evaluation, `init` and `applyUserProperties`
/// (decision `scenescript/runtime-per-scene`: the host's outer wall deadline).
pub(crate) const PREPARE_DEADLINE: Duration = Duration::from_secs(30);
/// Wall deadline of one tick reply. The child's own CPU budget is 50 ms.
pub(crate) const TICK_DEADLINE: Duration = Duration::from_secs(1);
/// A tick still pending at a poll past this bound counts as late on reply.
const LATE_BOUND: Duration = Duration::from_millis(100);
/// Consecutive late replies that freeze the scripts.
pub(crate) const LATE_LIMIT: u32 = 30;
/// Script frame rate of capture.
pub(crate) const CAPTURE_FPS: f64 = 30.0;
/// Upper bound of simulated capture frames (two minutes at 30 fps).
const MAX_CAPTURE_TICKS: usize = 3600;

/// Clock seen by scripts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Clock {
    /// Capture: `Date` = epoch + scene time, `TZ=UTC`.
    Fixed(u64),
    /// Live: host wall clock and time zone.
    Wall,
}

/// The sample instant of a routine wakeup or of a frame being prepared.
#[derive(Clone, Copy, Debug)]
pub(crate) enum TickSample {
    Routine(Instant),
    Presentation(Instant),
}

impl TickSample {
    fn at(self) -> Instant {
        match self {
            Self::Routine(at) | Self::Presentation(at) => at,
        }
    }
}

impl From<Instant> for TickSample {
    fn from(at: Instant) -> Self {
        Self::Routine(at)
    }
}

/// One frame of host inputs for scripts.
#[derive(Clone, Debug, Default)]
pub(crate) struct Inputs {
    /// Scene-normalized pointer in `0..=1` with a top-left origin and Y down.
    /// `None` holds the previous script position.
    pub pointer: Option<[f64; 2]>,
    /// Whether the pointer is currently over the placed scene.
    pub pointer_inside: bool,
    /// Whether the scene's left pointer button is held.
    pub cursor_down: bool,
    /// Pending native button transitions, in scene-normalized pointer coordinates.
    pub pointer_edges: Vec<PointerEdge>,
    /// Current 16/32/64-band spectrum; `None` is silence.
    pub audio: Option<wlr_content::AudioSpectrum>,
    /// Latest manager update, if one arrived since the previous frame.
    pub media: Option<Received>,
}

impl Inputs {
    pub(crate) fn from_surface(surface: &ScenePointer) -> Self {
        let pointer = surface.script_sample();
        Self {
            pointer,
            pointer_inside: pointer.is_some() && surface.is_inside(),
            cursor_down: surface.left_down(),
            ..Self::default()
        }
    }
}

/// Inputs with a live surface's presented frame and queued edges, or a direct clip renderer.
#[derive(Clone, Copy)]
pub(crate) struct FrameInputs<'a> {
    pub(crate) inputs: &'a Inputs,
    pub(crate) clip_renderer: Option<&'a SceneRenderer>,
    pub(crate) surface: Option<&'a ScenePointer>,
}

impl<'a> From<&'a Inputs> for FrameInputs<'a> {
    fn from(inputs: &'a Inputs) -> Self {
        Self {
            inputs,
            clip_renderer: None,
            surface: None,
        }
    }
}

impl<'a> FrameInputs<'a> {
    pub(crate) fn from_surface(
        inputs: &'a Inputs,
        surface: &'a ScenePointer,
        renderer: &'a SceneRenderer,
    ) -> Self {
        Self {
            inputs,
            clip_renderer: Some(renderer),
            surface: Some(surface),
        }
    }
}

type CursorHit = Option<CursorQuad>;

/// The inverse quad transforms and clip state of one produced frame.
#[derive(Default)]
pub(crate) struct CursorGeometry {
    pub(crate) revision: HitGeometryRevision,
    // Both buffers are sorted by their keys for lookup during cursor dispatch.
    layers: Vec<(u32, CursorLayerGeometry)>,
    clips: Vec<(usize, Option<QuadProjection>)>,
}

impl CursorGeometry {
    fn quad(&self, layer: u32, point: [f64; 2]) -> CursorHit {
        let index = self
            .layers
            .binary_search_by_key(&layer, |(id, _)| *id)
            .ok()?;
        let layer = &self.layers[index].1;
        Some(CursorQuad {
            uv: layer.quad.uv(point),
            size: layer.size,
            inside_clip: layer.clip.is_none_or(|group| {
                self.clips
                    .binary_search_by_key(&group, |(id, _)| *id)
                    .ok()
                    .and_then(|index| self.clips[index].1.as_ref())
                    .is_some_and(|clip| {
                        clip.uv(point).into_iter().all(|v| (0.0..=1.0).contains(&v))
                    })
            }),
        })
    }

    #[cfg(test)]
    pub(crate) fn capacities(&self) -> [usize; 2] {
        [self.layers.capacity(), self.clips.capacity()]
    }

    /// Addresses of the layer and clip buffers, to detect reallocation.
    #[cfg(test)]
    pub(crate) fn buffer_addresses(&self) -> [usize; 2] {
        [self.layers.as_ptr().addr(), self.clips.as_ptr().addr()]
    }
}

struct CursorLayerGeometry {
    quad: QuadProjection,
    size: [f32; 2],
    clip: Option<usize>,
}

/// An affine world-to-quad lookup sampled from the renderer at three points.
struct QuadProjection {
    origin: [f64; 2],
    dx: [f64; 2],
    dy: [f64; 2],
}

impl QuadProjection {
    fn sample(renderer: &SceneRenderer, image: usize, [width, height]: [f64; 2]) -> Option<Self> {
        let origin = renderer.image_quad_point(image, [0.0, 0.0])?;
        let x = renderer.image_quad_point(image, [width, 0.0])?;
        let y = renderer.image_quad_point(image, [0.0, height])?;
        Some(Self {
            origin,
            dx: std::array::from_fn(|i| (x[i] - origin[i]) / width),
            dy: std::array::from_fn(|i| (y[i] - origin[i]) / height),
        })
    }

    fn uv(&self, [x, y]: [f64; 2]) -> [f64; 2] {
        std::array::from_fn(|i| self.origin[i] + self.dx[i] * x + self.dy[i] * y)
    }
}

#[derive(Debug, Default)]
struct HitCache {
    // Queued native edges keep their own geometry across cache invalidations.
    context: Option<(HitGeometryRevision, bool)>,
    hits: HashMap<(u32, [u64; 2]), CursorHit>,
}

impl HitCache {
    fn prepare(&mut self, revision: HitGeometryRevision, inside: bool) {
        let context = Some((revision, inside));
        if self.context != context {
            self.hits.clear();
            self.context = context;
        }
    }

    fn get_or_compute(
        &mut self,
        layer: u32,
        point: [f64; 2],
        compute: impl FnOnce() -> CursorHit,
    ) -> CursorHit {
        let key = (layer, point.map(f64::to_bits));
        if let Some(&hit) = self.hits.get(&key) {
            return hit;
        }
        // Keep room for a full hover sample even at the script layer limit.
        if self.hits.len() == wlr_script::MAX_SCENE_LAYERS {
            self.hits.clear();
        }
        let hit = compute();
        self.hits.insert(key, hit);
        hit
    }
}

/// Programs as the host needs them for diagnostics.
#[derive(Debug)]
struct Program {
    property: String,
    /// Detached value baked into the loaded scene; `None` for layer-bound.
    baked: Option<wlr_script::ScriptValue>,
    /// Drives at least one scripted uniform (`constant_script`), so its
    /// value changes are applied live.
    bound: bool,
    /// Uniform value last queued or written for a bound program.
    last_constant: Option<ConstantScalars>,
}

#[derive(Debug)]
struct InFlightTick {
    sent_at: Instant,
    last_empty_poll_at: Instant,
}

/// Owner of the live scene runtime and its binding to rendered images.
#[derive(Debug)]
pub(crate) struct LiveScripts {
    worker: Option<SceneLiveWorker>,
    in_flight: Option<InFlightTick>,
    state: SceneState,
    layers: LiveLayers,
    names: Vec<String>,
    /// Effect visibility of every authored layer as loaded (after `init`).
    loaded_effects: Vec<Vec<bool>>,
    programs: Vec<Program>,
    clock: Clock,
    canvas: [f64; 2],
    cadence: TickCadence,
    /// Playback rate of the scene clock; bounds one tick's `frametime`.
    rate: wlr_control::protocol::PlaybackRate,
    late: u32,
    frozen: Option<String>,
    reported: BTreeSet<String>,
    dead_images: BTreeSet<usize>,
    /// The attached renderer's omitted tail of the original image indices.
    unadmitted_images: Range<usize>,
    reported_unadmitted: BTreeSet<usize>,
    pending: BTreeMap<usize, LiveLayerUpdate>,
    /// A worker reply queued a visible change the producer has yet to observe.
    visible_change: bool,
    /// Scripted uniforms and the program writing each (decision `scenescript/constant-script-scene-program`).
    constants: Vec<wlr_content::ConstantBinding>,
    /// Bindings whose live write failed; they keep their last value.
    dead_constants: BTreeSet<usize>,
    /// Programs whose value must be written at the next commit.
    pending_constants: BTreeSet<usize>,
    /// A new renderer needs the acknowledged layer states on its first commit.
    restore: Option<BTreeMap<usize, anyhow::Error>>,
    /// Script values changed a light object since the last commit.
    lights_dirty: bool,
    /// Detached texture-animation position applied per image (decision `scene/get-texture-animation`).
    animations: BTreeMap<usize, Option<f64>>,
    /// Script sound state → playback commands (decision `audio/scene-sound-control-trait`). Boxed: the
    /// live scene sits inline in the playback state.
    sound: Box<SoundSeam>,
    /// Positions to write at the next commit; `None` rejoins the scene clock.
    pending_animations: BTreeMap<usize, Option<f64>>,
    ticks: u64,
    /// A program calls `engine.registerAudioBuffers` (decision `audio/reactivity-static-file-check`).
    reads_audio: bool,
    /// Layers whose programs mention the cursor, in script layer order.
    cursor_layers: BTreeSet<u32>,
    cursor_groups: BTreeMap<usize, usize>,
    pointer: PointerDispatch,
    hit_cache: HitCache,
    media: Option<Delivery>,
    media_revision: u64,
}

/// Spawns the worker, runs `init` and loads the scene with its state.
/// Returns `None` when the scene has no whole-scene scripts, or when the
/// preparation was cancelled.
#[allow(clippy::too_many_arguments)]
pub(crate) fn load(
    resolved: &ResolvedProject,
    assets: Option<&Path>,
    executable: Option<&Path>,
    clock: Clock,
    fps: u32,
    budget: wlr_content::SceneCpuBudget,
    shader_worker: Option<crate::shader_host::ShaderWorker<'_>>,
    stop: &wlr_platform::StopToken,
    control: Option<&crate::manager::WorkerControl>,
) -> Result<Option<Option<(wlr_content::Scene, LiveScripts)>>> {
    let Some(plan) = wlr_content::SceneScriptPlan::read(resolved, assets)? else {
        return Ok(Some(None));
    };
    let sound_ids = plan.sound_ids();
    let deferred_sounds = plan.deferred_sounds();
    let reads_audio = plan.reads_audio_buffers();
    let Some(executable) = executable else {
        bail!("{}", crate::manager::SCRIPT_WORKER_MISSING);
    };
    let executable = Executable::open(executable)?;
    let epoch = match clock {
        Clock::Fixed(epoch) => epoch,
        Clock::Wall => wall_millis(),
    };
    let setup = plan.setup(epoch);
    let cursor_layers = setup
        .programs
        .iter()
        .filter(|program| wlr_content::mentions_cursor(&program.source))
        .map(|program| program.layer)
        .collect();
    let media = (clock == Clock::Wall
        && setup
            .programs
            .iter()
            .any(|program| program.source.contains("media")))
    .then(Delivery::default);
    let zone = match clock {
        Clock::Fixed(_) => ScriptZone::Utc,
        Clock::Wall => ScriptZone::Host,
    };
    let mut worker =
        SceneLiveWorker::spawn(executable.path(), &setup, zone).map_err(script_error)?;
    let (live, state) = if let Some(shader_worker) = shader_worker {
        // The prefetch pool works while `init` runs; the load's own limit
        // starts when `init` answers (decision `scenescript/init-inside-content-preparation`).
        let init_end = Instant::now() + PREPARE_DEADLINE;
        let mut init_error = None;
        let prepared = crate::shader_host::prepare_scene_until(
            shader_worker,
            stop,
            control,
            crate::manager::ContentPreparation::Scripted,
            init_end + crate::shader_host::LOAD_LIMIT,
            |options| {
                plan.load_live_speculative(
                    resolved,
                    assets,
                    budget,
                    Some(options),
                    || {
                        initial_state(&mut worker, &setup, init_end, stop).unwrap_or_else(|error| {
                            init_error = Some(error);
                            None
                        })
                    },
                    SceneState::outcome,
                )
            },
        );
        match after_init(prepared, init_error)? {
            Some(loaded) => loaded,
            None => return Ok(None),
        }
    } else {
        let init_end = Instant::now() + PREPARE_DEADLINE;
        let Some(state) = initial_state(&mut worker, &setup, init_end, stop)? else {
            return Ok(None);
        };
        let live = plan.load_live(resolved, assets, state.outcome(), budget, None)?;
        (live, state)
    };
    let wlr_content::LiveScene {
        scene,
        layers,
        constants,
    } = live;
    let live = state.outcome().programs.iter().filter(|p| p.live).count();
    println!(
        "scenescript: {} programs ({} live), {} layers ({} created at init), {}",
        setup.programs.len(),
        live,
        state.outcome().layers.len(),
        state.outcome().layers.len() - setup.layers.len(),
        match clock {
            Clock::Fixed(_) => "capture clock, UTC",
            Clock::Wall => "live clock",
        }
    );
    for line in state.outcome().printable_diagnostics() {
        println!("scenescript: {line}");
    }
    let loaded_effects = loaded_effects(&setup, state.outcome());
    // Animations an `init` detached apply from the first commit on.
    let pending_animations = state
        .outcome()
        .layers
        .iter()
        .enumerate()
        .filter_map(|(index, layer)| {
            let position = layer.changes.texture_animation?;
            Some((layers.image(index)?, Some(position)))
        })
        .collect();
    let mut names: Vec<String> = setup.layers.iter().map(|l| l.name.clone()).collect();
    names.resize(state.outcome().layers.len(), "(created)".into());
    let programs = setup
        .programs
        .iter()
        .zip(&state.outcome().programs)
        .enumerate()
        .map(|(index, (p, outcome))| Program {
            property: p.property.clone(),
            baked: (p.binding == wlr_script::Binding::Detached)
                .then(|| outcome.value.clone().unwrap_or_else(|| p.value.clone())),
            bound: constants.iter().any(|binding| binding.program == index),
            last_constant: None,
        })
        .collect();
    if !constants.is_empty() {
        println!(
            "scenescript: {} scripted shader constants bound live",
            constants.len()
        );
    }
    let mut sound = SoundSeam::new(
        &sound_ids,
        setup.layers.iter().map(|layer| layer.sound),
        deferred_sounds,
    );
    if matches!(clock, Clock::Fixed(_)) {
        sound.attach(Box::new(SilentSoundControl));
    }
    // `init` already ran: its sound calls are the first commands.
    for (index, layer) in state.outcome().layers.iter().enumerate() {
        if let Some(next) = &layer.changes.sound {
            sound.update(index, next);
        }
    }
    let fps = match clock {
        Clock::Wall => f64::from(fps),
        Clock::Fixed(_) => CAPTURE_FPS,
    };
    Ok(Some(Some((
        scene,
        LiveScripts {
            worker: Some(worker),
            in_flight: None,
            state,
            layers,
            names,
            loaded_effects,
            programs,
            clock,
            canvas: setup.canvas,
            cadence: TickCadence::new(Duration::from_secs_f64(1.0 / fps)),
            rate: wlr_control::protocol::PlaybackRate::NORMAL,
            late: 0,
            frozen: None,
            reported: BTreeSet::new(),
            dead_images: BTreeSet::new(),
            unadmitted_images: 0..0,
            reported_unadmitted: BTreeSet::new(),
            pending: BTreeMap::new(),
            visible_change: false,
            constants,
            dead_constants: BTreeSet::new(),
            pending_constants: BTreeSet::new(),
            restore: None,
            lights_dirty: false,
            animations: BTreeMap::new(),
            pending_animations,
            sound: Box::new(sound),
            ticks: 0,
            reads_audio,
            cursor_layers,
            cursor_groups: BTreeMap::new(),
            pointer: PointerDispatch::default(),
            hit_cache: HitCache::default(),
            media,
            media_revision: 0,
        },
    ))))
}

impl LiveScripts {
    /// Whether a program may read the sound spectrum (decision `audio/reactivity-static-file-check`).
    pub(crate) fn reads_audio(&self) -> bool {
        self.reads_audio
    }

    /// Whether this scene dispatches live cursor events.
    pub(crate) fn reads_pointer(&self) -> bool {
        self.clock == Clock::Wall && !self.cursor_layers.is_empty()
    }

    /// Whether the live scene has a program that mentions media.
    pub(crate) fn reads_media(&self) -> bool {
        self.media.is_some()
    }

    /// Current script frame interval.
    #[cfg(test)]
    pub(crate) fn interval(&self) -> Duration {
        self.cadence.interval
    }

    /// Updates live cadence from the output; with no active output, retain it.
    pub(crate) fn set_frame_interval(&mut self, interval: Option<Duration>) {
        if let (Clock::Wall, Some(interval)) = (self.clock, interval) {
            self.cadence.set_interval(interval);
        }
    }

    /// A frame can need a tick even when routine service is not due.
    pub(crate) fn presentation_tick_due(&self, at: Instant) -> bool {
        self.clock == Clock::Wall
            && self.worker.is_some()
            && self.cadence.wall_due(TickSample::Presentation(at))
    }

    /// The scene clock now runs at `rate`; ticks keep their frame cadence.
    pub(crate) fn set_playback_rate(&mut self, rate: wlr_control::protocol::PlaybackRate) {
        self.rate = rate;
    }

    /// Reason the scripts were frozen, if they were.
    #[cfg(test)]
    pub(crate) fn frozen(&self) -> Option<&str> {
        self.frozen.as_deref()
    }

    /// Whether a reply from the worker is still to come: a tick or a request
    /// in flight. Only [`Self::service`] takes it.
    pub(crate) fn busy(&self) -> bool {
        self.in_flight.is_some() || self.worker.as_ref().is_some_and(|worker| !worker.is_idle())
    }

    #[cfg(test)]
    pub(crate) fn tick_in_flight(&self) -> bool {
        self.in_flight.is_some()
    }

    /// Hands script sound commands to a playback actor instead of the
    /// model-only control (decision `audio/scene-sound-control-trait`). The actor first receives every
    /// layer's transition from its authored state to the current one.
    pub(crate) fn attach_sound(&mut self, control: Box<dyn SceneSoundControl>) {
        self.sound.attach(control);
    }

    /// Builds a renderer from the scene with acknowledged text installed; the
    /// scene itself keeps only what it loaded. The first commit after
    /// [`Self::attach_renderer`] restores the applied layer states.
    pub(crate) fn prepare_scene<T>(
        &mut self,
        scene: &mut wlr_content::Scene,
        prepare: impl FnOnce(&wlr_content::Scene) -> T,
    ) -> T {
        self.cursor_groups = scene
            .draw_order
            .iter()
            .flatten()
            .filter_map(|draw| match *draw {
                wlr_content::SceneDraw::GroupMember { group, image } => Some((image, group)),
                _ => None,
            })
            .collect();
        let restore = &mut self.restore;
        self.layers.with_applied_text(scene, |scene, errors| {
            *restore = Some(
                errors
                    .into_iter()
                    .map(|(image, error)| (image, error.into()))
                    .collect(),
            );
            prepare(scene)
        })
    }

    /// Retains only cursor candidates and their clip owners from the produced frame.
    #[cfg(test)]
    pub(crate) fn cursor_geometry(&self, renderer: &SceneRenderer) -> CursorGeometry {
        let mut geometry = CursorGeometry::default();
        self.refill_cursor_geometry(renderer, &mut geometry);
        geometry
    }

    /// Samples the produced frame into the retained cursor layer and clip buffers.
    pub(crate) fn refill_cursor_geometry(
        &self,
        renderer: &SceneRenderer,
        target: &mut CursorGeometry,
    ) {
        target.layers.clear();
        target.clips.clear();
        target.layers.reserve(self.cursor_layers.len());
        let clips = &mut target.clips;
        target
            .layers
            .extend(self.cursor_layers.iter().filter_map(|&layer| {
                let image = self.layers.image(layer as usize)?;
                let size = self.layers.image_size(layer as usize)?;
                let quad = QuadProjection::sample(renderer, image, self.canvas)?;
                let clip = self.cursor_groups.get(&image).copied();
                if let Some(group) = clip
                    && let Err(index) = clips.binary_search_by_key(&group, |(id, _)| *id)
                {
                    let projection = QuadProjection::sample(renderer, group, self.canvas);
                    clips.insert(index, (group, projection));
                }
                Some((layer, CursorLayerGeometry { quad, size, clip }))
            }));
        target.revision = renderer.hit_geometry_revision();
    }

    /// Applies this renderer's admission and schedules restoration on its first commit.
    pub(crate) fn attach_renderer(&mut self, renderer: &wlr_render::SceneRenderer) {
        self.unadmitted_images = renderer.discarded_images();
        self.reported_unadmitted.clear();
        self.attach();
    }

    /// Clears renderer state before the scripts return to their factory.
    pub(crate) fn detach_renderer(&mut self) {
        self.unadmitted_images = 0..0;
        self.reported_unadmitted.clear();
        self.restore = None;
    }

    /// Schedules replay of acknowledged state before pending updates.
    fn attach(&mut self) {
        self.restore.get_or_insert_default();
    }

    /// Polls the worker, merges a reply into pending layer states and queues
    /// the next tick when due. Returns the number of pointer edges queued.
    /// Never blocks and never fails the frame.
    /// `sample` is the tick's sample instant and origin. `wall` anchors supervision to
    /// real time, with timestamps taken at the empty poll and the send.
    #[expect(
        clippy::too_many_arguments,
        reason = "frame and wall instants are independent"
    )]
    pub(crate) fn service<'a>(
        &mut self,
        runtime: Duration,
        active: bool,
        frame: impl Into<FrameInputs<'a>>,
        sample: impl Into<TickSample>,
        wall: Instant,
        hit_revision: HitGeometryRevision,
        image_point: impl FnMut(usize, [f64; 2]) -> Option<[f64; 2]>,
    ) -> usize {
        self.service_at(
            runtime,
            active,
            frame,
            sample,
            |at| at.max(wall),
            hit_revision,
            image_point,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "frame and wall clocks are independent"
    )]
    fn service_at<'a>(
        &mut self,
        runtime: Duration,
        active: bool,
        frame: impl Into<FrameInputs<'a>>,
        sample: impl Into<TickSample>,
        wall_at: impl Fn(Instant) -> Instant,
        hit_revision: HitGeometryRevision,
        image_point: impl FnMut(usize, [f64; 2]) -> Option<[f64; 2]>,
    ) -> usize {
        let frame = frame.into();
        let inputs = frame.inputs;
        // The model-only control reports deferred layers and script sound
        // commands here, once per layer.
        for line in self.sound.unplayed_warnings() {
            eprintln!("{line}");
        }
        if let Some(delivery) = &mut self.media
            && let Some(received) = &inputs.media
            && received.update.revision > self.media_revision
        {
            self.media_revision = received.update.revision;
            delivery.receive(received.clone());
        }
        let Some(worker) = self.worker.as_mut() else {
            return 0;
        };
        match worker.poll() {
            Ok(Some(delta)) => {
                // Capture waits for every reply; only live playback is late.
                if let (Some(tick), Clock::Wall) = (self.in_flight.take(), self.clock) {
                    if tick
                        .last_empty_poll_at
                        .saturating_duration_since(tick.sent_at)
                        > LATE_BOUND
                    {
                        self.late += 1;
                    } else {
                        self.late = 0;
                    }
                }
                if self.late >= LATE_LIMIT {
                    self.freeze(format!(
                        "{LATE_LIMIT} consecutive script ticks slower than {} ms",
                        LATE_BOUND.as_millis()
                    ));
                    return 0;
                }
                if let Err(reason) = self.apply(delta) {
                    self.freeze(reason);
                    return 0;
                }
            }
            Ok(None) => {
                if let Some(tick) = &mut self.in_flight {
                    let polled_at = wall_at(Instant::now());
                    tick.last_empty_poll_at = polled_at;
                    if polled_at.saturating_duration_since(tick.sent_at) > TICK_DEADLINE {
                        self.freeze(format!(
                            "script tick exceeded its {} ms wall deadline",
                            TICK_DEADLINE.as_millis()
                        ));
                        return 0;
                    }
                }
            }
            Err(error) => {
                self.freeze(format!("{:#}", script_error(error)));
                return 0;
            }
        }
        let runtime = runtime.as_secs_f64();
        let sample = sample.into();
        if !active
            || !self.cadence.due(self.clock, runtime, sample)
            || self.worker.as_ref().is_none_or(|worker| !worker.is_idle())
        {
            return 0;
        }
        match self.queue_tick(
            runtime,
            frame,
            sample.at(),
            hit_revision,
            image_point,
            |worker, tick| {
                worker
                    .expect("service only queues ticks while the worker is idle")
                    .tick(tick)
            },
        ) {
            Ok(consumed) => {
                let sent_at = self
                    .worker
                    .as_ref()
                    .and_then(SceneLiveWorker::busy_since)
                    .expect("a successfully queued tick is in flight");
                let sent_at = wall_at(sent_at);
                self.in_flight = Some(InFlightTick {
                    sent_at,
                    last_empty_poll_at: sent_at,
                });
                self.cadence.sent(self.clock, runtime, sample);
                self.ticks += 1;
                self.sound.ended_delivered();
                consumed
            }
            Err(SceneWorkerError::Busy) => 0,
            Err(error) => {
                self.freeze(format!("{:#}", script_error(error)));
                0
            }
        }
    }

    fn queue_tick<'a>(
        &mut self,
        runtime: f64,
        frame: impl Into<FrameInputs<'a>>,
        frame_at: Instant,
        hit_revision: HitGeometryRevision,
        image_point: impl FnMut(usize, [f64; 2]) -> Option<[f64; 2]>,
        queue: impl FnOnce(Option<&mut SceneLiveWorker>, &SceneTick) -> Result<(), SceneWorkerError>,
    ) -> Result<usize, SceneWorkerError> {
        // Prepare on a copy and restore the acknowledged state before queueing.
        let mut staged = self.pointer.clone();
        std::mem::swap(&mut self.pointer, &mut staged);
        let (tick, consumed) = self.tick_input(runtime, frame, hit_revision, image_point);
        std::mem::swap(&mut self.pointer, &mut staged);
        let worker = self.worker.as_mut();
        media::queue_tick(tick, self.media.as_mut(), frame_at, |tick| {
            queue(worker, tick)
        })?;
        self.pointer = staged;
        Ok(consumed)
    }

    fn tick_input<'a>(
        &mut self,
        runtime: f64,
        frame: impl Into<FrameInputs<'a>>,
        hit_revision: HitGeometryRevision,
        mut image_point: impl FnMut(usize, [f64; 2]) -> Option<[f64; 2]>,
    ) -> (SceneTick, usize) {
        let FrameInputs {
            inputs,
            clip_renderer,
            surface,
        } = frame.into();
        let frametime = frametime(
            self.cadence.last_runtime,
            runtime,
            self.cadence.interval,
            self.rate,
        );
        let epoch_millis = match self.clock {
            Clock::Fixed(epoch) => epoch + (runtime * 1000.0) as u64,
            Clock::Wall => wall_millis(),
        };
        let [width, height] = self.canvas;
        let to_canvas = |[u, v]: [f64; 2]| [u * width, (1.0 - v) * height];
        let cursor = inputs.pointer.map(to_canvas);
        let layers = &self.layers;
        let scene_edges = surface.map(ScenePointer::scene_edges);
        let presented_geometry = surface.and_then(ScenePointer::presented_geometry);
        let edge_count = scene_edges.map_or(inputs.pointer_edges.len(), |edges| edges.len());
        let (events, consumed) = if self.reads_pointer() {
            let hit_cache = &mut self.hit_cache;
            let hover_revision = presented_geometry.map_or(hit_revision, |frame| frame.revision);
            hit_cache.prepare(hover_revision, inputs.pointer_inside);
            let edges: Vec<_> = (0..edge_count)
                .map(|index| match scene_edges {
                    Some(edges) => edges[index].edge,
                    None => inputs.pointer_edges[index],
                })
                .map(|edge| edge.map_point(|point| Some(to_canvas(point))))
                .collect();
            self.pointer.events(
                cursor,
                inputs.pointer_inside,
                &edges,
                &self.cursor_layers,
                |edge, layer, point| {
                    if let Some(edges) = scene_edges {
                        return match edge {
                            Some(index) => edges[index].geometry.as_deref()?.quad(layer, point),
                            None => {
                                let frame = presented_geometry?;
                                hit_cache.get_or_compute(layer, point, || frame.quad(layer, point))
                            }
                        };
                    }
                    hit_cache.get_or_compute(layer, point, || {
                        let layer = layer as usize;
                        // LiveLayers binds the image at load. Its local size (e.g. for live
                        // text) is acknowledged only after a revision-tracked renderer write.
                        let image = layers.image(layer)?;
                        Some(CursorQuad {
                            uv: image_point(image, point)?,
                            size: layers.image_size(layer)?,
                            inside_clip: clip_renderer.is_none_or(|renderer| {
                                renderer.image_group_clip_contains(image, point)
                            }),
                        })
                    })
                },
            )
        } else {
            (Vec::new(), edge_count)
        };
        let tick = SceneTick {
            runtime,
            frametime,
            epoch_millis,
            cursor,
            cursor_down: inputs.cursor_down,
            cursor_events: events,
            media_events: Vec::new(),
            audio: inputs.audio.as_ref().map(scene_audio),
            sound_ended: self.sound.ended().to_vec(),
        };
        (tick, consumed)
    }

    #[cfg(test)]
    pub(crate) fn cursor_tick_for_test(
        &mut self,
        surface: &ScenePointer,
        renderer: &SceneRenderer,
    ) -> (SceneTick, usize) {
        let inputs = Inputs::from_surface(surface);
        self.tick_input(
            0.0,
            FrameInputs::from_surface(&inputs, surface, renderer),
            renderer.hit_geometry_revision(),
            |image, point| renderer.image_quad_point(image, point),
        )
    }

    /// Merges one reply; layer changes become pending image states.
    fn apply(&mut self, delta: SceneDelta) -> Result<(), String> {
        let previous: Vec<_> = delta
            .layers
            .iter()
            .map(|(index, _)| self.state.outcome().layers.get(*index as usize).cloned())
            .collect();
        let effect = self
            .state
            .apply(delta)
            .map_err(|error| format!("script result rejected: {error}"))?;
        for line in &effect.diagnostics {
            eprintln!("scenescript: {}", printable(line));
        }
        if effect.structural {
            self.report(
                "structure".into(),
                "createLayer/destroyLayer/sortLayer after init are not applied live".into(),
            );
        }
        for &index in &effect.programs {
            let Some(program) = self.programs.get_mut(index) else {
                continue;
            };
            let value = self.state.outcome().programs[index].value.as_ref();
            if program.bound {
                let Some(value) = value else {
                    continue;
                };
                let scalars = constant_scalars(value);
                if let (Some(last), Some(next)) = (program.last_constant, scalars)
                    && last.same_uniform(next)
                {
                    continue;
                }
                program.last_constant = scalars;
                self.visible_change |= scalars.is_some();
                // An invalid kind still goes through the binding diagnostics at commit.
                self.pending_constants.insert(index);
                continue;
            }
            // Numbers driving a light object (intensity, radius, exponent).
            if let Some(wlr_script::ScriptValue::Number(number)) = value
                && let Some(changed) = self.layers.light_program(index, *number)
            {
                self.lights_dirty |= changed;
                self.visible_change |= changed;
                continue;
            }
            let changed = program
                .baked
                .as_ref()
                .is_some_and(|baked| value.is_some_and(|value| value != baked));
            if changed {
                let property = program.property.clone();
                self.report(
                    format!("program {index}"),
                    format!("{property}: script changes after init are not applied live"),
                );
            }
        }
        for (&index, previous) in effect.layers.iter().zip(previous) {
            let outcome = &self.state.outcome().layers[index];
            if outcome.destroyed {
                continue;
            }
            let changes = outcome.changes.clone();
            if let Some(previous) = &previous
                && (previous.changes.parallax_depth != changes.parallax_depth
                    || previous.changes.alignment != changes.alignment)
            {
                let name = self.layer_name(index);
                self.report(
                    format!("placement {index}"),
                    format!("layer {name}: parallaxDepth/alignment changes are not applied live"),
                );
            }
            let effects_changed = self.loaded_effects.get(index).is_some_and(|loaded| {
                changes
                    .effects
                    .iter()
                    .any(|e| loaded.get(e.index as usize) != Some(&e.visible))
            });
            if effects_changed {
                let name = self.layer_name(index);
                self.report(
                    format!("effects {index}"),
                    format!(
                        "layer {name}: effect visibility changes after init are not applied live"
                    ),
                );
            }
            if let Some(next) = &changes.sound {
                self.sound.update(index, next);
            }
            if index >= self.layers.len() {
                continue; // Created after init: already reported as structural.
            }
            if let Some(image) = self.layers.image(index) {
                let unadmitted = self.unadmitted_images.contains(&image);
                if unadmitted
                    && changes.visible == Some(true)
                    && self.reported_unadmitted.insert(index)
                {
                    let name = self.layer_name(index);
                    eprintln!("scenescript: layer {name} was not loaded and cannot be shown live");
                }
                let position = changes.texture_animation;
                let applied = self
                    .pending_animations
                    .get(&image)
                    .or_else(|| self.animations.get(&image))
                    .copied()
                    .flatten();
                if applied != position {
                    self.pending_animations.insert(image, position);
                    self.visible_change |= !unadmitted;
                }
            }
            let mut cascade = Vec::new();
            let content_changes = LayerChanges {
                // Never baked into the scene: playback commands carry it (decision `audio/isoundlayer-api`).
                sound: None,
                ..changes
            };
            let result = self.layers.update(index, &content_changes, &mut cascade);
            // Descendants of a moved parent (decision `scene/script-values-local-cascade`); a later update of
            // the same image in this reply supersedes it.
            for update in cascade {
                self.queue(update);
            }
            if let Ok(LayerChange::TextFailed { error, .. }) | Err(error) = &result {
                let name = self.layer_name(index);
                self.report(
                    format!("layer {index}"),
                    format!("layer {name}: live update failed: {error}"),
                );
            }
            match result {
                Ok(LayerChange::Render(update)) => self.queue(update),
                Ok(LayerChange::TextFailed {
                    update: Some(update),
                    ..
                }) => self.queue(update),
                Ok(LayerChange::Unchanged | LayerChange::TextFailed { update: None, .. }) => {}
                Ok(LayerChange::Lights) => {
                    self.lights_dirty = true;
                    self.visible_change = true;
                }
                // Hidden layers (often by a user property) take script values
                // silently; only showing one that was not loaded is a boundary.
                Ok(LayerChange::NotDrawn) if content_changes.visible == Some(true) => {
                    let name = self.layer_name(index);
                    self.report(
                        format!("layer {index}"),
                        format!("layer {name} was not loaded and cannot be shown live"),
                    );
                }
                Ok(LayerChange::NotDrawn) => {}
                Err(_) => {
                    if let Some(image) = self.layers.image(index) {
                        self.dead_images.insert(image);
                        self.pending.remove(&image);
                        self.layers.reject(image);
                    }
                }
            }
        }
        Ok(())
    }

    /// Makes an image state pending, keeping a rebuilt texture not yet written.
    fn queue(&mut self, mut update: LiveLayerUpdate) {
        if self.dead_images.contains(&update.image) {
            return;
        }
        if let Some(previous) = self.pending.remove(&update.image) {
            update.inherit_texture(previous);
        }
        self.visible_change |= !self.unadmitted_images.contains(&update.image);
        self.pending.insert(update.image, update);
    }

    /// Reports whether replies queued visible changes since the last call.
    pub(crate) fn take_visible_change(&mut self) -> bool {
        std::mem::take(&mut self.visible_change)
    }

    /// Whether the next commit may change the scene's GPU reservation.
    pub(crate) fn has_image_updates(&self) -> bool {
        self.pending.iter().any(|(image, update)| {
            !self.unadmitted_images.contains(image) && update.texture.is_some()
        })
    }

    /// Writes pending layer states into the renderer. A layer the renderer
    /// refuses keeps its last state and is reported once.
    pub(crate) fn commit(
        &mut self,
        renderer: &mut wlr_render::SceneRenderer,
        gpu: &wlr_render::Gpu,
    ) {
        let restore = self.restore.take();
        if (std::mem::take(&mut self.lights_dirty) || restore.is_some())
            && let Some(lighting) = self.layers.lighting()
        {
            renderer.set_lighting(gpu, lighting);
        }
        if let Some(mut errors) = restore {
            errors.retain(|image, _| !self.unadmitted_images.contains(image));
            // Restore the applied state first, even for a frozen layer. If a
            // pending update fails after reconnect the applied state stays visible.
            for (image, state) in self.layers.states() {
                if !self.unadmitted_images.contains(&image)
                    && !errors.contains_key(&image)
                    && let Err(error) = renderer.set_image_layer(gpu, image, state)
                {
                    errors.insert(image, error.into());
                }
            }
            for (image, error) in errors {
                self.refuse_image(image, error);
            }
            // A renderer prepared again packs authored values: write every
            // program value the scripts have produced so far.
            self.pending_constants
                .extend(self.constants.iter().map(|binding| binding.program));
            for (&image, &position) in &self.animations {
                self.pending_animations.entry(image).or_insert(position);
            }
        }
        self.commit_constants(renderer, gpu);
        for (image, position) in
            take_admitted_updates(&mut self.pending_animations, &self.unadmitted_images)
        {
            let clock = position.map(Duration::from_secs_f64);
            if let Err(error) = renderer.set_texture_animation(image, clock) {
                self.report(
                    format!("animation {image}"),
                    format!("image {image}: texture animation not applied: {error}"),
                );
            }
            self.animations.insert(image, position);
        }
        for (image, mut update) in take_admitted_updates(&mut self.pending, &self.unadmitted_images)
        {
            if self.dead_images.contains(&image) {
                continue;
            }
            match Self::apply_layer_update(&self.layers, renderer, gpu, &mut update) {
                Ok(()) => self.layers.acknowledge(update),
                Err(error) => self.refuse_image(image, error),
            }
        }
    }

    fn apply_layer_update(
        layers: &LiveLayers,
        renderer: &mut wlr_render::SceneRenderer,
        gpu: &wlr_render::Gpu,
        update: &mut LiveLayerUpdate,
    ) -> Result<()> {
        let image = update.image;
        if let Some(pixels) = update.texture.take() {
            if let Some(extent) = update.canvas
                && renderer.image_texture_extent(image) != Some(extent)
            {
                // Preparation uploads the pixels into the candidate. The
                // candidate's placement and entire draw publish together.
                let canvas = layers.canvas_image(image, &update.state, pixels)?;
                renderer.grow_text_canvas(gpu, image, &canvas, &update.state)?;
                return Ok(());
            }
            renderer.set_image_texture_and_layer(gpu, image, &pixels, &update.state)?;
        } else {
            renderer.set_image_layer(gpu, image, &update.state)?;
        }
        Ok(())
    }

    fn refuse_image(&mut self, image: usize, error: anyhow::Error) {
        self.dead_images.insert(image);
        self.layers.reject(image);
        self.report(
            format!("image {image}"),
            format!("image {image}: renderer refused live state: {error}"),
        );
    }

    /// Writes changed program values into their scripted uniforms. A value
    /// of another kind or a renderer refusal stops only that binding.
    fn commit_constants(
        &mut self,
        renderer: &mut wlr_render::SceneRenderer,
        gpu: &wlr_render::Gpu,
    ) {
        for program in std::mem::take(&mut self.pending_constants) {
            let Some(value) = self
                .state
                .outcome()
                .programs
                .get(program)
                .and_then(|p| p.value.as_ref())
            else {
                continue; // Unchanged: the authored value is packed.
            };
            let scalars = constant_scalars(value);
            self.programs[program].last_constant = scalars;
            let scalars = scalars.as_ref().map(ConstantScalars::as_slice);
            for index in 0..self.constants.len() {
                let binding = &self.constants[index];
                if binding.program != program
                    || self.unadmitted_images.contains(&binding.image)
                    || self.dead_constants.contains(&index)
                {
                    continue;
                }
                let result = match scalars {
                    Some(scalars) if scalars.len() == usize::from(binding.components) => renderer
                        .set_script_constant(
                            gpu,
                            binding.image,
                            binding.owner,
                            &binding.key,
                            scalars,
                        )
                        .map_err(|error| error.to_string()),
                    _ => Err(format!(
                        "script value does not match the uniform's {} components",
                        binding.components
                    )),
                };
                if let Err(error) = result {
                    let message = format!(
                        "image {}: constant_script {}: {error}; it keeps its last value",
                        binding.image,
                        printable(&binding.key)
                    );
                    self.dead_constants.insert(index);
                    self.report(format!("constant {index}"), message);
                }
            }
        }
    }

    /// Capture: runs every script frame from 0 to `time` on the fixed clock,
    /// waiting for each reply, then commits the state at `time`.
    pub(crate) fn run_capture(
        &mut self,
        renderer: &mut wlr_render::SceneRenderer,
        gpu: &wlr_render::Gpu,
        time: f64,
        stop: &wlr_platform::StopToken,
    ) -> Result<()> {
        anyhow::ensure!(
            time.is_finite() && time >= 0.0,
            "capture time must be finite"
        );
        let frames = (time * CAPTURE_FPS).round() as usize + 1;
        anyhow::ensure!(
            frames <= MAX_CAPTURE_TICKS,
            "SceneScript capture simulates at most {} s",
            (MAX_CAPTURE_TICKS - 1) as f64 / CAPTURE_FPS
        );
        self.attach_renderer(renderer);
        let inputs = Inputs::default();
        let hit_revision = renderer.hit_geometry_revision();
        for frame in 0..frames {
            let runtime = Duration::from_secs_f64(frame as f64 / CAPTURE_FPS);
            let now = Instant::now();
            self.service(runtime, true, &inputs, now, now, hit_revision, |_, _| None);
            // Wait for this frame's reply; the reply is merged by service.
            let end = Instant::now() + TICK_DEADLINE * 2;
            while self.worker.as_ref().is_some_and(|worker| !worker.is_idle()) {
                anyhow::ensure!(!stop.is_stopped(), "capture cancelled");
                let now = Instant::now();
                self.service(runtime, false, &inputs, now, now, hit_revision, |_, _| None);
                if Instant::now() > end {
                    break;
                }
                std::thread::sleep(Duration::from_micros(200));
            }
            if let Some(reason) = &self.frozen {
                bail!("SceneScript capture: {reason}");
            }
        }
        println!(
            "scenescript capture: {} frames at {CAPTURE_FPS} fps to {time} s, silent audio, centred cursor, UTC",
            self.ticks
        );
        self.commit(renderer, gpu);
        Ok(())
    }

    fn layer_name(&self, index: usize) -> String {
        printable(self.names.get(index).map_or("?", String::as_str))
    }

    fn report(&mut self, key: String, message: String) {
        if self.reported.insert(key) {
            eprintln!("scenescript: {message}");
        }
    }

    fn freeze(&mut self, reason: String) {
        if self.frozen.is_some() {
            return;
        }
        if let Some(mut worker) = self.worker.take() {
            worker.retire(SceneWorkerError::Busy);
        }
        self.in_flight = None;
        eprintln!("scene scripts frozen: {reason}; the last applied state stays on screen");
        self.frozen = Some(reason);
    }

    #[cfg(test)]
    pub(crate) fn pending_images(&self) -> Vec<usize> {
        self.pending.keys().copied().collect()
    }
}

/// Drains the admitted prefix and leaves deferred writes queued for a later renderer.
fn take_admitted_updates<T>(
    updates: &mut BTreeMap<usize, T>,
    unadmitted_images: &Range<usize>,
) -> BTreeMap<usize, T> {
    if unadmitted_images.is_empty() {
        return std::mem::take(updates);
    }
    if updates
        .first_key_value()
        .is_none_or(|(&image, _)| unadmitted_images.contains(&image))
    {
        return BTreeMap::new();
    }
    let deferred = updates.split_off(&unadmitted_images.start);
    std::mem::replace(updates, deferred)
}

/// Blocks (at most `deadline`) for the first reply; `None` when stopped.
fn wait_reply(
    worker: &mut SceneLiveWorker,
    end: Instant,
    stop: &wlr_platform::StopToken,
) -> Result<Option<SceneDelta>> {
    loop {
        if stop.is_stopped() {
            return Ok(None);
        }
        if let Some(delta) = worker.poll().map_err(script_error)? {
            return Ok(Some(delta));
        }
        if Instant::now() > end {
            bail!("SceneScript preparation exceeded its wall deadline");
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// The outcome of a preparation that ran `init` inside it. A stop wins, then
/// the script's own failure (a preparation failure after it is only logged:
/// the script is the cause), then the preparation; `Ok(None)` also when
/// `init` saw the stop.
pub(crate) fn after_init<T>(
    prepared: Result<Option<Option<T>>>,
    init_error: Option<anyhow::Error>,
) -> Result<Option<T>> {
    match (prepared, init_error) {
        (Ok(None), _) => Ok(None),
        (prepared, Some(error)) => {
            if let Err(preparation) = prepared {
                eprintln!("scene preparation after the SceneScript failure: {preparation:#}");
            }
            Err(error)
        }
        (prepared, None) => prepared.map(Option::flatten),
    }
}

/// The script state after `init`; `None` when `stop` came first.
fn initial_state(
    worker: &mut SceneLiveWorker,
    setup: &SceneSetup,
    end: Instant,
    stop: &wlr_platform::StopToken,
) -> Result<Option<SceneState>> {
    let Some(first) = wait_reply(worker, end, stop)? else {
        return Ok(None);
    };
    let state = SceneState::initial(first, setup)
        .map_err(|error| script_error(SceneWorkerError::Script(error)))?;
    wlr_content::load_trace::mark("scenescript-init-end");
    Ok(Some(state))
}

fn script_error(error: SceneWorkerError) -> anyhow::Error {
    match error {
        SceneWorkerError::Script(SceneError::Unsupported(api)) => {
            anyhow::anyhow!("unsupported capability: SceneScript API {api}")
        }
        other => anyhow::Error::new(other).context("SceneScript worker"),
    }
}

/// Authored effect visibility overlaid with the post-`init` script state: what
/// the loader drew. Later differing values are a live boundary (decision `scenescript/layer-effects-api`).
fn loaded_effects(setup: &SceneSetup, outcome: &wlr_script::SceneOutcome) -> Vec<Vec<bool>> {
    setup
        .layers
        .iter()
        .zip(&outcome.layers)
        .map(|(layer, result)| {
            let mut visible: Vec<bool> = layer.effects.iter().map(|e| e.visible).collect();
            for change in &result.changes.effects {
                if let Some(slot) = visible.get_mut(change.index as usize) {
                    *slot = change.visible;
                }
            }
            visible
        })
        .collect()
}

/// Up to four packed f32 components, kept inline for comparisons on script ticks.
#[derive(Clone, Copy, Debug)]
struct ConstantScalars {
    values: [f32; 4],
    len: usize,
}

impl ConstantScalars {
    fn as_slice(&self) -> &[f32] {
        &self.values[..self.len]
    }

    fn same_uniform(self, other: Self) -> bool {
        self.len == other.len && self.values.map(f32::to_bits) == other.values.map(f32::to_bits)
    }
}

/// Uniform scalars of a program value; only numbers and vectors qualify.
fn constant_scalars(value: &wlr_script::ScriptValue) -> Option<ConstantScalars> {
    use wlr_script::ScriptValue;
    let source: &[f64] = match value {
        ScriptValue::Number(n) => std::slice::from_ref(n),
        ScriptValue::Vec2(v) => v,
        ScriptValue::Vec3(v) => v,
        ScriptValue::Vec4(v) => v,
        ScriptValue::Bool(_) | ScriptValue::Text(_) => return None,
    };
    let mut values = [0.0; 4];
    for (dest, &scalar) in values.iter_mut().zip(source) {
        *dest = scalar as f32;
    }
    Some(ConstantScalars {
        values,
        len: source.len(),
    })
}

fn printable(text: &str) -> String {
    text.chars()
        .take(MAX_DIAGNOSTIC_BYTES)
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}

/// Script view of the host spectrum: each resolution as analyzed, never resampled.
fn scene_audio(spectrum: &wlr_content::AudioSpectrum) -> SceneAudio {
    fn bands<const N: usize>([left, right]: &[[f32; N]; 2]) -> AudioBands {
        AudioBands {
            left: left.to_vec(),
            right: right.to_vec(),
        }
    }
    SceneAudio {
        bands16: bands(&spectrum.bands16),
        bands32: bands(&spectrum.bands32),
        bands64: bands(&spectrum.bands64),
    }
}

fn wall_millis() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(0))
        .min((1 << 53) - 1)
}

#[derive(Debug)]
struct FrameTick {
    sample: TickSample,
    next_slot: Instant,
}

#[derive(Debug)]
struct TickCadence {
    interval: Duration,
    last_runtime: Option<f64>,
    last_frame_tick: Option<FrameTick>,
}

impl TickCadence {
    fn new(interval: Duration) -> Self {
        Self {
            interval,
            last_runtime: None,
            last_frame_tick: None,
        }
    }

    fn set_interval(&mut self, interval: Duration) {
        if self.interval != interval {
            self.interval = interval;
            if let Some(tick) = &mut self.last_frame_tick {
                tick.next_slot = tick.sample.at() + interval;
            }
        }
    }

    fn wall_due(&self, sample: TickSample) -> bool {
        self.last_frame_tick.as_ref().is_none_or(|tick| {
            let at = sample.at();
            if at < tick.sample.at() + self.interval / 5 {
                return false;
            }
            match (sample, tick.sample) {
                // The platform has admitted this frame. A capped frame can
                // round early by up to a refresh, within one applied interval.
                (TickSample::Presentation(_), _) => {
                    tick.next_slot.saturating_duration_since(at) <= self.interval
                }
                // Give the next frame its slot even if it rounds late. If
                // frames stop, routine service takes over from the next slot.
                (_, TickSample::Presentation(_)) => at >= tick.next_slot + self.interval,
                (_, TickSample::Routine(_)) => {
                    tick.next_slot.saturating_duration_since(at) <= self.interval / 5
                }
            }
        })
    }

    /// A held scene clock skips ticks. A new scene epoch ticks immediately.
    fn due(&self, clock: Clock, runtime: f64, sample: impl Into<TickSample>) -> bool {
        self.last_runtime.is_none_or(|last| {
            runtime < last
                || (runtime > last
                    && match clock {
                        Clock::Wall => self.wall_due(sample.into()),
                        Clock::Fixed(_) => {
                            Duration::from_secs_f64(runtime - last) >= self.interval / 2
                        }
                    })
        })
    }

    /// Charges each live tick to one slot, including ticks sent on routine
    /// wakeups. Once a whole extra interval has elapsed, skip missed slots
    /// and resume from the current sample.
    fn sent(&mut self, clock: Clock, runtime: f64, sample: impl Into<TickSample>) {
        if clock == Clock::Wall {
            let sample = sample.into();
            let at = sample.at();
            let next_slot = self
                .last_frame_tick
                .as_ref()
                .filter(|_| self.last_runtime.is_some_and(|last| runtime >= last))
                .map(|tick| tick.next_slot + self.interval)
                .filter(|&slot| at < slot)
                .unwrap_or(at + self.interval);
            self.last_frame_tick = Some(FrameTick { sample, next_slot });
        }
        self.last_runtime = Some(runtime);
    }
}

/// `engine.frametime`: scene time since the last tick, at most one second of
/// wall time at the playback rate (1 s at 1×, 4 s at 4×) so a slow cadence
/// at high speed does not lose scene time; the tick interval before the first.
fn frametime(
    last: Option<f64>,
    runtime: f64,
    interval: Duration,
    rate: wlr_control::protocol::PlaybackRate,
) -> f64 {
    let bound = crate::playback_rate::at_least_wall(rate, Duration::from_secs(1)).as_secs_f64();
    last.map_or(interval.as_secs_f64(), |last| {
        (runtime - last).clamp(0.0, bound)
    })
}

#[cfg(test)]
#[path = "../tests/scene_script_live/host.rs"]
pub(crate) mod tests;

#[cfg(test)]
#[path = "../tests/scene_script_live/cadence.rs"]
mod cadence_tests;

#[cfg(test)]
#[path = "../tests/scene_script_live/media.rs"]
mod media_tests;

#[cfg(test)]
#[path = "../tests/scene_script_live/visible_changes.rs"]
mod visible_change_tests;
