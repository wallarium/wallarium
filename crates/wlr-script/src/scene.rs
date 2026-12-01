//! One QuickJS runtime per scene: every authored property module of the scene,
//! the original's shared globals (`thisScene`, `engine`, `input`, `shared`,
//! timers, `WEMath`/`WEColor`/`WEVector`) and per-module `thisLayer`.
//!
//! Untrusted compilation must run in a supervised child process (see
//! [`run_scene_worker_stdio`]); QuickJS's interrupt does not cover its parser.
//! Values cross the boundary only as typed, validated [`SceneOutcome`] data.
use std::{cell::RefCell, rc::Rc, time::Duration};

use rquickjs::{
    Context, Ctx, Function, Module, Object, Persistent, Runtime, Value,
    loader::{ImportAttributes, Loader, Resolver},
    module::Declared,
    promise::PromiseState,
};
use serde::{Deserialize, Serialize};
use wlr_script_protocol::{
    Binding, LayerInit, LayerKind, MAX_ANIMATION_FRAMES, MAX_LAYER_EFFECTS, MAX_NAME_BYTES,
    MAX_SCENE_LAYERS, MAX_SCENE_PROGRAMS, MAX_SCENE_SOURCE_BYTES, MAX_SCENE_TEXT_BYTES,
    MAX_SCENE_VALUE, MAX_SOUND_VOLUME, SceneOutcome, SceneSetup, ScriptValue, SoundState,
};

use crate::runtime::{Budget, SystemClock};
#[cfg(unix)]
use crate::scene_live::{SceneDelta, SceneState};

mod outcome;
pub(crate) use outcome::AuthoredLayer;
#[cfg(all(unix, test))]
pub(crate) use outcome::validate_outcome;
// Re-exported for the unix-only live worker's merge (`scene_live`).
#[cfg(unix)]
pub(crate) use outcome::{
    validate_counts, validate_diagnostics, validate_layer_outcome, validate_order, validate_program,
};

const MAX_RESULT_BYTES: usize = 8 * 1024 * 1024;

/// One layer per program at most, with one hover transition, one move and
/// either a down or an up and a click per layer in a tick.
pub const MAX_CURSOR_EVENTS: usize = 4 * MAX_SCENE_PROGRAMS;

/// Maximum number of media events queued in one scene tick.
pub const MAX_MEDIA_EVENTS: usize = 8;

/// Resource caps of one scene runtime. Init uses wall time; ticks use
/// owner-thread CPU time. The host still owns an outer wall watchdog.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SceneLimits {
    pub heap_bytes: usize,
    pub stack_bytes: usize,
    pub init_budget: Duration,
    pub tick_budget: Duration,
}
impl Default for SceneLimits {
    fn default() -> Self {
        Self {
            heap_bytes: 64 * 1024 * 1024,
            stack_bytes: 256 * 1024,
            init_budget: Duration::from_millis(2000),
            tick_budget: Duration::from_millis(50),
        }
    }
}
impl SceneLimits {
    fn validate(self) -> Result<Self, SceneError> {
        let max = Self::default();
        if self.heap_bytes == 0
            || self.heap_bytes > max.heap_bytes
            || self.stack_bytes == 0
            || self.stack_bytes > max.stack_bytes
            || self.init_budget.is_zero()
            || self.init_budget > max.init_budget
            || self.tick_budget.is_zero()
            || self.tick_budget > max.tick_budget
        {
            return Err(SceneError::Invalid("scene limits"));
        }
        Ok(self)
    }
}
fn validate_value(value: &ScriptValue) -> Result<(), SceneError> {
    let numbers: &[f64] = match value {
        ScriptValue::Bool(_) => &[],
        ScriptValue::Number(n) => std::slice::from_ref(n),
        ScriptValue::Vec2(v) => v,
        ScriptValue::Vec3(v) => v,
        ScriptValue::Vec4(v) => v,
        ScriptValue::Text(text) => return check_text(text),
    };
    check_numbers(numbers)
}

fn validate_sound(sound: &SoundState) -> Result<(), SceneError> {
    if sound.volume.is_finite() && (0.0..=MAX_SOUND_VOLUME).contains(&sound.volume) {
        Ok(())
    } else {
        Err(SceneError::Invalid("sound volume"))
    }
}

/// The host's playback of a sound layer ended on its own (a single track
/// finished) after start number `starts`; `isPlaying()` then turns false
/// unless the script restarted the layer since.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SoundEnded {
    pub layer: u32,
    pub starts: u32,
}

/// SceneScript cursor callback (decision `scene/script-cursor-events`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CursorEventKind {
    #[serde(rename = "cursorEnter")]
    Enter,
    #[serde(rename = "cursorLeave")]
    Leave,
    #[serde(rename = "cursorMove")]
    Move,
    #[serde(rename = "cursorDown")]
    Down,
    #[serde(rename = "cursorUp")]
    Up,
    #[serde(rename = "cursorClick")]
    Click,
}

/// Host cursor sample for one layer. Both coordinate frames are Y-up.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CursorEvent {
    pub kind: CursorEventKind,
    pub layer: u32,
    /// Whether press capture alone routed this event, including forced releases.
    pub captured: bool,
    pub world: [f64; 3],
    pub local: [f64; 3],
}

/// Host media event for the corresponding SceneScript callback.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", deny_unknown_fields)]
pub enum MediaEvent {
    #[serde(rename = "mediaStatusChanged")]
    Status { enabled: bool },
    #[serde(rename = "mediaPropertiesChanged")]
    Properties {
        title: String,
        artist: String,
        sub_title: String,
        album_title: String,
        album_artist: String,
        genres: String,
        content_type: String,
    },
    /// Cover availability and normalized RGB palette.
    #[serde(rename = "mediaThumbnailChanged")]
    Thumbnail {
        has_thumbnail: bool,
        primary: [f64; 3],
        secondary: [f64; 3],
        tertiary: [f64; 3],
        text: [f64; 3],
        high_contrast: [f64; 3],
    },
    /// Playback state: 0 is stopped, 1 is playing, and 2 is paused.
    #[serde(rename = "mediaPlaybackChanged")]
    Playback { state: u8 },
    /// Position and duration in seconds.
    #[serde(rename = "mediaTimelineChanged")]
    Timeline { position: f64, duration: f64 },
}

/// One resolution of the current frame's stereo spectrum.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AudioBands {
    pub left: Vec<f32>,
    pub right: Vec<f32>,
}

/// Current stereo spectrum at the three engine resolutions; a buffer from
/// `engine.registerAudioBuffers(n)` reads the `n`-band spectrum, not a resampling.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SceneAudio {
    pub bands16: AudioBands,
    pub bands32: AudioBands,
    pub bands64: AudioBands,
}

/// One frame of host inputs.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SceneTick {
    /// Seconds since the scene started.
    pub runtime: f64,
    /// Seconds since the previous tick.
    pub frametime: f64,
    /// Wall clock seen by `Date`, integer milliseconds since the Unix epoch.
    pub epoch_millis: u64,
    /// Cursor in canvas coordinates; `None` keeps the previous position.
    pub cursor: Option<[f64; 2]>,
    pub cursor_down: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cursor_events: Vec<CursorEvent>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub media_events: Vec<MediaEvent>,
    /// `None` is silence.
    pub audio: Option<SceneAudio>,
    /// Sound layers whose playback ended since the previous tick, reported
    /// by the host's playback (a snapshot; scripts never query it).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sound_ended: Vec<SoundEnded>,
}

/// Terminal runtime failures. Exceptions inside one module are not errors:
/// that module is disabled with a diagnostic, as the original keeps the value.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SceneError {
    /// A script used API this runtime does not implement. Sanitised name.
    Unsupported(String),
    /// Input rejected before evaluation.
    Invalid(&'static str),
    BudgetExceeded,
    MemoryLimit,
    /// Engine or protocol failure; no hostile text is carried.
    Engine,
}
impl std::fmt::Display for SceneError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported(name) => write!(f, "unsupported SceneScript API {name}"),
            Self::Invalid(what) => write!(f, "invalid SceneScript input: {what}"),
            Self::BudgetExceeded => f.write_str("SceneScript execution budget exceeded"),
            Self::MemoryLimit => f.write_str("SceneScript memory limit exceeded"),
            Self::Engine => f.write_str("SceneScript engine failure"),
        }
    }
}
impl std::error::Error for SceneError {}

/// Owner-local scene runtime. Persistent roots precede context/runtime in drop order.
pub struct SceneVm {
    api: Option<Persistent<Object<'static>>>,
    context: Context,
    runtime: Runtime,
    budget: Rc<Budget>,
    unsupported: Rc<RefCell<Option<String>>>,
    limits: SceneLimits,
    setup: SceneSetupShape,
    /// What [`delta`](SceneVm::delta) reported so far; `None` before the
    /// first call. Unix only, like the live worker that consumes it.
    #[cfg(unix)]
    reported: Option<SceneState>,
    faulted: bool,
}
impl std::fmt::Debug for SceneVm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SceneVm")
            .field("limits", &self.limits)
            .field("faulted", &self.faulted)
            .finish_non_exhaustive()
    }
}

/// Shape retained to validate the result against the setup.
#[derive(Clone, Debug)]
struct SceneSetupShape {
    layers: Vec<AuthoredLayer>,
    programs: usize,
}

impl SceneVm {
    /// Evaluates every module as its owner, then runs `init` and
    /// `applyUserProperties`. Must run inside a host-supervised process.
    pub fn prepare(setup: &SceneSetup, limits: SceneLimits) -> Result<Self, SceneError> {
        let limits = limits.validate()?;
        validate_setup(setup)?;
        let budget = Rc::new(
            Budget::initial(limits.init_budget, Rc::new(SystemClock))
                .map_err(|_| SceneError::Invalid("scene init budget"))?,
        );
        let runtime = Runtime::new().map_err(|_| SceneError::Engine)?;
        runtime.set_memory_limit(limits.heap_bytes);
        runtime.set_max_stack_size(limits.stack_bytes);
        let unsupported = Rc::new(RefCell::new(None));
        runtime.set_loader(LibraryResolver(Rc::clone(&unsupported)), LibraryLoader);
        let interrupt = Rc::clone(&budget);
        runtime.set_interrupt_handler(Some(Box::new(move || interrupt.check().is_err())));
        // Full ES intrinsics (JSON, Proxy, Map, typed arrays, RegExp, …); the
        // bootstrap closes eval/Function. quickjs-libc (std/os) is not linked.
        let context = Context::full(&runtime).map_err(|_| SceneError::Engine)?;
        let setup_json = serde_json::to_string(setup).map_err(|_| SceneError::Engine)?;
        let record = Rc::clone(&unsupported);
        let api = context.with(|ctx| -> Result<_, SceneError> {
            let host = Object::new(ctx.clone()).map_err(|_| SceneError::Engine)?;
            host.set(
                "unsupported",
                Function::new(ctx.clone(), move |name: String| {
                    let mut slot = record.borrow_mut();
                    if slot.is_none() {
                        *slot = Some(sanitize_api(&name));
                    }
                }),
            )
            .map_err(|_| SceneError::Engine)?;
            let bootstrap: Function = ctx.eval(BOOTSTRAP).map_err(|_| SceneError::Engine)?;
            let api: Object = bootstrap
                .call((host, setup_json.as_str()))
                .map_err(|_| SceneError::Engine)?;
            let enter: Function = api.get("enter").map_err(|_| SceneError::Engine)?;
            let register: Function = api.get("register").map_err(|_| SceneError::Engine)?;
            let fail: Function = api.get("fail").map_err(|_| SceneError::Engine)?;
            for (index, program) in setup.programs.iter().enumerate() {
                enter
                    .call::<_, ()>((index as i32,))
                    .map_err(|_| SceneError::Engine)?;
                let name = format!("scene-module-{index}");
                let evaluated = Module::declare(ctx.clone(), name, program.source.as_bytes())
                    .and_then(Module::eval);
                enter.call::<_, ()>((-1,)).map_err(|_| SceneError::Engine)?;
                check_fatal(&budget, &unsupported, &ctx)?;
                let failure = match evaluated {
                    Ok((module, promise)) => match promise.state() {
                        PromiseState::Resolved => match module.namespace() {
                            Ok(namespace) => {
                                register
                                    .call::<_, ()>((index as i32, namespace))
                                    .map_err(|_| SceneError::Engine)?;
                                None
                            }
                            Err(_) => Some("namespace".to_owned()),
                        },
                        PromiseState::Pending => {
                            return Err(SceneError::Unsupported("top-level await".into()));
                        }
                        PromiseState::Rejected => {
                            let _ = promise.result::<Value>();
                            Some(exception_name(&ctx))
                        }
                    },
                    Err(rquickjs::Error::Exception) => Some(exception_name(&ctx)),
                    Err(_) => Some("module".to_owned()),
                };
                if failure.as_deref() == Some("InternalError") {
                    return Err(SceneError::MemoryLimit);
                }
                if let Some(name) = failure {
                    fail.call::<_, ()>((index as i32, name))
                        .map_err(|_| SceneError::Engine)?;
                }
            }
            let start: Function = api.get("start").map_err(|_| SceneError::Engine)?;
            let started = start.call::<_, ()>(());
            check_fatal(&budget, &unsupported, &ctx)?;
            started.map_err(|error| fatal_exception(&ctx, error))?;
            Ok(Persistent::save(&ctx, api))
        });
        let mut vm = Self {
            api: None,
            context,
            runtime,
            budget,
            unsupported,
            limits,
            setup: SceneSetupShape {
                layers: setup.layers.iter().map(AuthoredLayer::of).collect(),
                programs: setup.programs.len(),
            },
            #[cfg(unix)]
            reported: None,
            faulted: true,
        };
        vm.api = Some(vm.finish(api)?);
        vm.faulted = false;
        Ok(vm)
    }

    /// Dispatches media and cursor events, runs due timers, then calls every
    /// live module's `update` in authored order.
    pub fn tick(&mut self, input: &SceneTick) -> Result<(), SceneError> {
        self.ensure_running()?;
        validate_tick(input)?;
        if let Err(error) = self.budget.begin_tick(self.limits.tick_budget) {
            self.faulted = true;
            return Err(budget_error(error));
        }
        let json = serde_json::to_string(input).map_err(|_| SceneError::Engine)?;
        let result = self.call_api("tick", Some(&json)).map(|_| ());
        self.finish(result)
    }

    /// Current state: changed layer properties, created layers, final order
    /// and changed detached values. Every field is validated here.
    pub fn outcome(&mut self) -> Result<SceneOutcome, SceneError> {
        self.ensure_running()?;
        let text = self.call_api("result", None);
        let text = self.finish(text)?.ok_or(SceneError::Engine)?;
        let outcome: SceneOutcome =
            serde_json::from_str(&text).map_err(|_| SceneError::Invalid("scene result shape"))?;
        outcome::validate_outcome(&outcome, &self.setup.layers, self.setup.programs)?;
        Ok(outcome)
    }

    /// What changed in the cumulative outcome since the previous call: the
    /// whole outcome on the first call, then only the layers, programs, order
    /// and diagnostics the runtime touched since, minus those whose value did
    /// not change. Equal to [`SceneDelta::between`] the outcomes before and
    /// after (debug builds assert it against a full [`outcome`](Self::outcome)).
    ///
    /// Do not mix with [`outcome`](Self::outcome) on the same VM in release
    /// code: a full read also clears the runtime's change marks.
    ///
    /// # Errors
    /// As [`outcome`](Self::outcome).
    #[cfg(unix)]
    pub fn delta(&mut self) -> Result<SceneDelta, SceneError> {
        if self.reported.is_none() {
            let outcome = self.outcome()?;
            let delta = SceneDelta::between(None, &outcome);
            self.reported = Some(SceneState::from_outcome(
                outcome,
                self.setup.layers.clone(),
                self.setup.programs,
            ));
            return Ok(delta);
        }
        self.ensure_running()?;
        let text = self.call_api("changes", None);
        let text = match self.finish(text) {
            Ok(Some(text)) => text,
            Ok(None) => return Err(self.fault(SceneError::Engine)),
            Err(error) => return Err(error),
        };
        let raw: SceneDelta = match serde_json::from_str(&text) {
            Ok(raw) => raw,
            Err(_) => return Err(self.fault(SceneError::Invalid("scene changes shape"))),
        };
        let merged = match self.reported.as_mut() {
            Some(reported) => reported.merge(raw),
            None => Err(SceneError::Engine),
        };
        let delta = match merged {
            Ok(delta) => delta,
            Err(error) => return Err(self.fault(error)),
        };
        // `result()` right after `changes()` must leave the VM as it was, or debug and release
        // diverge; guarded by tests/scene_delta.rs `full_read_after_a_report_changes_nothing`.
        #[cfg(debug_assertions)]
        {
            let full = self.outcome()?;
            let reported = self.reported.as_ref().map(SceneState::outcome);
            assert_eq!(
                reported,
                Some(&full),
                "incremental scene outcome diverged from the full one"
            );
        }
        Ok(delta)
    }

    #[cfg(unix)]
    fn fault(&mut self, error: SceneError) -> SceneError {
        self.faulted = true;
        error
    }

    fn ensure_running(&self) -> Result<(), SceneError> {
        if self.faulted {
            Err(SceneError::Engine)
        } else {
            Ok(())
        }
    }

    fn call_api(&self, name: &str, argument: Option<&str>) -> Result<Option<String>, SceneError> {
        self.context.with(|ctx| {
            let api = self
                .api
                .as_ref()
                .ok_or(SceneError::Engine)?
                .clone()
                .restore(&ctx)
                .map_err(|_| SceneError::Engine)?;
            let function: Function = api.get(name).map_err(|_| SceneError::Engine)?;
            let value: Value = match argument {
                Some(argument) => function.call((argument,)),
                None => function.call(()),
            }
            .map_err(|error| fatal_exception(&ctx, error))?;
            check_fatal(&self.budget, &self.unsupported, &ctx)?;
            let Some(string) = value.as_string() else {
                return Ok(None);
            };
            // Length in UTF-16 units bounds the UTF-8 conversion (at most 3x).
            let length: usize = ctx
                .eval::<Function, _>("s => s.length")
                .and_then(|f| f.call((string.clone(),)))
                .map_err(|_| SceneError::Engine)?;
            if length.saturating_mul(3) > MAX_RESULT_BYTES {
                return Err(SceneError::Invalid("scene result too large"));
            }
            string.to_string().map(Some).map_err(|_| SceneError::Engine)
        })
    }

    fn finish<T>(&mut self, result: Result<T, SceneError>) -> Result<T, SceneError> {
        let checked = (|| {
            if let Some(name) = self.unsupported.borrow().clone() {
                return Err(SceneError::Unsupported(name));
            }
            self.budget.check().map_err(budget_error)?;
            if self.runtime.is_job_pending() {
                return Err(SceneError::Unsupported("Promise jobs".into()));
            }
            result
        })();
        if checked.is_err() {
            self.faulted = true;
        }
        checked
    }
}

fn budget_error(error: crate::ScriptError) -> SceneError {
    match error {
        crate::ScriptError::BudgetExceeded => SceneError::BudgetExceeded,
        crate::ScriptError::MemoryLimit => SceneError::MemoryLimit,
        _ => SceneError::Engine,
    }
}

/// Budget or unsupported API recorded during a JS operation is terminal even
/// when the script caught the resulting exception.
fn check_fatal(
    budget: &Budget,
    unsupported: &RefCell<Option<String>>,
    _ctx: &Ctx<'_>,
) -> Result<(), SceneError> {
    if let Some(name) = unsupported.borrow().clone() {
        return Err(SceneError::Unsupported(name));
    }
    budget.check().map_err(budget_error)
}

/// An exception escaping the trusted host API is a runtime fault. Engine
/// InternalErrors (out of memory, stack overflow) are reported as memory.
fn fatal_exception(ctx: &Ctx<'_>, error: rquickjs::Error) -> SceneError {
    match error {
        rquickjs::Error::Allocation => SceneError::MemoryLimit,
        rquickjs::Error::Exception => {
            // Out of memory: an InternalError, or null when QuickJS could not
            // allocate even that error object.
            let value = ctx.catch();
            let internal = value
                .as_object()
                .and_then(|object| object.get::<_, Value>("name").ok())
                .and_then(|name| name.as_string().and_then(|s| s.to_string().ok()))
                .is_some_and(|name| name == "InternalError");
            if internal || value.is_null() {
                SceneError::MemoryLimit
            } else {
                SceneError::Engine
            }
        }
        _ => SceneError::Engine,
    }
}

/// Only the constructor name of a thrown value crosses into diagnostics.
fn exception_name(ctx: &Ctx<'_>) -> String {
    let value = ctx.catch();
    let name = value
        .as_object()
        .and_then(|object| object.get::<_, Value>("name").ok())
        .and_then(|name| name.as_string().and_then(|s| s.to_string().ok()))
        .unwrap_or_else(|| "exception".to_owned());
    sanitize_api(&name)
}

/// Keeps a bounded identifier-like rendering of a hostile string.
pub(crate) fn sanitize_api(name: &str) -> String {
    let mut out = String::with_capacity(name.len().min(96));
    for c in name.chars().take(96) {
        out.push(if c.is_ascii_alphanumeric() || " ._()-'".contains(c) {
            c
        } else {
            '?'
        });
    }
    out
}

fn check_numbers(numbers: &[f64]) -> Result<(), SceneError> {
    if numbers
        .iter()
        .all(|n| n.is_finite() && n.abs() <= MAX_SCENE_VALUE)
    {
        Ok(())
    } else {
        Err(SceneError::Invalid("non-finite or out-of-range number"))
    }
}
fn is_valid_pointsize(pointsize: f64) -> bool {
    pointsize > 0.0 && pointsize <= MAX_SCENE_VALUE
}
fn check_text(text: &str) -> Result<(), SceneError> {
    if text.len() > MAX_SCENE_TEXT_BYTES || text.contains('\0') {
        Err(SceneError::Invalid("text value bounds"))
    } else {
        Ok(())
    }
}
fn check_name(text: &str) -> Result<(), SceneError> {
    if text.len() > MAX_NAME_BYTES || text.contains('\0') {
        Err(SceneError::Invalid("name bounds"))
    } else {
        Ok(())
    }
}

fn validate_layer(layer: &LayerInit) -> Result<(), SceneError> {
    check_name(&layer.name)?;
    check_name(&layer.alignment)?;
    if let Some(text) = &layer.text {
        if layer.kind != LayerKind::Text {
            return Err(SceneError::Invalid("text on a non-text layer"));
        }
        check_text(text)?;
    }
    match (layer.kind, layer.pointsize) {
        (LayerKind::Text, Some(pointsize)) if is_valid_pointsize(pointsize) => {}
        (LayerKind::Text, _) => return Err(SceneError::Invalid("text layer pointsize")),
        (_, None) => {}
        (_, Some(_)) => return Err(SceneError::Invalid("pointsize on a non-text layer")),
    }
    check_numbers(&layer.origin)?;
    check_numbers(&layer.scale)?;
    check_numbers(&layer.angles)?;
    check_numbers(&layer.color)?;
    check_numbers(&layer.parallax_depth)?;
    if layer.effects.len() > MAX_LAYER_EFFECTS {
        return Err(SceneError::Invalid("layer effect count"));
    }
    for effect in &layer.effects {
        check_name(&effect.name)?;
    }
    if let Some(frames) = &layer.texture_animation
        && (frames.is_empty()
            || frames.len() > MAX_ANIMATION_FRAMES
            || frames
                .iter()
                .any(|seconds| !seconds.is_finite() || *seconds <= 0.0 || *seconds > 86_400.0))
    {
        return Err(SceneError::Invalid("layer texture animation"));
    }
    match (&layer.sound, layer.kind) {
        (Some(sound), LayerKind::Sound) => validate_sound(sound)?,
        (None, _) => {}
        (Some(_), _) => return Err(SceneError::Invalid("sound state on a non-sound layer")),
    }
    check_numbers(&[layer.alpha])
}

fn validate_setup(setup: &SceneSetup) -> Result<(), SceneError> {
    if setup.programs.is_empty() || setup.programs.len() > MAX_SCENE_PROGRAMS {
        return Err(SceneError::Invalid("program count"));
    }
    if setup.layers.is_empty() || setup.layers.len() > MAX_SCENE_LAYERS {
        return Err(SceneError::Invalid("layer count"));
    }
    check_numbers(&setup.canvas)?;
    if setup.canvas.iter().any(|n| *n < 1.0) || setup.epoch_millis >= 1 << 53 {
        return Err(SceneError::Invalid("canvas or clock"));
    }
    for (index, layer) in setup.layers.iter().enumerate() {
        validate_layer(layer)?;
        if layer
            .parent
            .is_some_and(|parent| parent as usize >= setup.layers.len() || parent as usize == index)
        {
            return Err(SceneError::Invalid("layer parent"));
        }
    }
    let mut source = 0usize;
    for program in &setup.programs {
        if program.layer as usize >= setup.layers.len() || program.source.is_empty() {
            return Err(SceneError::Invalid("program owner or source"));
        }
        check_name(&program.property)?;
        validate_value(&program.value)?;
        let kind_matches = matches!(
            (program.binding, &program.value),
            (Binding::Detached, _)
                | (
                    Binding::Origin | Binding::Scale | Binding::Angles | Binding::Color,
                    ScriptValue::Vec3(_)
                )
                | (
                    Binding::Alpha | Binding::Pointsize | Binding::Volume,
                    ScriptValue::Number(_)
                )
                | (Binding::Visible, ScriptValue::Bool(_))
                | (Binding::Text, ScriptValue::Text(_))
                | (Binding::ParallaxDepth, ScriptValue::Vec2(_))
        );
        if !kind_matches {
            return Err(SceneError::Invalid("binding kind"));
        }
        let owner = &setup.layers[program.layer as usize];
        if program.binding == Binding::Volume && owner.sound.is_none() {
            return Err(SceneError::Invalid("volume binding without a sound layer"));
        }
        if program.binding == Binding::Pointsize && owner.kind != LayerKind::Text {
            return Err(SceneError::Invalid(
                "pointsize binding without a text layer",
            ));
        }
        if let Some(effect) = program.effect
            && (program.binding != Binding::Detached
                || !matches!(program.value, ScriptValue::Bool(_))
                || effect as usize >= owner.effects.len())
        {
            return Err(SceneError::Invalid("effect binding"));
        }
        source = source.saturating_add(program.source.len());
        let properties = serde_json::to_string(&program.properties)
            .map_err(|_| SceneError::Invalid("script properties"))?;
        if program.properties.len() > 64 || properties.len() > 64 * 1024 {
            return Err(SceneError::Invalid("script properties bounds"));
        }
    }
    if source > MAX_SCENE_SOURCE_BYTES {
        return Err(SceneError::Invalid("total source size"));
    }
    let user = serde_json::to_string(&setup.user_properties)
        .map_err(|_| SceneError::Invalid("user properties"))?;
    if user.len() > 256 * 1024 {
        return Err(SceneError::Invalid("user properties bounds"));
    }
    Ok(())
}

fn validate_tick(input: &SceneTick) -> Result<(), SceneError> {
    check_numbers(&[input.runtime, input.frametime])?;
    if input.runtime < 0.0 || input.frametime < 0.0 || input.epoch_millis >= 1 << 53 {
        return Err(SceneError::Invalid("tick clock"));
    }
    if let Some(cursor) = input.cursor {
        check_numbers(&cursor)?;
    }
    if input.cursor_events.len() > MAX_CURSOR_EVENTS {
        return Err(SceneError::Invalid("cursor event count"));
    }
    for event in &input.cursor_events {
        if event.layer as usize >= MAX_SCENE_LAYERS {
            return Err(SceneError::Invalid("cursor event layer"));
        }
        if !event
            .world
            .iter()
            .chain(&event.local)
            .all(|n| n.is_finite())
        {
            return Err(SceneError::Invalid("cursor event position"));
        }
    }
    if input.media_events.len() > MAX_MEDIA_EVENTS {
        return Err(SceneError::Invalid("media event count"));
    }
    for event in &input.media_events {
        match event {
            MediaEvent::Status { .. } => {}
            MediaEvent::Properties {
                title,
                artist,
                sub_title,
                album_title,
                album_artist,
                genres,
                content_type,
            } => {
                if [
                    title,
                    artist,
                    sub_title,
                    album_title,
                    album_artist,
                    genres,
                    content_type,
                ]
                .into_iter()
                .any(|text| text.len() > MAX_SCENE_TEXT_BYTES)
                {
                    return Err(SceneError::Invalid("media event text"));
                }
            }
            MediaEvent::Thumbnail {
                primary,
                secondary,
                tertiary,
                text,
                high_contrast,
                ..
            } => {
                if ![primary, secondary, tertiary, text, high_contrast]
                    .into_iter()
                    .flatten()
                    .all(|component| (0.0..=1.0).contains(component))
                {
                    return Err(SceneError::Invalid("media event thumbnail color"));
                }
            }
            MediaEvent::Playback { state } => {
                if *state > 2 {
                    return Err(SceneError::Invalid("media event playback state"));
                }
            }
            MediaEvent::Timeline { position, duration } => {
                if ![*position, *duration]
                    .into_iter()
                    .all(|n| n.is_finite() && n >= 0.0)
                {
                    return Err(SceneError::Invalid("media event timeline"));
                }
            }
        }
    }
    if let Some(audio) = &input.audio {
        let bands = |b: &AudioBands, n: usize| {
            [&b.left, &b.right]
                .iter()
                .all(|c| c.len() == n && c.iter().all(|v| v.is_finite()))
        };
        if !bands(&audio.bands16, 16) || !bands(&audio.bands32, 32) || !bands(&audio.bands64, 64) {
            return Err(SceneError::Invalid("audio bands"));
        }
    }
    if input.sound_ended.len() > MAX_SCENE_LAYERS {
        return Err(SceneError::Invalid("sound ended count"));
    }
    Ok(())
}

/// Built-in library modules only; any other import is an explicit refusal.
struct LibraryResolver(Rc<RefCell<Option<String>>>);
impl Resolver for LibraryResolver {
    fn resolve<'js>(
        &mut self,
        _ctx: &Ctx<'js>,
        _base: &str,
        name: &str,
        attributes: Option<ImportAttributes<'js>>,
    ) -> rquickjs::Result<String> {
        if LIBRARIES.iter().any(|(library, _)| *library == name) && attributes.is_none() {
            Ok(name.to_owned())
        } else {
            let mut slot = self.0.borrow_mut();
            if slot.is_none() {
                *slot = Some(format!("module {}", sanitize_api(name)));
            }
            Err(rquickjs::Error::new_resolving("scene", "unavailable"))
        }
    }
}
struct LibraryLoader;
impl Loader for LibraryLoader {
    fn load<'js>(
        &mut self,
        ctx: &Ctx<'js>,
        name: &str,
        _attributes: Option<ImportAttributes<'js>>,
    ) -> rquickjs::Result<Module<'js, Declared>> {
        let (_, source) = LIBRARIES
            .iter()
            .find(|(library, _)| *library == name)
            .ok_or_else(|| rquickjs::Error::new_loading(name))?;
        Module::declare(ctx.clone(), name, *source)
    }
}

const LIBRARIES: [(&str, &str); 3] = [
    (
        "WEMath",
        "const L = globalThis.__weLibraries.WEMath;\
         export const PI = L.PI, TAU = L.TAU, deg2rad = L.deg2rad, rad2deg = L.rad2deg,\
         mix = L.mix, smoothStep = L.smoothStep, clamp = L.clamp;",
    ),
    (
        "WEColor",
        "const L = globalThis.__weLibraries.WEColor;\
         export const hsv2rgb = L.hsv2rgb, rgb2hsv = L.rgb2hsv,\
         normalizeColor = L.normalizeColor, expandColor = L.expandColor;",
    ),
    (
        "WEVector",
        "const L = globalThis.__weLibraries.WEVector;\
         export const angleVector2 = L.angleVector2, vectorAngle2 = L.vectorAngle2;",
    ),
];

const BOOTSTRAP: &str = include_str!("scene/bootstrap.js");

#[cfg(test)]
mod bootstrap_bounds {
    use super::*;
    use wlr_script_protocol::{MAX_DIAGNOSTIC_BYTES, MAX_DIAGNOSTICS};

    /// The bootstrap's copy of bound `name`: its one `const NAME = <number>;`.
    fn bootstrap_constant(name: &str) -> f64 {
        let prefix = format!("const {name} = ");
        let mut found = BOOTSTRAP
            .lines()
            .filter_map(|line| line.trim().strip_prefix(prefix.as_str()));
        let value = found
            .next()
            .unwrap_or_else(|| panic!("bootstrap.js declares {name}"));
        assert!(found.next().is_none(), "bootstrap.js declares {name} once");
        value
            .strip_suffix(';')
            .and_then(|literal| literal.parse().ok())
            .unwrap_or_else(|| panic!("bootstrap.js {name} is a numeric literal: {value}"))
    }

    /// JavaScript cannot import the protocol crate, so the bootstrap's copies
    /// of its bounds are checked against it (decision
    /// `scenescript/protocol-single-source`).
    #[test]
    fn bootstrap_bounds_match_the_protocol() {
        for (name, bound) in [
            ("MAX_SOUND_VOLUME", MAX_SOUND_VOLUME),
            ("MAX_VALUE", MAX_SCENE_VALUE),
            ("MAX_TEXT", MAX_SCENE_TEXT_BYTES as f64),
            ("MAX_LAYERS", MAX_SCENE_LAYERS as f64),
            ("MAX_CURSOR_EVENTS", MAX_CURSOR_EVENTS as f64),
            ("MAX_MEDIA_EVENTS", MAX_MEDIA_EVENTS as f64),
            ("MAX_NAME", MAX_NAME_BYTES as f64),
            ("MAX_DIAGNOSTICS", MAX_DIAGNOSTICS as f64),
            ("MAX_DIAGNOSTIC_BYTES", MAX_DIAGNOSTIC_BYTES as f64),
        ] {
            assert_eq!(bootstrap_constant(name), bound, "bootstrap.js {name}");
        }
    }
}
