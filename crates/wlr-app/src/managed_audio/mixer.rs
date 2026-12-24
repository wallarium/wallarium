//! Script-controlled scene sound layers, mixed on the output actor at submit time.
//!
//! Each layer is one voice. Its PCM is decoded off this thread (see `feeder`) and
//! arrives on a bounded per-voice channel; the voice consumes it only while it
//! plays, so a stopped or paused layer keeps its position or its pre-rolled start.
//! The mixer runs inside the actor's `pump`, at most `MAX_OUTPUT_LEAD` ahead of what
//! the server has taken, so a script command is heard within that lead and the
//! latency of the device. The media
//! timeline (output frames, cut receipts, clock) is the reserve's and never waits
//! for a voice: a starving voice is silent, the stream is not (decision `audio/mixing-in-output-actor`).
//!
//! The hot path does not allocate: the output buffer belongs to the caller,
//! exhausted PCM buffers go back to the feeder thread, and channels are bounded.
use std::sync::mpsc::{Receiver, SyncSender, TryRecvError};

/// Gain ramp of every start, stop, pause and volume change: 8 ms at 48 kHz.
pub(crate) const RAMP_FRAMES: u32 = 384;
/// Upper bound of the layer's linear gain in the mixer's sample format.
pub(crate) const MAX_VOLUME: f32 = wlr_script::MAX_SOUND_VOLUME as f32;
/// Same bound as authored scene audio streams.
pub(crate) const MAX_LAYERS: usize = 8;

/// Identity of one sound layer, stable for the scene's lifetime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct LayerId(pub u64);

/// A script intent for one layer. Unknown layers are ignored and counted.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum LayerCommand {
    Play(LayerId),
    Stop(LayerId),
    Pause(LayerId),
    SetVolume(LayerId, f32),
}

/// Decoded PCM of one voice generation; a generation starts at a track start.
#[derive(Debug)]
pub(crate) enum Chunk {
    /// Interleaved 48 kHz stereo, finite.
    Pcm { generation: u32, samples: Vec<f32> },
    /// Authored pause between random tracks; the layer keeps playing.
    Silence { generation: u32, frames: u32 },
    /// The playlist ended (`single`); the layer stops and rewinds.
    End { generation: u32 },
}

impl Chunk {
    fn generation(&self) -> u32 {
        match self {
            Self::Pcm { generation, .. }
            | Self::Silence { generation, .. }
            | Self::End { generation } => *generation,
        }
    }
}

/// Request to the feeder: reposition `voice` at its playlist start as
/// `generation`, then drop the first `skip` frames (a resumed position).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Rewind {
    pub voice: usize,
    pub generation: u32,
    pub skip: u64,
}

/// Actor side of one voice, created by the feeder that owns its decoders.
#[derive(Debug)]
pub(crate) struct VoiceLink {
    pub id: LayerId,
    pub volume: f32,
    pub autoplay: bool,
    pub chunks: Receiver<Chunk>,
}

/// Everything the actor needs to mix one source's layers.
#[derive(Debug)]
pub(crate) struct LayerSetup {
    pub voices: Vec<VoiceLink>,
    pub rewinds: SyncSender<Rewind>,
    pub recycle: SyncSender<Vec<f32>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// Not consuming; the channel holds the playlist start of `generation`.
    Idle,
    Playing,
    /// Fading out, then keeps its position.
    Pausing,
    Paused,
    /// Fading out, then rewinds; `restart` plays again from the start.
    Stopping {
        restart: bool,
    },
}

#[derive(Debug)]
struct Voice {
    id: LayerId,
    volume: f32,
    state: State,
    generation: u32,
    head: Option<Chunk>,
    /// Frames of `head` already consumed.
    offset: usize,
    chunks: Receiver<Chunk>,
    gain: f32,
    step: f32,
    ramp: u32,
    target: f32,
    rewind_pending: bool,
    /// Data has arrived in this play; a later empty channel is starvation.
    flowing: bool,
    /// Last script state applied (decision `audio/scene-sound-control-trait`): commands are its differences.
    applied: wlr_script::SoundState,
    /// `SoundState::starts` of the play in progress, reported with its end.
    play_starts: u32,
    /// `play_starts` of the latest natural end.
    last_end: Option<u32>,
    /// Frames of the current generation consumed, from its playlist start.
    position: u64,
}

/// What a voice did when its producer was replaced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Carried {
    Idle,
    Playing,
    Paused,
}

/// One layer carried into a restarted producer of the same source
/// (decision `audio/stall-degradation-wallclock`): its script state, its natural end
/// and its playlist position, so an ended single stays silent and the others resume.
#[derive(Debug, Clone, Copy)]
pub(crate) struct LayerCarry {
    id: LayerId,
    state: Carried,
    position: u64,
    volume: f32,
    applied: wlr_script::SoundState,
    play_starts: u32,
    last_end: Option<u32>,
}

impl LayerCarry {
    /// The source resumes `frames` of media away from where it was mixed to
    /// (behind it when negative): a playing layer moves along, to the
    /// picture's position.
    pub(crate) fn seek(&mut self, frames: i64) {
        if self.state == Carried::Playing {
            self.position = self.position.saturating_add_signed(frames);
        }
    }
}

impl Voice {
    fn playing(&self) -> bool {
        matches!(
            self.state,
            State::Playing | State::Stopping { restart: true }
        )
    }
    fn consuming(&self) -> bool {
        matches!(
            self.state,
            State::Playing | State::Pausing | State::Stopping { .. }
        )
    }
    fn fade_to(&mut self, target: f32) {
        self.target = target;
        if self.gain == target {
            self.ramp = 0;
            self.step = 0.;
        } else {
            self.ramp = RAMP_FRAMES;
            self.step = (target - self.gain) / RAMP_FRAMES as f32;
        }
    }
    /// Advance the ramp by `frames` and return the gain at the next frame.
    fn advance_ramp(&mut self, frames: u32) {
        if self.ramp == 0 {
            return;
        }
        if frames >= self.ramp {
            self.ramp = 0;
            self.gain = self.target;
            self.step = 0.;
        } else {
            self.ramp -= frames;
            self.gain += self.step * frames as f32;
        }
    }
}

/// Counters for diagnostics; they never affect the output.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MixStats {
    /// Frames a playing voice had no decoded data for (silence instead).
    pub starved_frames: u64,
    /// Output samples clamped to [-1, 1].
    pub clipped_samples: u64,
    /// Commands naming no layer of this source, or with a nonfinite volume.
    pub ignored_commands: u64,
}

/// N voices over one output stream.
#[derive(Debug)]
pub(crate) struct Mixer {
    voices: Vec<Voice>,
    rewinds: SyncSender<Rewind>,
    recycle: SyncSender<Vec<f32>>,
    stats: MixStats,
    /// `is_playing` of some voice changed since the last `take_dirty`.
    dirty: bool,
}

impl Mixer {
    pub(crate) fn new(setup: LayerSetup) -> Self {
        let voices = setup
            .voices
            .into_iter()
            .map(|link| {
                let volume = sanitize(link.volume).unwrap_or(0.);
                let (state, gain) = if link.autoplay {
                    // Autoplay starts at full gain, exactly as the mixed path did.
                    (State::Playing, volume)
                } else {
                    (State::Idle, 0.)
                };
                Voice {
                    id: link.id,
                    volume,
                    state,
                    generation: 0,
                    head: None,
                    offset: 0,
                    chunks: link.chunks,
                    gain,
                    step: 0.,
                    ramp: 0,
                    target: gain,
                    rewind_pending: false,
                    flowing: false,
                    applied: wlr_script::SoundState::authored(f64::from(volume), !link.autoplay),
                    play_starts: 0,
                    last_end: None,
                    position: 0,
                }
            })
            .collect();
        Self {
            voices,
            rewinds: setup.rewinds,
            recycle: setup.recycle,
            stats: MixStats::default(),
            dirty: true,
        }
    }

    #[cfg(test)]
    pub(crate) fn stats(&self) -> MixStats {
        self.stats
    }

    /// Current `is_playing` of every layer, in setup order.
    #[cfg(test)]
    pub(crate) fn states(&self) -> impl Iterator<Item = (LayerId, bool)> + '_ {
        self.voices.iter().map(|voice| (voice.id, voice.playing()))
    }

    /// Latest natural end of every layer that ended: `(id, starts)` of the
    /// play that ended (`SceneSoundControl::take_ended`).
    pub(crate) fn last_ends(&self) -> impl Iterator<Item = (LayerId, u32)> + '_ {
        self.voices
            .iter()
            .filter_map(|voice| Some((voice.id, voice.last_end?)))
    }

    /// Every layer as a restarted producer of this source resumes it. A
    /// fade in progress is taken as finished; a restart pending plays from the start.
    pub(crate) fn carry(&self) -> impl Iterator<Item = LayerCarry> + '_ {
        self.voices.iter().map(|voice| {
            let (state, position) = match voice.state {
                State::Playing => (Carried::Playing, voice.position),
                State::Pausing | State::Paused => (Carried::Paused, voice.position),
                State::Stopping { restart: true } => (Carried::Playing, 0),
                State::Idle | State::Stopping { restart: false } => (Carried::Idle, 0),
            };
            LayerCarry {
                id: voice.id,
                state,
                position,
                volume: voice.volume,
                applied: voice.applied,
                play_starts: voice.play_starts,
                last_end: voice.last_end,
            }
        })
    }

    /// Resume a layer of the replaced producer instead of its authored start:
    /// an ended or stopped layer stays idle, a playing one fades in at its
    /// position (the feeder skips to it), a paused one keeps it. With
    /// `seek_later` a playing layer waits for `seek_playing` to reposition.
    pub(crate) fn resume(&mut self, carried: &LayerCarry, seek_later: bool) {
        let Some(voice) = self.voices.iter_mut().find(|voice| voice.id == carried.id) else {
            return;
        };
        voice.volume = carried.volume;
        voice.applied = carried.applied;
        voice.play_starts = carried.play_starts;
        voice.last_end = carried.last_end;
        voice.gain = 0.;
        voice.ramp = 0;
        voice.step = 0.;
        voice.target = 0.;
        voice.flowing = false;
        voice.state = match carried.state {
            Carried::Idle => State::Idle,
            Carried::Paused => State::Paused,
            Carried::Playing => {
                voice.fade_to(voice.volume);
                State::Playing
            }
        };
        voice.position = carried.position;
        let seek = match carried.state {
            Carried::Idle => false,
            Carried::Paused => carried.position > 0,
            Carried::Playing => carried.position > 0 && !seek_later,
        };
        if seek {
            Self::reposition(voice, &self.recycle);
        }
        self.dirty = true;
        self.send_rewinds();
    }

    /// The source resumes `frames` of media away from where it was mixed to:
    /// every playing layer moves along and is repositioned there.
    pub(crate) fn seek_playing(&mut self, frames: i64) {
        for voice in &mut self.voices {
            if voice.state != State::Playing {
                continue;
            }
            voice.position = voice.position.saturating_add_signed(frames);
            if voice.position > 0 {
                Self::reposition(voice, &self.recycle);
            }
        }
        self.send_rewinds();
    }

    /// A new generation from the playlist start, `position` frames in.
    fn reposition(voice: &mut Voice, recycle: &SyncSender<Vec<f32>>) {
        if let Some(Chunk::Pcm { samples, .. }) = voice.head.take() {
            let _ = recycle.try_send(samples);
        }
        voice.offset = 0;
        voice.generation = voice.generation.wrapping_add(1);
        voice.rewind_pending = true;
        voice.flowing = false;
    }

    /// Apply a cumulative script state: the commands from the last applied
    /// state to `next` (`wlr_content::sound_commands`), in order.
    pub(crate) fn apply_state(&mut self, id: LayerId, next: &wlr_script::SoundState) {
        let Some(index) = self.voices.iter().position(|voice| voice.id == id) else {
            self.stats.ignored_commands += 1;
            return;
        };
        let previous = self.voices[index].applied;
        for command in wlr_content::sound_commands(&previous, next) {
            self.command(match command {
                wlr_content::SoundCommand::Play => LayerCommand::Play(id),
                wlr_content::SoundCommand::Pause => LayerCommand::Pause(id),
                wlr_content::SoundCommand::Stop => LayerCommand::Stop(id),
                wlr_content::SoundCommand::SetVolume(volume) => LayerCommand::SetVolume(id, volume),
            });
        }
        let voice = &mut self.voices[index];
        if next.starts != previous.starts {
            voice.play_starts = next.starts;
        }
        voice.applied = *next;
    }

    /// `is_playing` of some layer changed since the previous call.
    #[cfg(test)]
    pub(crate) fn take_dirty(&mut self) -> bool {
        std::mem::take(&mut self.dirty)
    }

    /// Apply one script intent. Play on a playing layer and Stop on a stopped
    /// one are no-ops; Stop rewinds, Pause keeps the position (decision `audio/isoundlayer-command-rules`).
    pub(crate) fn command(&mut self, command: LayerCommand) {
        let id = match command {
            LayerCommand::Play(id)
            | LayerCommand::Stop(id)
            | LayerCommand::Pause(id)
            | LayerCommand::SetVolume(id, _) => id,
        };
        let Some(index) = self.voices.iter().position(|voice| voice.id == id) else {
            self.stats.ignored_commands += 1;
            return;
        };
        let before = self.voices[index].playing();
        match command {
            LayerCommand::Play(_) => self.play(index),
            LayerCommand::Stop(_) => self.stop(index),
            LayerCommand::Pause(_) => self.pause(index),
            LayerCommand::SetVolume(_, volume) => match sanitize(volume) {
                Some(volume) => {
                    let voice = &mut self.voices[index];
                    voice.volume = volume;
                    if voice.state == State::Playing {
                        voice.fade_to(volume);
                    }
                }
                None => self.stats.ignored_commands += 1,
            },
        }
        self.dirty |= before != self.voices[index].playing();
    }

    fn play(&mut self, index: usize) {
        let voice = &mut self.voices[index];
        match voice.state {
            State::Playing | State::Stopping { restart: true } => {}
            State::Stopping { restart: false } => voice.state = State::Stopping { restart: true },
            State::Idle => {
                voice.state = State::Playing;
                voice.flowing = false;
                voice.gain = 0.;
                voice.fade_to(voice.volume);
            }
            State::Pausing | State::Paused => {
                voice.state = State::Playing;
                voice.fade_to(voice.volume);
            }
        }
    }

    fn stop(&mut self, index: usize) {
        let voice = &mut self.voices[index];
        match voice.state {
            State::Idle | State::Stopping { restart: false } => {}
            State::Stopping { restart: true } => voice.state = State::Stopping { restart: false },
            State::Playing | State::Pausing => {
                voice.state = State::Stopping { restart: false };
                voice.fade_to(0.);
            }
            // Nothing is audible: rewind at once.
            State::Paused => self.rewind(index, false),
        }
    }

    fn pause(&mut self, index: usize) {
        let voice = &mut self.voices[index];
        match voice.state {
            State::Playing => {
                voice.state = State::Pausing;
                voice.fade_to(0.);
            }
            State::Stopping { restart: true } => voice.state = State::Stopping { restart: false },
            State::Idle | State::Pausing | State::Paused | State::Stopping { restart: false } => {}
        }
    }

    /// Drop the current generation and ask the feeder for the playlist start.
    fn rewind(&mut self, index: usize, restart: bool) {
        let voice = &mut self.voices[index];
        if let Some(Chunk::Pcm { samples, .. }) = voice.head.take() {
            let _ = self.recycle.try_send(samples);
        }
        voice.offset = 0;
        voice.generation = voice.generation.wrapping_add(1);
        voice.rewind_pending = true;
        voice.position = 0;
        voice.flowing = false;
        voice.gain = 0.;
        voice.ramp = 0;
        voice.step = 0.;
        if restart {
            voice.state = State::Playing;
            voice.fade_to(voice.volume);
        } else {
            voice.state = State::Idle;
            voice.target = 0.;
        }
        self.dirty = true;
        self.send_rewinds();
    }

    fn send_rewinds(&mut self) {
        for (index, voice) in self.voices.iter_mut().enumerate() {
            if voice.rewind_pending
                && self
                    .rewinds
                    .try_send(Rewind {
                        voice: index,
                        generation: voice.generation,
                        // Constant until delivered: no frame of the new generation is consumed before.
                        skip: voice.position,
                    })
                    .is_ok()
            {
                voice.rewind_pending = false;
            }
        }
    }

    /// Per actor tick: deliver pending rewinds and release stale chunks so a
    /// rewound voice's channel has room for its new start.
    pub(crate) fn service(&mut self) {
        self.send_rewinds();
        for index in 0..self.voices.len() {
            if self.voices[index].head.is_none() {
                self.pull(index);
            }
        }
    }

    /// Make `head` a chunk of the current generation, if one has arrived.
    fn pull(&mut self, index: usize) -> bool {
        let voice = &mut self.voices[index];
        loop {
            match voice.chunks.try_recv() {
                Ok(chunk) if chunk.generation() == voice.generation => {
                    voice.head = Some(chunk);
                    voice.offset = 0;
                    return true;
                }
                Ok(Chunk::Pcm { samples, .. }) => {
                    let _ = self.recycle.try_send(samples);
                }
                Ok(_) => {}
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => return false,
            }
        }
    }

    /// Add every consuming voice to `out` (interleaved stereo, already holding
    /// the timeline's PCM) at `master` gain, then clamp to [-1, 1].
    pub(crate) fn render(&mut self, out: &mut [f32], master: f32) {
        let frames = out.len() / 2;
        for index in 0..self.voices.len() {
            self.render_voice(index, out, frames, master);
        }
        for sample in out.iter_mut() {
            if !(-1.0..=1.0).contains(sample) {
                *sample = sample.clamp(-1., 1.);
                self.stats.clipped_samples += 1;
            }
        }
    }

    fn render_voice(&mut self, index: usize, out: &mut [f32], frames: usize, master: f32) {
        let mut at = 0;
        while at < frames && self.voices[index].consuming() {
            if self.voices[index].head.is_none() && !self.pull(index) {
                // No decoded data: silence for the rest of this block; the ramp
                // still runs on output time so stop/pause complete on schedule.
                let voice = &mut self.voices[index];
                let rest = (frames - at) as u32;
                if voice.flowing {
                    self.stats.starved_frames += u64::from(rest);
                }
                // A play waiting for its first data keeps its whole fade-in.
                if voice.flowing || voice.state != State::Playing {
                    voice.advance_ramp(rest);
                }
                self.settle(index);
                return;
            }
            let voice = &mut self.voices[index];
            voice.flowing = true;
            let ramp_span = if voice.ramp == 0 {
                usize::MAX
            } else {
                voice.ramp as usize
            };
            let span;
            let mut ended = false;
            match voice.head.as_ref().expect("pulled head") {
                Chunk::Pcm { samples, .. } => {
                    let available = samples.len() / 2 - voice.offset;
                    span = available.min(frames - at).min(ramp_span);
                    let source = &samples[voice.offset * 2..(voice.offset + span) * 2];
                    let target = &mut out[at * 2..(at + span) * 2];
                    if voice.ramp == 0 {
                        let gain = voice.gain * master;
                        if gain != 0. {
                            for (out, sample) in target.iter_mut().zip(source) {
                                *out += sample * gain;
                            }
                        }
                    } else {
                        // Gain from the frame index, exactly the target on the
                        // ramp's last frame: no drift from repeated addition.
                        let frames = target.as_chunks_mut::<2>().0.iter_mut();
                        for (index, (out, sample)) in
                            frames.zip(source.as_chunks::<2>().0).enumerate()
                        {
                            let gain = if index + 1 == voice.ramp as usize {
                                voice.target
                            } else {
                                voice.gain + voice.step * (index + 1) as f32
                            };
                            out[0] += sample[0] * gain * master;
                            out[1] += sample[1] * gain * master;
                        }
                    }
                    voice.offset += span;
                    voice.position += span as u64;
                    if voice.offset * 2 == samples.len()
                        && let Some(Chunk::Pcm { samples, .. }) = voice.head.take()
                    {
                        let _ = self.recycle.try_send(samples);
                    }
                }
                Chunk::Silence { frames: gap, .. } => {
                    let available = *gap as usize - voice.offset;
                    span = available.min(frames - at).min(ramp_span);
                    voice.offset += span;
                    voice.position += span as u64;
                    if voice.offset == *gap as usize {
                        voice.head = None;
                    }
                }
                Chunk::End { .. } => {
                    span = 0;
                    ended = true;
                }
            }
            let voice = &mut self.voices[index];
            voice.advance_ramp(span as u32);
            at += span;
            if ended {
                // The playlist ended: not playing, rewound for a later play.
                // A pending Stop/restart completes here instead of after its fade.
                let voice = &mut self.voices[index];
                let restart = match voice.state {
                    State::Stopping { restart } => restart,
                    _ => {
                        voice.last_end = Some(voice.play_starts);
                        false
                    }
                };
                self.rewind(index, restart);
                if restart {
                    continue;
                }
                return;
            }
            self.settle(index);
        }
    }

    /// Finish a completed fade-out.
    fn settle(&mut self, index: usize) {
        let voice = &mut self.voices[index];
        if voice.ramp != 0 {
            return;
        }
        match voice.state {
            State::Pausing => voice.state = State::Paused,
            State::Stopping { restart } => self.rewind(index, restart),
            State::Idle | State::Playing | State::Paused => {}
        }
    }
}

/// Finite volumes are clamped to the authored range; NaN is rejected.
fn sanitize(volume: f32) -> Option<f32> {
    if volume.is_nan() {
        return None;
    }
    Some(volume.clamp(0., MAX_VOLUME))
}

#[cfg(test)]
#[path = "../../tests/managed_audio/mixer.rs"]
mod tests;
