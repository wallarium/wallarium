//! Bounded, owner-local CPU runtimes for SceneScript: one Vec3/Number property
//! (live tint), atomic text batches and one whole-scene runtime (snapshot).
//!
//! Untrusted compilation must run in a supervised child process: QuickJS's
//! cooperative interrupt does not cover its parser/compiler. This crate does
//! not authorize synchronous use on a frame or desktop thread.
mod color;
#[cfg(unix)]
mod protocol;
mod runtime;
mod scalar;
mod scene;
#[cfg(unix)]
mod scene_live;
#[cfg(unix)]
mod scene_worker;
mod value;
#[cfg(unix)]
mod worker;

pub use color::hsv_to_rgb;
pub use runtime::{Limits, PropertyVm, StopHandle};
pub use scalar::{Scalar, ScalarAssignment, ScalarTickInput, ScalarVm};
#[cfg(unix)]
pub use scalar::{ScalarWorker, ScalarWorkerEvent};
pub use scene::{
    AudioBands, CursorEvent, CursorEventKind, MAX_CURSOR_EVENTS, MAX_MEDIA_EVENTS, MediaEvent,
    SceneAudio, SceneError, SceneLimits, SceneTick, SceneVm, SoundEnded,
};
#[cfg(unix)]
pub use scene_live::{
    DeltaEffect, SceneDelta, SceneLiveWorker, SceneState, ScriptZone, run_scene_live_stdio,
};
#[cfg(unix)]
pub use scene_worker::{
    MAX_SNAPSHOT_TICKS, SceneWorkerError, run_scene_snapshot, run_scene_worker_stdio,
};
pub use value::{
    Assignment, ClockSnapshot, PropertyId, ScriptError, TickInput, TransactionId, Vec3,
};

// The protocol this runtime speaks, defined once for it and the content crate
// (decision `scenescript/protocol-single-source`).
pub use wlr_script_protocol::{
    Binding, CreatedLayer, EffectChange, EffectInit, LayerChanges, LayerInit, LayerKind,
    LayerOutcome, MAX_DIAGNOSTIC_BYTES, MAX_LAYER_EFFECTS, MAX_SCENE_LAYERS, MAX_SCENE_PROGRAMS,
    MAX_SCENE_SOURCE_BYTES, MAX_SCENE_TEXT_BYTES, MAX_SOUND_VOLUME, ProgramInit, ProgramOutcome,
    SceneOutcome, SceneSetup, ScriptValue, SoundPlayState, SoundState,
};

#[cfg(unix)]
pub use worker::{Retirement, ScriptWorker, WorkerError, WorkerEvent, run_worker_stdio};

pub use runtime::text::{
    MAX_TEXT_BYTES, MAX_TEXT_PROGRAMS, MAX_TEXT_SOURCE_BYTES, TextBatch, TextBatchVm, TextProgram,
    TextProperty, TextTransaction,
};

#[cfg(unix)]
mod text_worker;
#[cfg(unix)]
pub use text_worker::{TextWorker, TextWorkerEvent, run_text_worker_stdio};
