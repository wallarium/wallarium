//! Bounded wallpaper PCM playback and output-monitor spectrum analysis.

pub mod frames;
mod monitor;
mod monitor_trace;
mod observation;
pub mod other_audio;
mod output;
mod playback;
#[cfg(target_os = "linux")]
mod pulse;
pub mod reopen;
mod scene_spectrum;
#[cfg(feature = "sim")]
mod sim;
mod spectrum;
pub mod tempo;
#[cfg(feature = "test-support")]
pub mod test_support;
pub use monitor::{
    MonitorCapture, MonitorFailure, MonitorFailureKind, MonitorTarget, SceneMonitorCapture,
};
pub use monitor_trace::{
    MONITOR_RAW_MAX_EVENTS, MONITOR_RAW_MAX_FRAMES, MONITOR_RAW_METADATA_BYTES, MonitorRawEvent,
    MonitorRawEventKind, MonitorRawFault, MonitorRawIdentity, MonitorRawLimits,
    MonitorRawRecording, MonitorRawStatus, MonitorRawTiming,
};
pub use observation::observation_age;
pub use output::AudioOutput;
pub use playback::{
    BufferRequest, Playback, PlaybackFinishReport, PlaybackOptions, PlaybackRecoveryReason,
    PlaybackRetirement, PlaybackSnapshot, PlaybackState, SubmitStatus, UnderrunPolicy,
};
pub use scene_spectrum::{SceneSpectrumAnalyzer, SceneSpectrumSnapshot};
#[cfg(feature = "sim")]
pub use sim::SimulatedOutput;

pub use spectrum::{SpectrumAnalyzer, SpectrumSnapshot, SpectrumState, band_edges};

/// Shared PCM sample rate for video decode, browser PCM and Web monitor analysis.
pub const SAMPLE_RATE: u32 = 48_000;
/// Shared PCM layout is stereo, interleaved left then right.
pub const CHANNELS: usize = 2;
/// Largest producer submission, corresponding to ten milliseconds of stereo PCM.
pub const BLOCK_FRAMES: usize = 480;
/// Samples in one largest accepted PCM block.
pub const BLOCK_SAMPLES: usize = BLOCK_FRAMES * CHANNELS;
/// Maximum queued application PCM, in frames (250 milliseconds).
pub const QUEUE_FRAMES: usize = SAMPLE_RATE as usize / 4;
/// PulseAudio property identifying a playback stream owned by this engine.
pub const OWNER_PROPERTY: &str = "wallarium.owner";

/// Invalid PCM, backend, lifecycle and bounded resource errors.
#[derive(Debug, thiserror::Error)]
pub enum AudioError {
    /// Unsupported or malformed stream format, metadata or samples.
    #[error("invalid audio input: {0}")]
    Input(&'static str),
    /// Server or stream failed, including unavailable timing information.
    #[error("audio backend: {0}")]
    Backend(String),
    /// A bounded connection or shutdown operation expired.
    #[error("audio timeout: {0}")]
    Timeout(&'static str),
    /// Filesystem, worker or subprocess operation failed.
    #[error("audio I/O: {0}")]
    Io(#[from] std::io::Error),
    /// No native audio backend exists for this operating system.
    #[error("audio unsupported: {0}")]
    Unsupported(&'static str),
}
