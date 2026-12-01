//! Decode side of the layer mixer: one playlist per sound layer, run on the
//! producer worker thread, never on the output actor.
//!
//! A voice's PCM is the concatenation of its tracks in playlist order, so a
//! loop crosses a track boundary without a gap. `random` inserts a silence
//! chunk of `min_time..=max_time` between tracks (decision `audio/scene-playlists`). The feeder
//! keeps each voice's bounded channel full whether or not the voice plays:
//! a stopped layer is pre-rolled at its start, so `play()` is heard at once.
//!
//! The track that plays next is started ahead as a standby decoder from its
//! first frame: the lead before the end of the current track (loop and
//! single; for the whole track when its length is unknown or short), or when a
//! random pause begins. A track boundary then swaps owners instead of waiting
//! for a cold FFmpeg start, which the ~240 ms voice lookahead cannot hide.
//! Once a track's length is measured (its first pass to EOF), the boundary
//! comes right after its last block, not on its EOF, which waits for FFmpeg to
//! exit; the replaced instance drains to its EOF without blocking (decision `audio/loop-boundary-last-block-swap`).
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};

use anyhow::{Result, ensure};

use super::mixer::{Chunk, LayerId, LayerSetup, MAX_LAYERS, MAX_VOLUME, Rewind, VoiceLink};

/// Chunks per voice channel: decoder blocks are at most 480 frames, so the
/// lookahead of one voice is at most ~240 ms; a random gap is one chunk.
pub(crate) const VOICE_CHUNKS: usize = 24;
/// Longest silence chunk of a random gap (100 ms).
const GAP_CHUNK: u64 = 4_800;
const RATE: f64 = 48_000.;

/// Decoded source of one track. Implemented by the FFmpeg decoder and by
/// synthetic tracks in tests.
pub(crate) trait Track: Send {
    fn poll(&mut self) -> Result<TrackPoll>;
    /// Reposition at the first frame.
    fn restart(&mut self) -> Result<()>;
    /// A second, independent instance of the same track at its first frame.
    fn respawn(&self) -> Result<Self>
    where
        Self: Sized;
    /// Nonblocking cleanup; `Ok(true)` once every owned worker is joined.
    fn poll_stop(&mut self) -> Result<bool>;
    /// Container length in output frames: when to start the standby, never
    /// where the track ends.
    fn length_hint(&self) -> Option<u64> {
        None
    }
}

#[derive(Debug)]
pub(crate) enum TrackPoll {
    Block(Vec<f32>),
    Pending,
    Eof,
}

impl Track for wlr_video::AudioDecoder {
    fn poll(&mut self) -> Result<TrackPoll> {
        Ok(match self.poll_block()? {
            wlr_video::AudioPoll::Block(block) => TrackPoll::Block(block.samples),
            wlr_video::AudioPoll::Pending => TrackPoll::Pending,
            wlr_video::AudioPoll::Eof => TrackPoll::Eof,
        })
    }
    fn restart(&mut self) -> Result<()> {
        Ok(wlr_video::AudioDecoder::restart(self)?)
    }
    fn respawn(&self) -> Result<Self> {
        Ok(wlr_video::AudioDecoder::respawn(self)?)
    }
    fn poll_stop(&mut self) -> Result<bool> {
        Ok(wlr_video::AudioDecoder::poll_stop(self)?)
    }
    fn length_hint(&self) -> Option<u64> {
        self.length_hint_frames()
    }
}

/// Replaced instances drained at once; past it a boundary waits for the EOF.
const MAX_DRAINING: usize = 2;

/// Playlist policy of a layer (`wlr_content::SoundPlaybackMode` plus delays).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Mode {
    /// Tracks in authored order, around forever.
    Loop,
    /// Tracks in authored order once, then the layer ends.
    Single,
    /// A random track (never the previous one when there are two or more),
    /// then a random pause in `[min, max]` seconds, forever.
    Random { min: f32, max: f32 },
}

/// One layer as the mixer plays it; the thin adapter from the scene model.
#[derive(Debug)]
pub(crate) struct LayerSpec<T> {
    pub id: LayerId,
    pub tracks: Vec<T>,
    pub mode: Mode,
    pub volume: f32,
    pub start_silent: bool,
}

impl<T> LayerSpec<T> {
    /// Adapter from `wlr_content::SoundLayer` (decision `audio/sound-layer-model`); `tracks` are its
    /// opened tracks in the same authored order.
    pub(crate) fn from_layer(layer: &wlr_content::SoundLayer, tracks: Vec<T>) -> Self {
        let mode = match layer.mode {
            wlr_content::SoundPlaybackMode::Loop => Mode::Loop,
            wlr_content::SoundPlaybackMode::Single => Mode::Single,
            wlr_content::SoundPlaybackMode::Random => Mode::Random {
                min: layer.min_time,
                max: layer.max_time,
            },
        };
        Self {
            id: LayerId(layer.id),
            tracks,
            mode,
            volume: layer.volume,
            start_silent: layer.start_silent,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Position {
    Decoding,
    Gap { remaining: u64 },
    Ended,
}

struct Feed<T> {
    tracks: Vec<T>,
    mode: Mode,
    generation: u32,
    track: usize,
    position: Position,
    restart: bool,
    rng: u64,
    /// Frames still to drop from the playlist start: a resumed position.
    skip: u64,
    chunks: SyncSender<Chunk>,
    pending: Option<Chunk>,
    open: bool,
    /// The next track to play (index, instance at its first frame).
    standby: Option<(usize, T)>,
    /// Replaced or stale instances until their workers are joined.
    retiring: Vec<T>,
    /// Frames the current track delivered since its first frame.
    decoded: u64,
    /// Measured length of each track: frames of its first pass to EOF.
    lengths: Vec<Option<u64>>,
    /// The track's instance ended on its last block, before its EOF.
    unfinished: Vec<bool>,
    /// Instances replaced before their EOF, polled to it without blocking.
    draining: Vec<T>,
    /// How long before the end of a track the next one's standby starts.
    lead: u64,
    /// Position in the current track of every standby start (test record).
    #[cfg(test)]
    started_at: Vec<u64>,
}

impl<T: Track> Feed<T> {
    fn random_below(&mut self, bound: u64) -> u64 {
        // xorshift64*: deterministic per layer, independent of host state.
        self.rng ^= self.rng >> 12;
        self.rng ^= self.rng << 25;
        self.rng ^= self.rng >> 27;
        self.rng.wrapping_mul(0x2545_f491_4f6c_dd1d) % bound.max(1)
    }

    fn first_track(&mut self) -> usize {
        match self.mode {
            Mode::Random { .. } => self.random_below(self.tracks.len() as u64) as usize,
            Mode::Loop | Mode::Single => 0,
        }
    }

    fn rewind(&mut self, generation: u32, skip: u64) {
        self.pending = None;
        self.generation = generation;
        self.skip = skip;
        self.track = self.first_track();
        self.position = Position::Decoding;
        self.restart = true;
        self.shorten_skip();
    }

    /// A resumed position is reached by decoding from the playlist start, but
    /// a loop's position grows through every cycle it played: decoding all of
    /// them again keeps the layer silent for as long. At the start of a cycle
    /// whose every track length is measured, only the last cycle's part is
    /// skipped, so a restart decodes at most two cycles (the first measures
    /// them). Container lengths (`length_hint`) are not used: they are
    /// approximate, and the error would grow with every cycle reduced.
    fn shorten_skip(&mut self) {
        if self.skip == 0 || self.mode != Mode::Loop || self.track != 0 {
            return;
        }
        if let Some(cycle) = self.lengths.iter().copied().sum::<Option<u64>>()
            && cycle > 0
        {
            self.skip %= cycle;
        }
    }

    /// The current track reached its end: choose what follows.
    fn advance(&mut self) {
        let count = self.tracks.len();
        match self.mode {
            Mode::Loop => {
                self.track = (self.track + 1) % count;
                self.restart = true;
                self.shorten_skip();
            }
            Mode::Single if self.track + 1 < count => {
                self.track += 1;
                self.restart = true;
            }
            Mode::Single => {
                self.position = Position::Ended;
                self.pending = Some(Chunk::End {
                    generation: self.generation,
                });
            }
            Mode::Random { min, max } => {
                let low = (f64::from(min) * RATE).round() as u64;
                let high = (f64::from(max) * RATE).round() as u64;
                let gap = low + self.random_below(high.saturating_sub(low) + 1);
                if count > 1 {
                    let next = self.random_below(count as u64 - 1) as usize;
                    self.track = if next >= self.track { next + 1 } else { next };
                }
                self.restart = true;
                self.position = Position::Gap { remaining: gap };
                // A rewind draws a new random sequence, so a position past
                // the first track is in no track that was heard: join here
                // instead of decoding the rest of it.
                self.skip = 0;
            }
        }
    }

    /// The track that plays after the current one, once it is known.
    fn standby_target(&self) -> Option<usize> {
        let count = self.tracks.len();
        match self.position {
            Position::Ended => None,
            // A random pause: the next track was chosen when it began.
            Position::Gap { .. } => Some(self.track),
            // The current track is not started yet; it may take the standby.
            Position::Decoding if self.restart => None,
            Position::Decoding => match self.mode {
                Mode::Loop => Some((self.track + 1) % count),
                Mode::Single => (self.track + 1 < count).then_some(self.track + 1),
                Mode::Random { .. } => None,
            },
        }
    }

    /// Start the standby of the next track and join retired instances.
    fn keep_standby(&mut self) -> Result<()> {
        let target = self.standby_target();
        if let (Some(target), Some((track, _))) = (target, &self.standby)
            && *track != target
        {
            // A rewind moved the playlist: the standby is of another track.
            let (_, stale) = self.standby.take().expect("checked standby");
            self.retiring.push(stale);
        }
        if let Some(target) = target
            && self.standby.is_none()
            && self.standby_due()
        {
            #[cfg(test)]
            self.started_at.push(self.decoded);
            self.standby = Some((target, self.tracks[target].respawn()?));
        }
        let mut index = 0;
        while index < self.retiring.len() {
            if self.retiring[index].poll_stop()? {
                self.retiring.swap_remove(index);
            } else {
                index += 1;
            }
        }
        self.poll_draining()
    }

    /// The standby is due the lead before the end of the current track; at
    /// once in a random pause.
    fn standby_due(&self) -> bool {
        match self.position {
            Position::Decoding => {
                let current = &self.tracks[self.track];
                let length = self.lengths[self.track].or_else(|| current.length_hint());
                wlr_video::loop_standby_due(self.decoded, length, self.lead)
            }
            Position::Gap { .. } | Position::Ended => true,
        }
    }

    /// Poll replaced instances to their EOF; PCM past the measured length is
    /// dropped, a failure is the layer's failure as before.
    fn poll_draining(&mut self) -> Result<()> {
        let mut index = 0;
        'instances: while index < self.draining.len() {
            for _ in 0..VOICE_CHUNKS {
                match self.draining[index].poll()? {
                    TrackPoll::Pending => break,
                    TrackPoll::Block(_) => {}
                    TrackPoll::Eof => {
                        let mut ended = self.draining.swap_remove(index);
                        if !ended.poll_stop()? {
                            self.retiring.push(ended);
                        }
                        continue 'instances;
                    }
                }
            }
            index += 1;
        }
        Ok(())
    }

    /// The current track delivered its measured length: end it now if the
    /// next track's standby is ready to take over.
    fn ends_on_last_block(&self) -> bool {
        self.lengths[self.track] == Some(self.decoded)
            && self.draining.len() < MAX_DRAINING
            && self
                .standby
                .as_ref()
                .is_some_and(|(track, _)| Some(*track) == self.standby_target())
    }

    /// Start the current track at its first frame: its standby when there is
    /// one, otherwise a restart of the instance in place.
    fn start_current(&mut self) -> Result<()> {
        self.decoded = 0;
        let unfinished = std::mem::take(&mut self.unfinished[self.track]);
        match self.standby.take() {
            Some((track, fresh)) if track == self.track => {
                let ended = std::mem::replace(&mut self.tracks[track], fresh);
                if unfinished {
                    self.draining.push(ended);
                } else {
                    self.retiring.push(ended);
                }
            }
            other => {
                self.standby = other;
                self.tracks[self.track].restart()?;
            }
        }
        Ok(())
    }

    /// Produce at most `budget` chunks. Returns whether anything progressed.
    fn pump(&mut self, budget: usize) -> Result<bool> {
        let mut progressed = false;
        for _ in 0..budget {
            if !self.open {
                return Ok(progressed);
            }
            self.keep_standby()?;
            if let Some(chunk) = self.pending.take() {
                match self.chunks.try_send(chunk) {
                    Ok(()) => progressed = true,
                    Err(TrySendError::Full(chunk)) => {
                        self.pending = Some(chunk);
                        return Ok(progressed);
                    }
                    Err(TrySendError::Disconnected(_)) => {
                        self.open = false;
                        return Ok(progressed);
                    }
                }
                continue;
            }
            match self.position {
                Position::Ended => return Ok(progressed),
                Position::Gap { remaining } if remaining > 0 => {
                    let skipped = remaining.min(self.skip);
                    self.skip -= skipped;
                    let remaining = remaining - skipped;
                    let frames = remaining.min(GAP_CHUNK);
                    self.position = Position::Gap {
                        remaining: remaining - frames,
                    };
                    if frames > 0 {
                        self.pending = Some(Chunk::Silence {
                            generation: self.generation,
                            frames: frames as u32,
                        });
                    }
                    progressed = true;
                    continue;
                }
                Position::Gap { .. } => self.position = Position::Decoding,
                Position::Decoding => {}
            }
            if self.restart {
                self.start_current()?;
                self.restart = false;
            }
            match self.tracks[self.track].poll()? {
                TrackPoll::Pending => return Ok(progressed),
                TrackPoll::Eof => {
                    if self.decoded > 0 {
                        self.lengths[self.track].get_or_insert(self.decoded);
                    }
                    self.advance();
                    progressed = true;
                }
                TrackPoll::Block(mut block) => {
                    ensure!(
                        !block.is_empty()
                            && block.len().is_multiple_of(2)
                            && block.iter().all(|sample| sample.is_finite()),
                        "invalid layer track PCM"
                    );
                    let frames = block.len() as u64 / 2;
                    self.decoded += frames;
                    let skipped = frames.min(self.skip);
                    self.skip -= skipped;
                    if skipped < frames {
                        block.drain(..skipped as usize * 2);
                        self.pending = Some(Chunk::Pcm {
                            generation: self.generation,
                            samples: block,
                        });
                    }
                    progressed = true;
                    self.keep_standby()?;
                    if self.ends_on_last_block() {
                        self.unfinished[self.track] = true;
                        self.advance();
                    }
                }
            }
        }
        Ok(progressed)
    }
}

/// Every layer of one source, owned by its producer worker.
pub(crate) struct Feeder<T> {
    feeds: Vec<Feed<T>>,
    rewinds: Receiver<Rewind>,
    /// Buffers the actor consumed come back here, so neither the actor nor
    /// the hot path frees them; a few are kept for the producer's own blocks.
    recycle: Receiver<Vec<f32>>,
    pool: Vec<Vec<f32>>,
    /// The actor's playback rate: scales the next-track lead (decision `audio/loop-boundary-last-block-swap`).
    rate: Option<super::rate::RateHint>,
}

/// Recycled buffers kept for reuse; the rest are released on this thread.
const POOL: usize = 16;

impl<T: Track> Feeder<T> {
    /// Validates the layers and creates the actor's side of every channel.
    pub(crate) fn new(layers: Vec<LayerSpec<T>>, seed: u64) -> Result<(Self, LayerSetup)> {
        ensure!(
            !layers.is_empty() && layers.len() <= MAX_LAYERS,
            "one to eight sound layers"
        );
        let (rewind_sender, rewinds) = mpsc::sync_channel(2 * MAX_LAYERS);
        let (recycle_sender, recycle) = mpsc::sync_channel(MAX_LAYERS * VOICE_CHUNKS);
        let mut feeds = Vec::with_capacity(layers.len());
        let mut voices = Vec::with_capacity(layers.len());
        for layer in layers {
            ensure!(
                !layer.tracks.is_empty() && layer.tracks.len() <= MAX_LAYERS,
                "sound layer {} needs one to eight tracks",
                layer.id.0
            );
            ensure!(
                layer.volume.is_finite() && (0. ..=MAX_VOLUME).contains(&layer.volume),
                "sound layer {} volume outside 0..4",
                layer.id.0
            );
            if let Mode::Random { min, max } = layer.mode {
                ensure!(
                    min.is_finite() && max.is_finite() && 0. <= min && min <= max && max <= 86_400.,
                    "sound layer {} delay outside ordered 0..86400 s",
                    layer.id.0
                );
            }
            let (chunks, receiver) = mpsc::sync_channel(VOICE_CHUNKS);
            let count = layer.tracks.len();
            let mut feed = Feed {
                tracks: layer.tracks,
                mode: layer.mode,
                generation: 0,
                track: 0,
                position: Position::Decoding,
                restart: false,
                // Never zero: xorshift would stay at zero.
                rng: (seed ^ layer.id.0.wrapping_mul(0x9e37_79b9_7f4a_7c15)) | 1,
                skip: 0,
                chunks,
                pending: None,
                open: true,
                standby: None,
                retiring: Vec::new(),
                decoded: 0,
                lengths: vec![None; count],
                unfinished: vec![false; count],
                draining: Vec::new(),
                lead: wlr_video::LOOP_STANDBY_LEAD_FRAMES,
                #[cfg(test)]
                started_at: Vec::new(),
            };
            // Freshly opened decoders start at their first frame.
            feed.track = feed.first_track();
            feeds.push(feed);
            voices.push(VoiceLink {
                id: layer.id,
                volume: layer.volume,
                autoplay: !layer.start_silent,
                chunks: receiver,
            });
        }
        Ok((
            Self {
                feeds,
                rewinds,
                recycle,
                pool: Vec::with_capacity(POOL),
                rate: None,
            },
            LayerSetup {
                voices,
                rewinds: rewind_sender,
                recycle: recycle_sender,
            },
        ))
    }

    /// Follow the actor's playback rate for the next-track lead.
    pub(super) fn set_rate_hint(&mut self, rate: super::rate::RateHint) {
        self.rate = Some(rate);
    }

    /// One service pass: apply rewinds, then top up every voice channel.
    pub(crate) fn pump(&mut self) -> Result<bool> {
        let mut progressed = false;
        if let Some(rate) = &self.rate {
            let lead = super::loop_standby_lead(rate.get());
            for feed in &mut self.feeds {
                feed.lead = lead;
            }
        }
        while let Ok(Rewind {
            voice,
            generation,
            skip,
        }) = self.rewinds.try_recv()
        {
            let feed = self
                .feeds
                .get_mut(voice)
                .ok_or_else(|| anyhow::anyhow!("rewind of unknown voice {voice}"))?;
            feed.rewind(generation, skip);
            progressed = true;
        }
        while let Ok(buffer) = self.recycle.try_recv() {
            if self.pool.len() < POOL {
                self.pool.push(buffer);
            }
        }
        for feed in &mut self.feeds {
            progressed |= feed.pump(VOICE_CHUNKS)?;
        }
        Ok(progressed)
    }

    /// A recycled buffer for the producer's own silence blocks, if any.
    pub(crate) fn spare(&mut self) -> Option<Vec<f32>> {
        self.pool.pop()
    }

    /// Cleanup of every track; `Ok(true)` once all are joined. Every track is
    /// attempted on each call even after a failure.
    pub(crate) fn poll_stop(&mut self) -> Result<bool> {
        let mut done = true;
        let mut failure = None;
        for feed in &mut self.feeds {
            feed.open = false;
            let standby = feed.standby.as_mut().map(|(_, track)| track);
            for track in feed
                .tracks
                .iter_mut()
                .chain(standby)
                .chain(&mut feed.retiring)
                .chain(&mut feed.draining)
            {
                match track.poll_stop() {
                    Ok(joined) => done &= joined,
                    Err(error) => {
                        done = false;
                        failure.get_or_insert(error);
                    }
                }
            }
        }
        match failure {
            Some(error) => Err(error),
            None => Ok(done),
        }
    }
}

#[cfg(test)]
#[path = "../../tests/managed_audio/feeder.rs"]
mod tests;
