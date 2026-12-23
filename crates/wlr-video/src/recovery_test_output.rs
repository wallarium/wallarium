//! Test-only stand-in for the native stream: the test plays the server.
//!
//! No Pulse, no worker. The test consumes accepted PCM in its own steps;
//! `played` is the first accepted PTS plus everything consumed so far.
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use wlr_audio::{
    AudioError, Playback, PlaybackRetirement, PlaybackSnapshot, PlaybackState, SubmitStatus,
};

/// The stream a `RecoveringPlayback` owns in tests.
#[derive(Debug)]
pub(crate) enum Native {
    Pulse(Playback),
    Test(TestOutput),
}
impl Native {
    pub(crate) fn snapshot(&self) -> PlaybackSnapshot {
        match self {
            Self::Pulse(playback) => playback.snapshot(),
            Self::Test(output) => output.snapshot(),
        }
    }
    pub(crate) fn poll_retire(&mut self) -> Result<Option<PlaybackRetirement>, AudioError> {
        match self {
            Self::Pulse(playback) => playback.poll_retire(),
            Self::Test(_) => Ok(Some(PlaybackRetirement {
                operational_fault: None,
            })),
        }
    }
    pub(crate) fn submit(
        &self,
        samples: &[f32],
        pts: Duration,
    ) -> Result<SubmitStatus, AudioError> {
        match self {
            Self::Pulse(playback) => playback.submit(samples, pts),
            Self::Test(output) => output.submit(samples, pts),
        }
    }
    pub(crate) fn start(&self) {
        match self {
            Self::Pulse(playback) => playback.start(),
            Self::Test(output) => output.state().running = true,
        }
    }
    pub(crate) fn pause(&self) {
        match self {
            Self::Pulse(playback) => playback.pause(),
            Self::Test(output) => output.state().running = false,
        }
    }
    pub(crate) fn set_volume(&self, volume: f32) -> Result<(), AudioError> {
        match self {
            Self::Pulse(playback) => playback.set_volume(volume),
            Self::Test(_) => Ok(()),
        }
    }
    pub(crate) fn set_muted(&self, muted: bool) {
        match self {
            Self::Pulse(playback) => playback.set_muted(muted),
            Self::Test(_) => {}
        }
    }
    pub(crate) fn retire(&mut self) -> Result<PlaybackRetirement, AudioError> {
        match self {
            Self::Pulse(playback) => playback.retire(),
            Self::Test(_) => Ok(PlaybackRetirement {
                operational_fault: None,
            }),
        }
    }
}

#[derive(Debug, Default)]
struct State {
    /// Accepted and not yet consumed, in stereo frames.
    queued: u64,
    capacity: u64,
    consumed: u64,
    /// First accepted PTS and the PTS the next submission must carry, in frames.
    first_frame: Option<u64>,
    next_frame: Option<u64>,
    running: bool,
    underruns: u64,
    /// Ran dry; plays again with the next consumption that finds enough.
    starved: bool,
    reopened: u32,
}

/// A bounded queue the test drains; clones share it.
#[derive(Debug, Clone)]
pub(crate) struct TestOutput(Arc<Mutex<State>>);
impl TestOutput {
    /// A queue that accepts at most `capacity` unconsumed frames.
    pub(crate) fn new(capacity: u64) -> Self {
        Self(Arc::new(Mutex::new(State {
            capacity,
            ..State::default()
        })))
    }
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.0.lock().expect("test output lock poisoned")
    }
    fn submit(&self, samples: &[f32], pts: Duration) -> Result<SubmitStatus, AudioError> {
        let mut state = self.state();
        let at = frames_at(pts);
        if state.next_frame.is_some_and(|next| next != at) {
            return Err(AudioError::Input("discontinuous test output PTS"));
        }
        let frames = samples.len() as u64 / 2;
        if state.queued + frames > state.capacity {
            return Ok(SubmitStatus::Full);
        }
        state.queued += frames;
        state.first_frame.get_or_insert(at);
        state.next_frame = Some(at + frames);
        Ok(SubmitStatus::Accepted)
    }
    fn snapshot(&self) -> PlaybackSnapshot {
        let state = self.state();
        PlaybackSnapshot {
            state: if state.running && state.starved {
                PlaybackState::Underrun
            } else if state.running {
                PlaybackState::Playing
            } else {
                PlaybackState::Ready
            },
            played: state.first_frame.map(|first| {
                let frames = first + state.consumed;
                Duration::new(
                    frames / 48_000,
                    ((frames % 48_000) * 1_000_000_000 / 48_000) as u32,
                )
            }),
            queued_frames: state.queued as usize,
            underruns: state.underruns,
            ..PlaybackSnapshot::default()
        }
    }
    /// A new stream on the same server, as after a recovery.
    pub(crate) fn reopen(&self) {
        let mut state = self.state();
        *state = State {
            capacity: state.capacity,
            reopened: state.reopened + 1,
            ..State::default()
        };
    }
    /// Streams opened so far.
    pub(crate) fn opened(&self) -> u32 {
        self.state().reopened + 1
    }
    /// Frames accepted and not yet consumed.
    pub(crate) fn queued(&self) -> u64 {
        self.state().queued
    }
    pub(crate) fn capacity(&self) -> u64 {
        self.state().capacity
    }
    pub(crate) fn running(&self) -> bool {
        self.state().running
    }
    /// The server plays `frames`; false (and an underrun) when fewer were queued.
    pub(crate) fn consume(&self, frames: u64) -> bool {
        let mut state = self.state();
        if state.queued < frames {
            state.underruns += 1;
            state.starved = true;
            return false;
        }
        state.starved = false;
        state.queued -= frames;
        state.consumed += frames;
        true
    }
}
/// Nearest 48 kHz frame of a session PTS (sessions truncate frames to nanoseconds).
fn frames_at(pts: Duration) -> u64 {
    u64::try_from((pts.as_nanos() * 48_000 + 500_000_000) / 1_000_000_000)
        .expect("test PTS fits in frames")
}
