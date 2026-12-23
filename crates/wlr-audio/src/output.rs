//! One native output stream per sound owner (a scene or a Shared group).
//!
//! The boundary is the stream owner: a bounded PCM queue plus the worker that
//! alone drives the native stream (decision `groups/sound-boundary-by-stream-owner`). Mixing,
//! voices, per-layer gain and the hosted media clock live above it. Dispatch is
//! a static match: no trait object and no allocation per submitted block.
// Without a native backend or the simulation the enum has no variant and every
// method body is an empty match: its arguments are never read.
#![cfg_attr(
    not(any(target_os = "linux", feature = "sim")),
    allow(
        unused_variables,
        reason = "uninhabited output: methods are unreachable"
    )
)]
#[cfg(feature = "sim")]
use crate::SimulatedOutput;
use crate::{
    AudioError, BufferRequest, PlaybackFinishReport, PlaybackRetirement, PlaybackSnapshot,
    SubmitStatus, UnderrunPolicy,
};
#[cfg(target_os = "linux")]
use crate::{Playback, PlaybackOptions};
use std::time::Duration;

/// A native output stream, or its deterministic simulation in tests.
#[derive(Debug)]
pub enum AudioOutput {
    /// PulseAudio-compatible server, including PipeWire.
    #[cfg(target_os = "linux")]
    Pulse(Playback),
    /// Injected-time model with the same underrun and drain contract.
    #[cfg(feature = "sim")]
    Simulated(SimulatedOutput),
}

impl AudioOutput {
    /// Whether [`AudioOutput::open`] has a native backend on this OS
    /// (PulseAudio on Linux); elsewhere it is always `Unsupported`.
    #[must_use]
    pub const fn native_backend_available() -> bool {
        cfg!(target_os = "linux")
    }

    /// Open a corked stream for one leased playback group.
    ///
    /// `underrun` chooses how the running stream reacts when the server runs out
    /// of submitted PCM; it is fixed for the stream's lifetime.
    ///
    /// # Errors
    /// Invalid options, group token or buffer request; worker creation failure;
    /// [`AudioError::Unsupported`] where no native backend exists.
    #[cfg(target_os = "linux")]
    pub fn open(
        options: PlaybackOptions,
        group: String,
        buffer: BufferRequest,
        underrun: UnderrunPolicy,
    ) -> Result<Self, AudioError> {
        Playback::open(options, Some(group), buffer, underrun).map(Self::Pulse)
    }
    /// No native output backend on this OS.
    ///
    /// # Errors
    /// Invalid buffer request, otherwise always [`AudioError::Unsupported`].
    #[cfg(not(target_os = "linux"))]
    pub fn open(
        options: crate::PlaybackOptions,
        group: String,
        buffer: BufferRequest,
        underrun: UnderrunPolicy,
    ) -> Result<Self, AudioError> {
        let _ = (options, group, underrun);
        buffer.validate()?;
        Err(AudioError::Unsupported(
            "audio output has no native backend on this OS",
        ))
    }
    /// Attach a simulated stream; the caller keeps a clone to drive its time.
    ///
    /// # Errors
    /// Invalid buffer request.
    #[cfg(feature = "sim")]
    pub fn open_simulated(
        output: &SimulatedOutput,
        buffer: BufferRequest,
        underrun: UnderrunPolicy,
    ) -> Result<Self, AudioError> {
        buffer.validate()?;
        output.set_underrun_policy(underrun);
        Ok(Self::Simulated(output.clone()))
    }
    /// Copy one timestamped stereo block into the bounded queue (write PCM).
    ///
    /// # Errors
    /// See [`Playback::submit`](crate::Playback::submit).
    pub fn submit(&self, samples: &[f32], pts: Duration) -> Result<SubmitStatus, AudioError> {
        match *self {
            #[cfg(target_os = "linux")]
            Self::Pulse(ref playback) => playback.submit(samples, pts),
            #[cfg(feature = "sim")]
            Self::Simulated(ref output) => output.submit(samples, pts),
        }
    }
    /// Start consumption once prefilled (uncork).
    pub fn start(&self) {
        match *self {
            #[cfg(target_os = "linux")]
            Self::Pulse(ref playback) => playback.start(),
            #[cfg(feature = "sim")]
            Self::Simulated(ref output) => output.start(),
        }
    }
    /// Cork or uncork without closing the stream or rebasing its timeline.
    ///
    /// # Errors
    /// See [`Playback::set_policy_paused`](crate::Playback::set_policy_paused).
    pub fn set_policy_paused(&self, paused: bool) -> Result<(), AudioError> {
        match *self {
            #[cfg(target_os = "linux")]
            Self::Pulse(ref playback) => playback.set_policy_paused(paused),
            #[cfg(feature = "sim")]
            Self::Simulated(ref output) => output.set_policy_paused(paused),
        }
    }
    /// Master gain on this stream's samples in `0..=1`; never the server volume.
    ///
    /// # Errors
    /// Rejects non-finite gain or values outside `0..=1`.
    pub fn set_volume(&self, volume: f32) -> Result<(), AudioError> {
        match *self {
            #[cfg(target_os = "linux")]
            Self::Pulse(ref playback) => playback.set_volume(volume),
            #[cfg(feature = "sim")]
            Self::Simulated(ref output) => output.set_volume(volume),
        }
    }
    /// Mute this stream's samples; consumption time continues.
    pub fn set_muted(&self, muted: bool) {
        match *self {
            #[cfg(target_os = "linux")]
            Self::Pulse(ref playback) => playback.set_muted(muted),
            #[cfg(feature = "sim")]
            Self::Simulated(ref output) => output.set_muted(muted),
        }
    }
    /// Latest timing (`played`, `timing_at`), state and underrun counters.
    pub fn snapshot(&self) -> PlaybackSnapshot {
        match *self {
            #[cfg(target_os = "linux")]
            Self::Pulse(ref playback) => playback.snapshot(),
            #[cfg(feature = "sim")]
            Self::Simulated(ref output) => output.snapshot(),
        }
    }
    /// Seal the final accepted frame and drain it.
    ///
    /// # Errors
    /// See [`Playback::begin_finish`](crate::Playback::begin_finish).
    pub fn begin_finish(&mut self) -> Result<(), AudioError> {
        match *self {
            #[cfg(target_os = "linux")]
            Self::Pulse(ref mut playback) => playback.begin_finish(),
            #[cfg(feature = "sim")]
            Self::Simulated(ref mut output) => output.begin_finish(),
        }
    }
    /// Observe the drain without blocking; `Some` once drained and released.
    ///
    /// # Errors
    /// See [`Playback::poll_finish`](crate::Playback::poll_finish).
    pub fn poll_finish(&mut self) -> Result<Option<PlaybackFinishReport>, AudioError> {
        match *self {
            #[cfg(target_os = "linux")]
            Self::Pulse(ref mut playback) => playback.poll_finish(),
            #[cfg(feature = "sim")]
            Self::Simulated(ref mut output) => output.poll_finish(),
        }
    }
    /// Whether the native stream is still owned, including one not yet released.
    pub fn retirement_pending(&self) -> bool {
        match *self {
            #[cfg(target_os = "linux")]
            Self::Pulse(ref playback) => playback.retirement_pending(),
            #[cfg(feature = "sim")]
            Self::Simulated(ref output) => output.retirement_pending(),
        }
    }
    /// Close without blocking; `None` retains ownership until the stream is released.
    ///
    /// # Errors
    /// See [`Playback::poll_retire`](crate::Playback::poll_retire).
    pub fn poll_retire(&mut self) -> Result<Option<PlaybackRetirement>, AudioError> {
        match *self {
            #[cfg(target_os = "linux")]
            Self::Pulse(ref mut playback) => playback.poll_retire(),
            #[cfg(feature = "sim")]
            Self::Simulated(ref mut output) => output.poll_retire(),
        }
    }
}
