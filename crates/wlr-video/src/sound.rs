//! Bounded multi-source scene sound: secure handles, FFmpeg conversion and one mixer stream.
use crate::{
    AudioDecoder, AudioPoll, AudioSource, VideoError,
    audio::LoopStandby,
    prepare::PrepareStage,
    recovery::{RecoveringPlayback, RecoveryStep},
};
use std::{
    cell::Cell,
    collections::VecDeque,
    fs::File,
    num::NonZeroU64,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use wlr_audio::frames::{checked_frames, frame_time, saturating_frames};
use wlr_audio::{AudioError, PlaybackOptions, PlaybackSnapshot, PlaybackState, SubmitStatus};
/// One independently looping sound; source indices remain stable for the session lifetime.
#[derive(Debug)]
pub struct SceneSoundInput {
    pub input: File,
    pub looping: bool,
    pub volume: f32,
    /// Membership in a `random` playlist; `looping` must then be false.
    pub random: Option<crate::RandomTrack>,
}
// The snapshot profile admits larger encoded disk files without relaxing the
// compatibility API or the decoder's independent protocol/allocation limits.
#[derive(Clone, Copy)]
enum SceneSoundPreparationProfile {
    Compatibility,
    Snapshot,
}

/// Indexed source failures are separate from native playback/retirement failures.
#[derive(Debug, thiserror::Error)]
pub enum SceneSoundError {
    #[error("scene sound source {index}: {error}")]
    Source { index: usize, error: VideoError },
    #[error(transparent)]
    Playback(#[from] AudioError),
    #[error("scene sound cleanup: {0}")]
    Cleanup(Arc<str>),
    #[error("scene sound producer: {0}")]
    Producer(Arc<str>),
    #[error("scene sound input: {0}")]
    Input(&'static str),
}
/// Current native owner and shared media time, without native calls or waiting.
#[derive(Debug, Clone)]
pub struct SceneSoundSnapshot {
    pub playback: PlaybackSnapshot,
    pub recovering: bool,
    pub active_streams: usize,
    pub media_position: Duration,
}
/// A random-playlist track: silent outside its scheduled plays.
#[derive(Debug)]
struct Gate {
    playlist: crate::sound_playlist::Playlist,
    track: usize,
    /// Media frame just after the last queued PCM sample.
    media_end: u64,
    /// Start of the scheduled play the decoder is currently positioned in.
    active: Option<u64>,
}

#[derive(Debug)]
struct Sound {
    decoder: AudioDecoder,
    /// A looping source's next cycle (a random track's next play), started from
    /// the first frame right after the current decoder started.
    standby: LoopStandby,
    volume: f32,
    looping: bool,
    random: Option<crate::RandomTrack>,
    gate: Option<Gate>,
    pcm: VecDeque<f32>,
    eof: bool,
    first_pts: Option<i64>,
    loop_frames: Option<u64>,
    decoded_frames: u64,
    skip: u64,
    had_audio: bool,
    #[cfg(test)]
    restart_gate: Option<(
        std::sync::mpsc::SyncSender<()>,
        std::sync::mpsc::Receiver<()>,
    )>,
}
impl Sound {
    /// Keep the next start decoding ahead: the next loop cycle from the lead
    /// before its end on (decision `audio/loop-boundary-last-block-swap`), or the next play of a random track
    /// always. A no-op for a once-only source.
    fn start_standby(&mut self) -> Result<(), VideoError> {
        if self.gate.is_some() {
            self.standby.ensure(&self.decoder)?;
        } else if self.looping {
            self.standby
                .keep(&self.decoder, self.decoded_frames, self.loop_frames)?;
        }
        Ok(())
    }
    /// Continue from the first frame on the standby and start the next one.
    fn start_from_standby(&mut self) -> Result<(), VideoError> {
        self.standby.take_over(&mut self.decoder)?;
        self.start_standby()
    }
    /// At the end of a looping cycle of measured length, continue on the
    /// standby without waiting for the decoder's EOF: that EOF comes only once
    /// its FFmpeg is reaped, and an FFmpeg whose memory was swapped out while
    /// it idled as the standby took seconds to exit (decision `audio/loop-boundary-last-block-swap`).
    fn hand_over_at_cycle_end(&mut self) -> Result<(), VideoError> {
        let Some(length) = self.loop_frames else {
            return Ok(());
        };
        if !self.looping || self.decoded_frames != length {
            return Ok(());
        }
        if self.standby.hand_over(&mut self.decoder) {
            self.skip %= length;
            self.decoded_frames = 0;
            self.had_audio = false;
            self.start_standby()?;
        }
        Ok(())
    }
    /// Cancel both owned decoders without waiting; true once both are joined.
    fn poll_stop(&mut self) -> Result<bool, VideoError> {
        let current = self.decoder.poll_stop();
        let standby = self.standby.poll_stop();
        match (current, standby) {
            (Err(error), _) | (_, Err(error)) => Err(error),
            (Ok(current), Ok(standby)) => Ok(current && standby),
        }
    }
    fn retirement_pending(&self) -> bool {
        self.decoder.retirement_pending() || self.standby.retirement_pending()
    }
    fn retirement_started(&self) -> Option<Instant> {
        self.decoder
            .retirement_started()
            .into_iter()
            .chain(self.standby.retirement_started())
            .min()
    }
    fn discard_frames(&mut self, frames: u64) -> Result<(), SceneSoundError> {
        let available = (self.pcm.len() / 2) as u64;
        let removed = available.min(frames);
        self.pcm.drain(..removed as usize * 2);
        if let Some(gate) = &mut self.gate {
            // Skip on the schedule: the play under the new position is re-sought.
            if frames > removed {
                gate.media_end = gate
                    .media_end
                    .checked_add(frames - removed)
                    .ok_or(SceneSoundError::Input("sound resync offset overflow"))?;
                gate.active = None;
            }
            return Ok(());
        }
        self.skip = self
            .skip
            .checked_add(frames - removed)
            .ok_or(SceneSoundError::Input("sound resync offset overflow"))?;
        Ok(())
    }
    fn fill(&mut self) -> Result<(), VideoError> {
        self.fill_controlled(None)
    }
    fn fill_controlled(&mut self, cancel: Option<&AtomicBool>) -> Result<(), VideoError> {
        self.standby.poll_draining()?;
        if self.gate.is_some() {
            return self.fill_gated(cancel);
        }
        for _ in 0..32 {
            if cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
                return Err(VideoError::Cancelled);
            }
            if self.pcm.len() >= 960 || self.eof {
                return Ok(());
            }
            match self.decoder.poll_block()? {
                AudioPoll::Pending => return Ok(()),
                AudioPoll::Block(block) => {
                    self.first_pts.get_or_insert(block.source_pts_ns);
                    self.had_audio = true;
                    let frames = block.samples.len() / 2;
                    self.decoded_frames += frames as u64;
                    let skip = self.skip.min(frames as u64) as usize;
                    self.skip -= skip as u64;
                    self.pcm.extend(&block.samples[skip * 2..]);
                    self.start_standby()?;
                    self.hand_over_at_cycle_end()?;
                }
                AudioPoll::Eof => {
                    if !self.had_audio {
                        if self.looping {
                            return Err(VideoError::Unsupported(
                                "cannot establish loop phase beyond unknown sound duration",
                            ));
                        }
                        self.eof = true;
                        return Ok(());
                    }
                    if self.decoded_frames == 0 {
                        return Err(VideoError::Protocol("empty scene sound"));
                    }
                    self.loop_frames.get_or_insert(self.decoded_frames);
                    if self.looping {
                        self.skip %= self.decoded_frames;
                        #[cfg(test)]
                        if let Some((entered, release)) = self.restart_gate.take() {
                            entered.send(()).expect("restart gate observer");
                            release.recv().expect("restart gate release");
                        }
                        if cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
                            return Err(VideoError::Cancelled);
                        }
                        self.standby.take_over(&mut self.decoder)?;
                        self.decoded_frames = 0;
                        self.had_audio = false;
                        self.start_standby()?;
                    } else {
                        self.eof = true;
                    }
                }
            }
        }
        Ok(())
    }
    /// Queues schedule-aligned PCM: decoded audio inside this track's plays,
    /// silence elsewhere. A gated source never reaches EOF.
    fn fill_gated(&mut self, cancel: Option<&AtomicBool>) -> Result<(), VideoError> {
        use crate::sound_playlist::Next;
        for _ in 0..32 {
            if cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
                return Err(VideoError::Cancelled);
            }
            if self.pcm.len() >= 960 {
                return Ok(());
            }
            let gate = self.gate.as_mut().expect("gated fill requires a gate");
            let at = gate.media_end;
            let segment = match gate.playlist.next_for(gate.track, at) {
                Next::Silent { until } => {
                    push_silence(&mut self.pcm, &mut self.skip, gate, until);
                    continue;
                }
                Next::Play(segment) if at < segment.start => {
                    push_silence(&mut self.pcm, &mut self.skip, gate, segment.start);
                    continue;
                }
                Next::Play(segment) => segment,
            };
            let starts = gate.active != Some(segment.start);
            if starts {
                let offset = at - segment.start;
                if offset == 0 {
                    self.start_from_standby()?;
                } else {
                    let pts = self
                        .first_pts
                        .unwrap_or(0)
                        .checked_add(
                            i64::try_from(frame_time(offset).as_nanos())
                                .map_err(|_| VideoError::Limit("random sound seek offset"))?,
                        )
                        .ok_or(VideoError::Limit("random sound seek"))?;
                    self.decoder.seek_to_source(pts)?;
                }
                // `skip` is lag debt on the schedule (decision
                // `audio/lagging-source-silence-catch-up`): a new play keeps it.
                self.eof = false;
            }
            let gate = self.gate.as_mut().expect("gated fill requires a gate");
            if starts {
                gate.active = Some(segment.start);
            }
            if self.eof {
                // The decoder ended before the measured length: pad the play.
                push_silence(&mut self.pcm, &mut self.skip, gate, segment.end);
                continue;
            }
            match self.decoder.poll_block()? {
                AudioPoll::Pending => return Ok(()),
                AudioPoll::Block(block) => {
                    self.had_audio = true;
                    let frames = (block.samples.len() / 2) as u64;
                    let take = frames.min(segment.end - at);
                    let skip = self.skip.min(take);
                    self.skip -= skip;
                    self.pcm
                        .extend(&block.samples[skip as usize * 2..take as usize * 2]);
                    gate.media_end = at + take;
                }
                AudioPoll::Eof => self.eof = true,
            }
        }
        Ok(())
    }
    fn resume(&mut self, position: u64) -> Result<(), VideoError> {
        // A recovery retired the standby with the decoder; the next cycle
        // still starts at the first frame, whatever position this resumes,
        // and its standby starts by the lead from the resumed position.
        self.resume_at(position)?;
        self.start_standby()
    }
    fn resume_at(&mut self, position: u64) -> Result<(), VideoError> {
        self.pcm.clear();
        self.eof = false;
        self.decoded_frames = 0;
        self.had_audio = false;
        if let Some(gate) = &mut self.gate {
            gate.media_end = position;
            gate.active = None;
            self.skip = 0;
            return Ok(());
        }
        if let Some(duration) = self.loop_frames {
            if !self.looping && position >= duration {
                self.eof = true;
                return Ok(());
            }
            let offset = if self.looping {
                position % duration
            } else {
                position
            };
            let pts = self
                .first_pts
                .unwrap_or(0)
                .checked_add(
                    i64::try_from(frame_time(offset).as_nanos())
                        .map_err(|_| VideoError::Limit("sound source seek offset"))?,
                )
                .ok_or(VideoError::Limit("scene sound seek"))?;
            self.decoder.seek_to_source(pts)?;
            self.skip = 0;
            self.decoded_frames = offset;
        } else {
            let offset = i64::try_from(frame_time(position).as_nanos())
                .map_err(|_| VideoError::Limit("unknown sound source position"))?;
            let source = self
                .first_pts
                .unwrap_or(0)
                .checked_add(offset)
                .ok_or(VideoError::Limit("sound source position"))?;
            self.decoder.seek_to_source(source)?;
            self.skip = 0;
            self.decoded_frames = position;
        }
        Ok(())
    }
    fn measure_loop_tail(&mut self, control: &crate::PrepareCancel) -> Result<(), VideoError> {
        // Random playlists also need actual lengths to build their schedule.
        if !self.looping && self.random.is_none() {
            return Ok(());
        }
        let Some(hint) = self.decoder.info().source_duration else {
            return Ok(());
        };
        let first = self
            .first_pts
            .ok_or(VideoError::Protocol("missing original sound start"))?;
        let tail = hint.saturating_sub(Duration::from_secs(2));
        let source = i64::try_from(i128::from(first) + tail.as_nanos() as i128)
            .map_err(|_| VideoError::Limit("sound tail seek"))?;
        self.decoder.seek_to_source(source)?;
        let mut end = None;
        loop {
            control.check(PrepareStage::Sound)?;
            match self.decoder.poll_block()? {
                AudioPoll::Pending => std::thread::sleep(Duration::from_millis(1)),
                AudioPoll::Block(block) => {
                    control.progress();
                    end = Some(
                        i128::from(block.source_pts_ns)
                            + (block.samples.len() as i128 / 2) * 1_000_000_000 / 48000,
                    );
                }
                AudioPoll::Eof => break,
            }
        }
        if let Some(end) = end {
            let frames = ((end - i128::from(first)) * 48000 + 500_000_000) / 1_000_000_000;
            if frames > 0 {
                self.loop_frames = Some(
                    u64::try_from(frames)
                        .map_err(|_| VideoError::Limit("sound actual duration"))?,
                );
            }
        }
        // Retained first PCM is played once; the resumed decoder starts after it.
        let first_end =
            i64::try_from(i128::from(first) + (self.pcm.len() as i128 / 2) * 1_000_000_000 / 48000)
                .map_err(|_| VideoError::Limit("sound first block end"))?;
        self.decoder.seek_to_source(first_end)?;
        self.decoded_frames = self.pcm.len() as u64 / 2;
        self.had_audio = true;
        Ok(())
    }
}
/// Queues the schedule's silence up to `until`; frames owed as lag debt
/// (`skip`) advance the schedule without being queued.
fn push_silence(pcm: &mut VecDeque<f32>, skip: &mut u64, gate: &mut Gate, until: u64) {
    let frames = until.saturating_sub(gate.media_end).min(480);
    let skipped = (*skip).min(frames);
    *skip -= skipped;
    pcm.extend(std::iter::repeat_n(0.0, (frames - skipped) as usize * 2));
    gate.media_end += frames;
}

/// Groups random tracks by playlist (source order) once actual lengths are known.
/// Prefetched PCM of a gated track is dropped: its first play may start later.
fn install_playlists(sounds: &mut [Sound]) -> Result<(), SceneSoundError> {
    let mut playlists: Vec<(u32, Vec<usize>)> = Vec::new();
    for (index, sound) in sounds.iter().enumerate() {
        let Some(random) = sound.random else {
            continue;
        };
        match playlists.iter_mut().find(|(id, _)| *id == random.playlist) {
            Some((_, members)) => members.push(index),
            None => playlists.push((random.playlist, vec![index])),
        }
    }
    for (_, members) in playlists {
        let first = sounds[members[0]]
            .random
            .expect("playlist member is random");
        let mut lengths = Vec::with_capacity(members.len());
        for &index in &members {
            let sound = &sounds[index];
            if sound.random != Some(first) {
                return Err(SceneSoundError::Input(
                    "random playlist tracks disagree on delay or seed",
                ));
            }
            lengths.push(sound.loop_frames.ok_or(SceneSoundError::Source {
                index,
                error: VideoError::Unsupported("random sound requires a known duration"),
            })?);
        }
        let playlist = crate::sound_playlist::Playlist::new(lengths, first.delay, first.seed)
            .map_err(SceneSoundError::Input)?;
        for (track, &index) in members.iter().enumerate() {
            let sound = &mut sounds[index];
            sound.pcm.clear();
            sound.gate = Some(Gate {
                playlist: playlist.clone(),
                track,
                media_end: 0,
                active: None,
            });
            sound
                .start_standby()
                .map_err(|error| promote_source_error(index, error))?;
        }
    }
    Ok(())
}

fn poll_sound_retirement(sounds: &mut [Sound]) -> Result<bool, Arc<str>> {
    let mut ready = true;
    let mut failure = None;
    for sound in sounds {
        match sound.poll_stop() {
            Ok(done) => ready &= done,
            Err(error) => {
                ready = false;
                failure.get_or_insert_with(|| error.to_string());
            }
        }
    }
    if let Some(error) = failure {
        return Err(error.into());
    }
    Ok(ready)
}
/// Validated CPU-only scene decoders; no playback connection exists until activation.
#[derive(Debug)]
pub struct PreparedSceneSound {
    sounds: Option<Vec<Sound>>,
    pending_probe: Option<Box<crate::process::RetainedChild>>,
    cleanup_fault: Option<Arc<str>>,
    // Sticky lifecycle transition is separate from the unresolved cleanup clock.
    retirement_started: bool,
    retiring_since: Option<Instant>,
}
/// An operational preparation failure retaining every unsettled CPU owner.
///
/// Keep this guard on the dedicated preparation/producer worker. Explicit
/// [`Self::poll_stop`] is nonblocking. Emergency Drop cancels and waits until every
/// child is reaped and worker joined, and can exceed all normal deadlines. Never
/// drop it on the native output actor or UI thread. A late cleanup never changes
/// the original failure into a successful transaction.
#[derive(Debug)]
pub struct SceneSoundPrepareFailure {
    error: SceneSoundError,
    prepared: PreparedSceneSound,
}
impl SceneSoundPrepareFailure {
    /// Original operational error, independent from subsequent cleanup uncertainty.
    pub fn error(&self) -> &SceneSoundError {
        &self.error
    }
    /// Attempt every retained owner even after a sticky cleanup error.
    /// # Errors
    /// Sticky cleanup failure; retries still make actual ownership progress.
    /// `Ok(true)` acknowledges clean retirement only: [`Self::error`] still records
    /// the failed preparation and cannot be used to commit that transaction.
    pub fn poll_stop(&mut self) -> Result<bool, SceneSoundError> {
        self.prepared.poll_stop()
    }
    /// True until every child is reaped and every worker JoinHandle consumed.
    pub fn retirement_pending(&self) -> bool {
        self.prepared.retirement_pending()
    }
    fn without_owners(error: SceneSoundError) -> Self {
        PreparedSceneSound::new(Vec::new()).into_failure(error)
    }
    fn finish(mut self) -> SceneSoundError {
        let mut cleanup = None;
        loop {
            if let Err(error) = self.poll_stop() {
                cleanup.get_or_insert(error);
            }
            if !self.retirement_pending() {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        cleanup.unwrap_or_else(|| {
            std::mem::replace(
                &mut self.error,
                SceneSoundError::Input("preparation failed"),
            )
        })
    }
}
impl std::fmt::Display for SceneSoundPrepareFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.error, f)
    }
}
impl std::error::Error for SceneSoundPrepareFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}
impl Drop for SceneSoundPrepareFailure {
    fn drop(&mut self) {
        loop {
            let _ = self.poll_stop();
            if !self.retirement_pending() {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

impl PreparedSceneSound {
    fn new(sounds: Vec<Sound>) -> Self {
        Self {
            sounds: Some(sounds),
            pending_probe: None,
            cleanup_fault: None,
            retirement_started: false,
            retiring_since: None,
        }
    }
    /// Retain this prepared owner in an operational-failure guard on its worker.
    /// The guard's emergency Drop can block until actual child reaping and joining.
    pub fn into_failure(mut self, error: SceneSoundError) -> SceneSoundPrepareFailure {
        if let Some(since) = self
            .sounds
            .as_ref()
            .and_then(|sounds| sounds.iter().filter_map(Sound::retirement_started).min())
        {
            self.retiring_since = Some(self.retiring_since.map_or(since, |old| old.min(since)));
        }
        if let SceneSoundError::Cleanup(fault) = &error {
            self.cleanup_fault.get_or_insert_with(|| Arc::clone(fault));
        }
        SceneSoundPrepareFailure {
            error,
            prepared: self,
        }
    }
    /// True while any child is unreaped or any worker has not actually been joined.
    /// A finished worker remains pending until an explicit retirement poll joins it.
    pub fn retirement_pending(&self) -> bool {
        self.pending_probe
            .as_ref()
            .is_some_and(|probe| probe.retirement_pending())
            || self
                .sounds
                .as_ref()
                .is_some_and(|sounds| sounds.iter().any(Sound::retirement_pending))
    }

    /// Transfer prepared CPU sources to an independently owned producer worker.
    ///
    /// No native output is created. Origin zero retains prepared PCM exactly once.
    /// A nonzero origin requests real source seeks, one source per subsequent poll;
    /// no block is eligible until every source has completed that initialization.
    /// # Errors
    /// Already transferred/retired sources, sticky cleanup or unrepresentable origin.
    pub fn take_producer(
        &mut self,
        epoch: NonZeroU64,
        media_origin_frame: u64,
    ) -> Result<SceneSoundProducer, SceneSoundError> {
        if let Some(fault) = &self.cleanup_fault {
            return Err(SceneSoundError::Cleanup(Arc::clone(fault)));
        }
        if self.retirement_started {
            return Err(SceneSoundError::Input(
                "prepared sounds retirement already started",
            ));
        }
        let sounds = self.sounds.as_ref().ok_or(SceneSoundError::Input(
            "prepared sounds already activated/retired",
        ))?;
        media_origin_frame
            .checked_add(480)
            .ok_or(SceneSoundError::Input("producer media frame overflow"))?;
        for sound in sounds {
            if sound.gate.is_some() {
                continue;
            }
            let offset = match sound.loop_frames {
                Some(length) if sound.looping => media_origin_frame % length,
                Some(length) if media_origin_frame >= length => continue,
                _ => media_origin_frame,
            };
            let delta = i64::try_from(frame_time(offset).as_nanos())
                .map_err(|_| SceneSoundError::Input("producer source origin overflow"))?;
            sound
                .first_pts
                .unwrap_or(0)
                .checked_add(delta)
                .ok_or(SceneSoundError::Input("producer source origin overflow"))?;
        }
        Ok(SceneSoundProducer {
            health: sounds.iter().map(|_| SourceHealth::default()).collect(),
            sounds: self.sounds.take().expect("validated prepared sounds"),
            cancel: SceneSoundProducerCancel {
                cancelled: Arc::new(AtomicBool::new(false)),
            },
            epoch: epoch.get(),
            ordinal: 0,
            media_frame: media_origin_frame,
            initializing: (media_origin_frame != 0).then_some(0),
            operational_fault: None,
            cleanup_fault: None,
            retiring_since: None,
            retired: false,
            retirement_done: false,
            started: Instant::now(),
            #[cfg(test)]
            test_clock: None,
        })
    }
    /// Activate one native stream after the common host acquired its sound group lease.
    /// # Errors
    /// Invalid playback options or native worker creation failure.
    pub fn activate(
        &mut self,
        options: PlaybackOptions,
        group: Option<String>,
    ) -> Result<SceneSoundSession, SceneSoundError> {
        if let Some(fault) = &self.cleanup_fault {
            return Err(SceneSoundError::Cleanup(Arc::clone(fault)));
        }
        if self.retirement_started {
            return Err(SceneSoundError::Input(
                "prepared sounds retirement already started",
            ));
        }
        if self.sounds.is_none() {
            return Err(SceneSoundError::Input(
                "prepared sounds already activated/retired",
            ));
        }
        let playback = RecoveringPlayback::new_grouped(
            options,
            group,
            crate::recovery::Stream {
                buffer: wlr_audio::BufferRequest::default(),
                underrun: wlr_audio::UnderrunPolicy::Retire,
            },
        )?;
        Ok(SceneSoundSession {
            sounds: self.sounds.take().expect("validated prepared sounds"),
            playback,
            cursor: 0,
            running: true,
            started: false,
            prefill_frames: 0,
            stopped: false,
            recovery_anchor: None,
            cleanup_fault: None,
            last_position: Cell::new(Duration::ZERO),
        })
    }
    /// Explicitly retire every prepared CPU decoder without creating native playback.
    /// Starting retirement permanently revokes transfer/activation, even while pending.
    /// A clean ACK is idempotent; unresolved cleanup is accepted only within one second.
    /// # Errors
    /// Sticky cleanup failure; every owned decoder is attempted on each explicit retry.
    pub fn poll_stop(&mut self) -> Result<bool, SceneSoundError> {
        self.retirement_started = true;
        if self.sounds.is_none() && self.pending_probe.is_none() {
            return match &self.cleanup_fault {
                Some(fault) => Err(SceneSoundError::Cleanup(Arc::clone(fault))),
                None => Ok(true),
            };
        }
        let since = *self.retiring_since.get_or_insert_with(Instant::now);
        let mut result = if let Some(sounds) = &mut self.sounds {
            poll_sound_retirement(sounds)
        } else {
            Ok(true)
        };
        if let Some(probe) = &mut self.pending_probe {
            match probe.poll_stop() {
                Ok(true) => self.pending_probe = None,
                Ok(false) => {
                    if let Ok(ready) = &mut result {
                        *ready = false;
                    }
                }
                Err(error) => {
                    if result.is_ok() {
                        result = Err(error.to_string().into());
                    }
                }
            }
        }
        if let Err(fault) = &result {
            self.cleanup_fault.get_or_insert_with(|| Arc::clone(fault));
        }
        // Accept cleanup only within the unresolved aggregate deadline. A late
        // observed join cannot establish when the owner actually finished.
        if since.elapsed() >= Duration::from_secs(1) {
            self.cleanup_fault
                .get_or_insert_with(|| "prepared sounds retirement deadline".into());
        }
        if let Some(fault) = &self.cleanup_fault {
            return Err(SceneSoundError::Cleanup(Arc::clone(fault)));
        }
        if result.as_ref().is_ok_and(|ready| *ready) {
            self.sounds = None;
            self.retiring_since = None;
        }
        result.map_err(SceneSoundError::Cleanup)
    }
    pub fn stop(&mut self) -> Result<(), SceneSoundError> {
        let deadline = self.retiring_since.unwrap_or_else(Instant::now) + Duration::from_secs(1);
        loop {
            let _ = self.poll_stop();
            let pending = self.retirement_pending();
            if !pending {
                break;
            }
            if Instant::now() >= deadline {
                self.cleanup_fault
                    .get_or_insert_with(|| "prepared sounds retirement deadline".into());
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        self.poll_stop().map(|_| ())
    }
}
impl Drop for PreparedSceneSound {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}
/// One finite block of the mixed timeline, fixed 48 kHz stereo.
///
/// Every source contributes its own PCM at these media frames; a source that
/// lags or failed contributes silence here and later drops its PCM up to the
/// timeline (decision `audio/lagging-source-silence-catch-up`).
///
/// The controller owns this block after return. Native Full retries the same block;
/// requesting another block grants producer credit, not native admission.
#[derive(Debug)]
pub struct ScenePcmBlock {
    pub epoch: u64,
    pub ordinal: u64,
    pub first_media_frame: u64,
    /// One to 480 interleaved stereo frames, all finite in [-1,1].
    pub samples: Vec<f32>,
}
/// CPU producer readiness. EOF never manufactures an all-ended silence block;
/// Pending consumes no timeline.
#[derive(Debug)]
pub enum ScenePcmPoll {
    Block(ScenePcmBlock),
    Pending,
    Eof,
}
/// Longest the mixed path waits for one source's PCM before it plays that
/// source as silence (decision `audio/lagging-source-silence-catch-up`): one
/// already started decoder restart. It must stay below the output reserve.
pub const SCENE_SOURCE_STALL_BOUND: Duration = Duration::from_secs(1);
/// Delay before a failed source's decoder is restarted at the clock position.
const SOURCE_RETRY: Duration = Duration::from_secs(1);
/// Consecutive failed restarts after which a source stays silent.
const SOURCE_RESTARTS: u32 = 3;

/// A source of the mixed path that lags or failed plays silence; the others
/// and the timeline go on (decision `audio/lagging-source-silence-catch-up`).
#[derive(Debug, Default)]
struct SourceHealth {
    /// Producer time since this source alone has held back the mix.
    short_since: Option<Duration>,
    /// Plays silence; each silent frame is added to its `skip`.
    lagging: bool,
    /// Failures since the source last had a whole block.
    failures: u32,
    /// Producer time of the next decoder restart after a failure.
    retry_at: Option<Duration>,
    /// Restarts exhausted: silent until `ends_at`, or for good.
    lost: bool,
    ends_at: Option<u64>,
    /// The one warning about this source is logged.
    warned: bool,
}

/// External lifecycle cancellation, deliberately separate from preparation's deadline.
/// Clones share only this flag so the controller can cancel a busy producer worker.
#[derive(Debug, Clone)]
pub struct SceneSoundProducerCancel {
    cancelled: Arc<AtomicBool>,
}
impl SceneSoundProducerCancel {
    /// Revoke future CPU work. This flag is not an output admission barrier: the
    /// controller must revoke the epoch before cancellation and fence queued blocks.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }
}
/// CPU-only mixer, owned and polled on an independent controller producer worker.
///
/// Never call mixing or Drop on the native output actor: loop restart/initial seek
/// may join one decoder for up to one second. Cancellation is checked before every
/// source/poll/restart; an operation already entered may finish before it is seen.
/// Output queues/reserve and native admission belong to the controller. This type
/// retains only existing per-source bounded buffers and one returned block at a time.
///
/// On uncertain cleanup the controller retains this owner/worker in quarantine;
/// an error message or `retirement_pending()==false` is not a joined acknowledgement.
/// Only `poll_stop()==Ok(true)` confirms cleanup. Drop is best effort and existing
/// decoder Drop may wait serially after a fault; never use Drop as a bounded cut
/// barrier or run it on the output actor.
#[derive(Debug)]
pub struct SceneSoundProducer {
    sounds: Vec<Sound>,
    /// Per source, same index: lag and restart state.
    health: Vec<SourceHealth>,
    cancel: SceneSoundProducerCancel,
    epoch: u64,
    ordinal: u64,
    media_frame: u64,
    initializing: Option<usize>,
    operational_fault: Option<Arc<str>>,
    cleanup_fault: Option<Arc<str>>,
    retiring_since: Option<Instant>,
    retired: bool,
    retirement_done: bool,
    /// Producer time zero: stall bounds are wall time, not media frames.
    started: Instant,
    /// Test clock of output frames that replaces wall time (decision
    /// `audio/deterministic-regression-test-clock`).
    #[cfg(test)]
    test_clock: Option<Arc<std::sync::atomic::AtomicU64>>,
}
impl SceneSoundProducer {
    /// Share lifecycle control with the controller; no PCM or decoder is shared.
    pub fn cancel_handle(&self) -> SceneSoundProducerCancel {
        self.cancel.clone()
    }
    fn check_live(&mut self) -> Result<(), SceneSoundError> {
        if let Some(fault) = &self.cleanup_fault {
            return Err(SceneSoundError::Cleanup(Arc::clone(fault)));
        }
        if let Some(fault) = &self.operational_fault {
            return Err(SceneSoundError::Producer(Arc::clone(fault)));
        }
        if self.retired || self.cancel.cancelled.load(Ordering::Acquire) {
            let fault: Arc<str> = "producer cancelled/retired".into();
            self.operational_fault = Some(Arc::clone(&fault));
            return Err(SceneSoundError::Producer(fault));
        }
        Ok(())
    }
    fn now(&self) -> Duration {
        #[cfg(test)]
        if let Some(clock) = &self.test_clock {
            return frame_time(clock.load(Ordering::Acquire));
        }
        self.started.elapsed()
    }
    /// A source error: ownership failures and cancellation end the producer;
    /// anything else makes the source silent and schedules its restart.
    fn source_failed(&mut self, index: usize, error: VideoError) -> Result<(), SceneSoundError> {
        if matches!(error, VideoError::Cleanup(_) | VideoError::Cancelled) {
            return Err(self.fail_source(index, error));
        }
        let now = self.now();
        let sound = &mut self.sounds[index];
        let health = &mut self.health[index];
        health.lagging = true;
        health.short_since = None;
        health.failures += 1;
        if health.failures > SOURCE_RESTARTS {
            health.lost = true;
            health.retry_at = None;
            health.ends_at = (!sound.looping && sound.gate.is_none())
                .then(|| {
                    sound
                        .loop_frames
                        .or_else(|| sound.decoder.length_hint_frames())
                })
                .flatten();
            sound.pcm.clear();
            eprintln!(
                "scene sound source {index}: {SOURCE_RESTARTS} restarts failed ({error}); \
                 it stays silent"
            );
            return Ok(());
        }
        health.retry_at = Some(now + SOURCE_RETRY);
        if !health.warned {
            health.warned = true;
            eprintln!("scene sound source {index}: {error}; silent until its decoder restarts");
        }
        Ok(())
    }
    fn fail_source(&mut self, index: usize, error: VideoError) -> SceneSoundError {
        let result = promote_source_error(index, error);
        match &result {
            SceneSoundError::Cleanup(fault) => {
                self.cleanup_fault.get_or_insert_with(|| Arc::clone(fault));
            }
            _ => {
                self.operational_fault
                    .get_or_insert_with(|| result.to_string().into());
            }
        }
        self.cancel.cancel();
        result
    }
    /// Produce at most one bounded block of the mixed timeline on the producer worker.
    ///
    /// Pending consumes no timeline/ordinal. Nonzero initialization performs at
    /// most one source seek per call and returns Pending. Mixing may encounter
    /// bounded decoder restarts; the output actor must only consume its own queue.
    /// After the first block a source that holds back the mix longer than
    /// [`SCENE_SOURCE_STALL_BOUND`], or whose decoder fails, plays silence and
    /// later catches up to the timeline; one that never returns stays silent.
    /// # Errors
    /// Ownership (cleanup) failure or cancellation of a source, nonfinite PCM,
    /// checked timeline overflow or sticky ownership failure. After a fault no
    /// later block/EOF can succeed.
    pub fn poll_block(&mut self) -> Result<ScenePcmPoll, SceneSoundError> {
        self.check_live()?;
        if let Some(index) = self.initializing {
            if let Err(error) = self.sounds[index].resume(self.media_frame) {
                self.source_failed(index, error)?;
            }
            self.initializing = (index + 1 < self.sounds.len()).then_some(index + 1);
            self.check_live()?;
            return Ok(ScenePcmPoll::Pending);
        }
        let now = self.now();
        for index in 0..self.sounds.len() {
            self.check_live()?;
            if self.health[index].lost {
                continue;
            }
            if let Some(at) = self.health[index].retry_at {
                if now < at {
                    continue;
                }
                self.health[index].retry_at = None;
                // The restarted decoder starts at the next block's frame.
                if let Err(error) = self.sounds[index].resume(self.media_frame) {
                    self.source_failed(index, error)?;
                    continue;
                }
            }
            if let Err(error) = self.sounds[index].fill_controlled(Some(&self.cancel.cancelled)) {
                self.source_failed(index, error)?;
                continue;
            }
            if !self.sounds[index].pcm.len().is_multiple_of(2)
                || self.sounds[index]
                    .pcm
                    .iter()
                    .any(|sample| !sample.is_finite())
            {
                return Err(
                    self.fail_source(index, VideoError::Protocol("invalid producer stereo PCM"))
                );
            }
        }
        self.poll_mixed_block(now)
    }
    /// Whether the mix waits; marks a source that held it back too long as
    /// lagging. True in `silent` when a lagging or lost source still needs
    /// timeline (a whole block of its silence).
    fn mix_waits(&mut self, now: Duration, silent: &mut bool) -> bool {
        let (media_frame, started) = (self.media_frame, self.ordinal > 0);
        let mut waits = false;
        for (index, (sound, health)) in self.sounds.iter().zip(&mut self.health).enumerate() {
            if health.lost {
                *silent |= health.ends_at.is_none_or(|end| media_frame < end);
                continue;
            }
            if health.retry_at.is_none() && (sound.eof || sound.pcm.len() >= 960) {
                health.lagging = false;
                health.failures = 0;
                health.short_since = None;
                continue;
            }
            if health.lagging {
                *silent = true;
                continue;
            }
            // Before the first block nothing drains the output reserve yet.
            if !started {
                waits = true;
                continue;
            }
            let since = *health.short_since.get_or_insert(now);
            if now.saturating_sub(since) < SCENE_SOURCE_STALL_BOUND {
                waits = true;
                continue;
            }
            health.lagging = true;
            health.short_since = None;
            *silent = true;
            if !health.warned {
                health.warned = true;
                eprintln!(
                    "scene sound source {index}: no PCM for {SCENE_SOURCE_STALL_BOUND:?}; \
                     silent until it catches up"
                );
            }
        }
        waits
    }
    fn poll_mixed_block(&mut self, now: Duration) -> Result<ScenePcmPoll, SceneSoundError> {
        self.check_live()?;
        let mut silent = false;
        if self.mix_waits(now, &mut silent) {
            return Ok(ScenePcmPoll::Pending);
        }
        let frames = if silent {
            480
        } else {
            self.sounds
                .iter()
                .map(|sound| sound.pcm.len() / 2)
                .max()
                .unwrap_or(0)
                .min(480)
        };
        if frames == 0 {
            return Ok(ScenePcmPoll::Eof);
        }
        let Some(next_frame) = self.media_frame.checked_add(frames as u64) else {
            return Err(self.fail_source(0, VideoError::Limit("producer media frame overflow")));
        };
        let Some(next_ordinal) = self.ordinal.checked_add(1) else {
            return Err(self.fail_source(0, VideoError::Limit("producer block ordinal overflow")));
        };
        let mut mixed = vec![0_f32; frames * 2];
        for index in 0..self.sounds.len() {
            let sound = &self.sounds[index];
            mix_add(&mut mixed, sound.pcm.iter().copied(), sound.volume);
            if mixed.iter().any(|sample| !sample.is_finite()) {
                return Err(self.fail_source(index, VideoError::Protocol("nonfinite producer mix")));
            }
        }
        for sample in &mut mixed {
            *sample = sample.clamp(-1., 1.);
        }
        self.check_live()?;
        for (sound, health) in self.sounds.iter_mut().zip(&self.health) {
            let count = mixed.len().min(sound.pcm.len());
            sound.pcm.drain(..count);
            if health.lagging {
                // Played as silence: the source drops this much of its PCM.
                sound.skip = sound
                    .skip
                    .saturating_add(((mixed.len() - count) / 2) as u64);
            }
        }
        let block = ScenePcmBlock {
            epoch: self.epoch,
            ordinal: self.ordinal,
            first_media_frame: self.media_frame,
            samples: mixed,
        };
        self.media_frame = next_frame;
        self.ordinal = next_ordinal;
        Ok(ScenePcmPoll::Block(block))
    }
    /// True while any actual source worker is still owned and unjoined.
    pub fn retirement_pending(&self) -> bool {
        self.sounds.iter().any(Sound::retirement_pending)
    }
    /// Cancel every source before returning readiness; never perform serial joins.
    /// Late observation of completion is a failed deadline ACK, not proof of when a
    /// worker finished. Once a clean ACK was accepted, later polls stay clean.
    /// # Errors
    /// First cleanup failure is sticky, including an aggregate retirement deadline.
    /// Every explicit retry still attempts all sources before returning that fault.
    pub fn poll_stop(&mut self) -> Result<bool, SceneSoundError> {
        self.cancel.cancel();
        self.retired = true;
        if self.retirement_done {
            return Ok(true);
        }
        let since = *self.retiring_since.get_or_insert_with(Instant::now);
        let result = poll_sound_retirement(&mut self.sounds);
        if let Err(fault) = &result {
            self.cleanup_fault.get_or_insert_with(|| Arc::clone(fault));
        }
        let done = result.as_ref().is_ok_and(|done| *done);
        if since.elapsed() >= Duration::from_secs(1) {
            self.cleanup_fault
                .get_or_insert_with(|| "producer aggregate retirement deadline".into());
        }
        if let Some(fault) = &self.cleanup_fault {
            return Err(SceneSoundError::Cleanup(Arc::clone(fault)));
        }
        if done {
            for sound in &mut self.sounds {
                sound.pcm.clear();
            }
            self.retirement_done = true;
            self.retiring_since = None;
        }
        Ok(done)
    }
    /// Bounded explicit cleanup on the producer worker; output actor uses worker
    /// ownership/receipts and never runs this synchronous convenience itself.
    /// # Errors
    /// Sticky cleanup failure or overall retirement deadline, with ownership retained.
    pub fn stop(&mut self) -> Result<(), SceneSoundError> {
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            let result = self.poll_stop();
            match result {
                Ok(true) => return Ok(()),
                Err(error) if !self.retirement_pending() => return Err(error),
                _ => {}
            }
            if Instant::now() >= deadline {
                self.cleanup_fault
                    .get_or_insert_with(|| "producer aggregate retirement deadline".into());
                return Err(SceneSoundError::Cleanup(Arc::clone(
                    self.cleanup_fault.as_ref().expect("stored cleanup fault"),
                )));
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}
impl Drop for SceneSoundProducer {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}
#[cfg(test)]
#[path = "sound_producer_tests.rs"]
mod producer_tests;

#[cfg(all(test, unix))]
#[path = "sound_snapshot_tests.rs"]
mod snapshot_tests;

#[cfg(test)]
#[path = "sound_random_tests.rs"]
mod random_tests;

#[cfg(test)]
#[path = "sound_lag_tests.rs"]
mod lag_tests;

/// At most eight sources and one playback owner; conversion/mixing is host-polled.
///
/// Each source owns one FFmpeg decode worker, a looping or random source a
/// second one (its standby next start): at most sixteen FFmpeg workers, plus
/// at most two per looping source still exiting after a boundary (decision `audio/loop-boundary-last-block-swap`).
///
/// Compatibility preparation admits <=64 MiB per source and selected batch;
/// named snapshot preparation admits <=128 MiB per source and <=256 MiB selected.
/// Each decoder queues100ms and each mix buffer holds<20ms of48k stereo PCM. Input files
/// remain owned, including secure memfd assets. FFmpeg max_alloc is not a native RSS cap.
#[derive(Debug)]
pub struct SceneSoundSession {
    sounds: Vec<Sound>,
    playback: RecoveringPlayback,
    cursor: u64,
    running: bool,
    started: bool,
    prefill_frames: usize,
    stopped: bool,
    recovery_anchor: Option<(Instant, Duration)>,
    cleanup_fault: Option<Arc<str>>,
    last_position: Cell<Duration>,
}
impl SceneSoundSession {
    /// Validate all source budgets before starting decoders or native playback.
    /// # Errors
    /// Indexed invalid media, unsupported source, budget, gain or backend creation failure.
    pub fn open(
        inputs: Vec<SceneSoundInput>,
        options: PlaybackOptions,
    ) -> Result<Self, SceneSoundError> {
        Self::prepare(inputs)?.activate(options, None)
    }
    /// Validate budgets and prepare CPU-only decoders before any native playback lease.
    /// # Errors
    /// Indexed invalid media, unsupported source, aggregate limits or authored gain.
    pub fn prepare(inputs: Vec<SceneSoundInput>) -> Result<PreparedSceneSound, SceneSoundError> {
        Self::prepare_cancellable(inputs, &crate::PrepareCancel::new())
    }
    /// Prepare every source within the same overall cancellation/deadline budget.
    /// # Errors
    /// Indexed source failure, cancellation, deadline or explicit partial cleanup failure.
    /// On failure this compatibility facade drains all partial owners locally before
    /// returning. That emergency quarantine can exceed the normal deadline; run it
    /// only on a dedicated preparation worker. Managed callers should retain the
    /// guard from [`Self::prepare_owned_cancellable`] instead.
    pub fn prepare_cancellable(
        inputs: Vec<SceneSoundInput>,
        control: &crate::PrepareCancel,
    ) -> Result<PreparedSceneSound, SceneSoundError> {
        Self::prepare_owned_cancellable(inputs, control).map_err(SceneSoundPrepareFailure::finish)
    }
    /// Prepare CPU sounds while retaining every partial owner on failure.
    ///
    /// Run on a dedicated preparation/producer worker. The returned failure guard
    /// must remain there until explicit retirement; its emergency Drop may block
    /// beyond normal deadlines until actual child reaping and worker joins.
    /// # Errors
    /// Original input/source/cancellation error with an owned cleanup guard.
    /// Cleanup uncertainty is reported separately by the guard's retirement polls.
    pub fn prepare_owned_cancellable(
        inputs: Vec<SceneSoundInput>,
        control: &crate::PrepareCancel,
    ) -> Result<PreparedSceneSound, SceneSoundPrepareFailure> {
        Self::prepare_owned_with(inputs, control, AudioDecoder::open_owned_cancellable)
    }
    /// Prepare read-only, seekable Scene audio snapshots within the original budget.
    ///
    /// This named profile admits at most eight nonempty regular files, 128 MiB
    /// per source and 256 MiB across the selected batch. Every source's metadata,
    /// gain and aggregate size are checked before the first probe. The caller
    /// supplies bounded, read-only snapshot files, never a raw archive descriptor.
    /// Decoder protocol and allocation limits remain independent and unchanged.
    ///
    /// Use the same control as snapshot creation; this method never starts a new
    /// deadline. Keep preparation and any returned failure guard on the dedicated
    /// worker: emergency guard Drop can block beyond normal cleanup deadlines.
    /// # Errors
    /// Invalid count, gain, file type or encoded size; cancellation, spent shared
    /// deadline or source failure, retaining all partial owners in the guard.
    pub fn prepare_owned_snapshot_cancellable(
        inputs: Vec<SceneSoundInput>,
        control: &crate::PrepareCancel,
    ) -> Result<PreparedSceneSound, SceneSoundPrepareFailure> {
        Self::prepare_owned_profile_with(
            inputs,
            control,
            SceneSoundPreparationProfile::Snapshot,
            AudioDecoder::open_owned_cancellable,
        )
    }
    fn prepare_owned_with(
        inputs: Vec<SceneSoundInput>,
        control: &crate::PrepareCancel,
        open: impl FnMut(
            File,
            &crate::PrepareCancel,
        ) -> Result<AudioSource, crate::process::OwnedProcessFailure>,
    ) -> Result<PreparedSceneSound, SceneSoundPrepareFailure> {
        Self::prepare_owned_profile_with(
            inputs,
            control,
            SceneSoundPreparationProfile::Compatibility,
            open,
        )
    }
    fn prepare_owned_profile_with(
        inputs: Vec<SceneSoundInput>,
        control: &crate::PrepareCancel,
        profile: SceneSoundPreparationProfile,
        mut open: impl FnMut(
            File,
            &crate::PrepareCancel,
        ) -> Result<AudioSource, crate::process::OwnedProcessFailure>,
    ) -> Result<PreparedSceneSound, SceneSoundPrepareFailure> {
        let validation_started = Instant::now();
        let validate = || -> Result<(), SceneSoundError> {
            control
                .check_stage(
                    PrepareStage::Sound,
                    validation_started,
                    format_args!("owner=none"),
                )
                .map_err(|error| SceneSoundError::Source { index: 0, error })?;
            if inputs.is_empty() || inputs.len() > 8 {
                return Err(SceneSoundError::Input("requires one to eight sounds"));
            }
            let mut total = 0_u64;
            let (source_limit, selected_limit) = match profile {
                SceneSoundPreparationProfile::Compatibility => (64_u64 << 20, 64_u64 << 20),
                SceneSoundPreparationProfile::Snapshot => (128_u64 << 20, 256_u64 << 20),
            };
            for (index, input) in inputs.iter().enumerate() {
                control
                    .check_stage(
                        PrepareStage::Sound,
                        validation_started,
                        format_args!("owner=none source_index={index}"),
                    )
                    .map_err(|error| SceneSoundError::Source { index, error })?;
                valid_gain(input.volume)?;
                if input.random.is_some() && input.looping {
                    return Err(SceneSoundError::Input("random sound cannot also loop"));
                }
                let metadata = input.input.metadata().map_err(AudioError::from)?;
                let size = metadata.len();
                if matches!(profile, SceneSoundPreparationProfile::Snapshot) {
                    if !metadata.is_file() {
                        return Err(SceneSoundError::Source {
                            index,
                            error: VideoError::Unsupported("video input must be a regular file"),
                        });
                    }
                    if size == 0 {
                        return Err(SceneSoundError::Source {
                            index,
                            error: VideoError::Limit("video file size"),
                        });
                    }
                }
                if size > source_limit {
                    return Err(SceneSoundError::Input(match profile {
                        SceneSoundPreparationProfile::Compatibility => "source exceeds 64 MiB",
                        SceneSoundPreparationProfile::Snapshot => "snapshot source exceeds 128 MiB",
                    }));
                }
                total = total
                    .checked_add(size)
                    .ok_or(SceneSoundError::Input("source total overflow"))?;
            }
            if total > selected_limit {
                return Err(SceneSoundError::Input(match profile {
                    SceneSoundPreparationProfile::Compatibility => "sources exceed 64 MiB",
                    SceneSoundPreparationProfile::Snapshot => "snapshot sources exceed 256 MiB",
                }));
            }
            Ok(())
        };
        validate().map_err(SceneSoundPrepareFailure::without_owners)?;
        let mut prepared = PreparedSceneSound::new(Vec::with_capacity(inputs.len()));
        for (index, input) in inputs.into_iter().enumerate() {
            let source_started = Instant::now();
            if let Err(error) = control.check_stage(
                PrepareStage::Sound,
                source_started,
                format_args!(
                    "owner=prepared source_index={index} decoders={}",
                    prepared.sounds.as_ref().map_or(0, Vec::len)
                ),
            ) {
                return Err(prepared.into_failure(promote_source_error(index, error)));
            }
            let source = match open(input.input, control) {
                Ok(source) => source,
                Err(failure) => {
                    prepared.pending_probe = failure.pending;
                    prepared.cleanup_fault = failure.cleanup;
                    prepared.retiring_since = failure.retiring_since;
                    return Err(prepared.into_failure(promote_source_error(index, failure.error)));
                }
            };
            let AudioSource::Decoder(decoder) = source else {
                return Err(prepared.into_failure(SceneSoundError::Source {
                    index,
                    error: VideoError::Unsupported("sound contains no audio"),
                }));
            };
            let sounds = prepared.sounds.as_mut().expect("owned preparation sounds");
            sounds.push(Sound {
                decoder,
                standby: LoopStandby::default(),
                volume: input.volume,
                looping: input.looping,
                random: input.random,
                gate: None,
                pcm: VecDeque::with_capacity(1920),
                eof: false,
                first_pts: None,
                loop_frames: None,
                decoded_frames: 0,
                skip: 0,
                had_audio: false,
                #[cfg(test)]
                restart_gate: None,
            });
            let result = (|| {
                let sound = sounds.last_mut().expect("current source");
                let first = crate::prepare::first_audio(&mut sound.decoder, control)?;
                sound.decoded_frames = first.samples.len() as u64 / 2;
                sound.first_pts = Some(first.source_pts_ns);
                sound.pcm = VecDeque::from(first.samples);
                sound.had_audio = true;
                sound.measure_loop_tail(control)?;
                sound.start_standby()
            })();
            if let Err(error) = result {
                return Err(prepared.into_failure(promote_source_error(index, error)));
            }
            if let Err(error) = sounds
                .last()
                .expect("current source")
                .decoder
                .check_preparation(control, PrepareStage::Sound, source_started)
            {
                return Err(prepared.into_failure(promote_source_error(index, error)));
            }
        }
        let sounds = prepared.sounds.as_mut().expect("owned preparation sounds");
        if let Err(error) = install_playlists(sounds) {
            return Err(prepared.into_failure(error));
        }
        Ok(prepared)
    }
    /// Observe the native generation and the current (possibly recovering) media position.
    pub fn snapshot(&self) -> SceneSoundSnapshot {
        let playback = self.playback.snapshot();
        SceneSoundSnapshot {
            media_position: self.position(),
            recovering: self.playback.recovering || self.recovery_anchor.is_some(),
            active_streams: if self.stopped {
                0
            } else {
                self.sounds
                    .iter()
                    .filter(|s| !s.eof || !s.pcm.is_empty())
                    .count()
            },
            playback,
        }
    }
    fn position(&self) -> Duration {
        if !self.running {
            return self.last_position.get();
        }
        let position = if let Some((at, anchor)) = self.recovery_anchor {
            if self.running {
                anchor + at.elapsed()
            } else {
                anchor
            }
        } else {
            self.playback
                .snapshot()
                .played
                .unwrap_or(self.last_position.get())
        };
        let position = position.max(self.last_position.get());
        self.last_position.set(position);
        position
    }
    /// Mix up to32 ten-millisecond blocks without waiting for source data or queue space.
    /// # Errors
    /// Indexed decode failures or sticky retirement failure. Operational output faults retry.
    pub fn tick(&mut self) -> Result<(), SceneSoundError> {
        if self.stopped {
            return Ok(());
        }
        if let Some(f) = &self.cleanup_fault {
            return Err(SceneSoundError::Cleanup(Arc::clone(f)));
        }
        if self.playback.snapshot().state == PlaybackState::Failed && !self.playback.recovering {
            self.recovery_anchor = Some((Instant::now(), self.position()));
            self.playback.begin();
        }
        if self.playback.recovering {
            let ready = match poll_sound_retirement(&mut self.sounds) {
                Ok(ready) => ready,
                Err(fault) => {
                    self.cleanup_fault = Some(Arc::clone(&fault));
                    let _ = self.playback.poll_retire();
                    return Err(SceneSoundError::Cleanup(fault));
                }
            };
            let recovery = self
                .playback
                .poll_recovery(Instant::now(), ready && self.running);
            match recovery {
                Err(error) => {
                    let fault: Arc<str> = error.to_string().into();
                    self.cleanup_fault = Some(Arc::clone(&fault));
                    return Err(SceneSoundError::Cleanup(fault));
                }
                Ok(RecoveryStep::Waiting) => return Ok(()),
                Ok(RecoveryStep::Reopened) => {
                    self.cursor = saturating_frames(self.position());
                    for (index, sound) in self.sounds.iter_mut().enumerate() {
                        sound
                            .resume(self.cursor)
                            .map_err(|error| SceneSoundError::Source { index, error })?;
                    }
                    self.started = false;
                    self.prefill_frames = 0;
                }
            }
        }
        if self.recovery_anchor.is_some() && !self.playback.has_submitted() {
            let target = checked_media_frames(self.position())?;
            let skip = target.saturating_sub(self.cursor);
            for sound in &mut self.sounds {
                sound.discard_frames(skip)?;
            }
            self.cursor = target;
        }
        for _ in 0..32 {
            for index in 0..self.sounds.len() {
                if let Err(error) = self.sounds[index].fill() {
                    if matches!(error, VideoError::Cleanup(_)) {
                        let fault: Arc<str> = error.to_string().into();
                        self.cleanup_fault = Some(Arc::clone(&fault));
                        let _ = self.playback.poll_retire();
                        return Err(SceneSoundError::Cleanup(fault));
                    }
                    return Err(promote_source_error(index, error));
                }
            }
            if self.sounds.iter().any(|s| !s.eof && s.pcm.len() < 960) {
                break;
            }
            let frames = self
                .sounds
                .iter()
                .map(|s| s.pcm.len() / 2)
                .max()
                .unwrap_or(0)
                .min(480);
            let frames = if frames == 0 { 480 } else { frames };
            let mut mixed = vec![0_f32; frames * 2];
            for sound in &self.sounds {
                mix_add(&mut mixed, sound.pcm.iter().copied(), sound.volume);
            }
            for sample in &mut mixed {
                *sample = sample.clamp(-1., 1.);
            }
            if !self.playback.has_submitted()
                && self.playback.snapshot().state == PlaybackState::Connecting
            {
                break;
            }
            match self.playback.submit(&mixed, frame_time(self.cursor)) {
                Ok(SubmitStatus::Full) => break,
                Ok(SubmitStatus::Accepted) => {}
                Err(AudioError::Backend(_) | AudioError::Timeout(_) | AudioError::Io(_)) => {
                    self.recovery_anchor = Some((Instant::now(), self.position()));
                    self.playback.begin();
                    return Ok(());
                }
                Err(error) => return Err(error.into()),
            }
            for sound in &mut self.sounds {
                let count = mixed.len().min(sound.pcm.len());
                sound.pcm.drain(..count);
            }
            self.cursor += frames as u64;
            self.prefill_frames = self.prefill_frames.saturating_add(frames);
        }
        self.start_if_prefilled();
        let snapshot = self.playback.snapshot();
        if snapshot.state == PlaybackState::Playing && snapshot.played.is_some() {
            let _ = self.position();
            self.recovery_anchor = None;
            self.playback.confirm_healthy(Instant::now());
        }
        Ok(())
    }
    /// Enqueue a normalized scene position; old PCM retires before a new native owner.
    /// # Errors
    /// A stopped session or sticky cleanup failure.
    pub fn seek_to_media(&mut self, position: Duration) -> Result<(), SceneSoundError> {
        checked_media_frames(position)?;
        if let Some(fault) = &self.cleanup_fault {
            return Err(SceneSoundError::Cleanup(Arc::clone(fault)));
        }
        if self.stopped {
            return Err(SceneSoundError::Input("seek on stopped scene sounds"));
        }
        self.last_position.set(position);
        self.recovery_anchor = Some((Instant::now(), position));
        self.playback.begin();
        for sound in &mut self.sounds {
            sound.pcm.clear();
        }
        Ok(())
    }
    /// Set a stable source index's linear gain.
    pub fn set_sound_volume(&mut self, index: usize, volume: f32) -> Result<(), SceneSoundError> {
        valid_gain(volume)?;
        self.sounds
            .get_mut(index)
            .ok_or(SceneSoundError::Input("sound index"))?
            .volume = volume;
        Ok(())
    }
    /// Change looping for a stable source index; finished sources remain finished.
    pub fn set_sound_looping(
        &mut self,
        index: usize,
        looping: bool,
    ) -> Result<(), SceneSoundError> {
        self.sounds
            .get_mut(index)
            .ok_or(SceneSoundError::Input("sound index"))?
            .looping = looping;
        Ok(())
    }
    pub fn set_volume(&self, volume: f32) -> Result<(), AudioError> {
        self.playback.set_volume(volume)
    }
    pub fn set_muted(&self, muted: bool) {
        self.playback.set_muted(muted);
    }
    pub fn pause(&mut self) {
        let position = self.position();
        self.running = false;
        if self.recovery_anchor.is_some() {
            self.recovery_anchor = Some((Instant::now(), position));
        }
        self.playback.pause();
    }
    pub fn start(&mut self) {
        self.running = true;
        if let Some((_, anchor)) = self.recovery_anchor {
            self.recovery_anchor = Some((Instant::now(), anchor));
        }
        if self.started {
            self.playback.start();
        } else {
            self.start_if_prefilled();
        }
    }
    fn start_if_prefilled(&mut self) {
        if self.running
            && !self.stopped
            && !self.playback.recovering
            && self.cleanup_fault.is_none()
            && !self.started
            && self.prefill_frames >= 4800
        {
            self.playback.start();
            self.started = true;
        }
    }
    /// Attempt every decoder/native retirement; real cleanup failures remain sticky.
    pub fn stop(&mut self) -> Result<(), SceneSoundError> {
        self.stopped = true;
        let mut failure = None;
        for sound in &mut self.sounds {
            if let Err(error) = sound.decoder.stop() {
                failure.get_or_insert(error.to_string());
            }
            if let Err(error) = sound.standby.stop() {
                failure.get_or_insert(error.to_string());
            }
            sound.pcm.clear();
        }
        if let Err(error) = self.playback.retire() {
            failure.get_or_insert(error.to_string());
        }
        if let Some(error) = failure {
            self.cleanup_fault.get_or_insert(error.into());
        }
        if let Some(fault) = &self.cleanup_fault {
            return Err(SceneSoundError::Cleanup(Arc::clone(fault)));
        }
        Ok(())
    }
}
impl Drop for SceneSoundSession {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}
fn promote_source_error(index: usize, error: VideoError) -> SceneSoundError {
    match error {
        VideoError::Cleanup(fault) => SceneSoundError::Cleanup(fault),
        error => SceneSoundError::Source { index, error },
    }
}

fn valid_gain(gain: f32) -> Result<(), SceneSoundError> {
    if !gain.is_finite() || !(0.0..=4.0).contains(&gain) {
        return Err(SceneSoundError::Input("gain must be finite in [0,4]"));
    }
    Ok(())
}
fn mix_add(output: &mut [f32], input: impl Iterator<Item = f32>, gain: f32) {
    for (out, sample) in output.iter_mut().zip(input) {
        *out += sample * gain;
    }
}
fn checked_media_frames(time: Duration) -> Result<u64, SceneSoundError> {
    checked_frames(time).ok_or(SceneSoundError::Input("media sample position overflow"))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stereo_mix_gain_and_clipping() {
        let mut out = [0.; 4];
        mix_add(&mut out, [0.8, -0.8, 0.4, -0.4].into_iter(), 0.5);
        mix_add(&mut out, [0.8, -0.8, 0.4, -0.4].into_iter(), 1.);
        for x in &mut out {
            *x = x.clamp(-1., 1.);
        }
        assert_eq!(out, [1., -1., 0.6, -0.6]);
    }
    #[test]
    fn public_seek_numeric_boundary() {
        assert!(checked_media_frames(Duration::MAX).is_err());
        assert_eq!(
            checked_media_frames(Duration::from_secs(604800 * 100)).unwrap(),
            604800 * 100 * 48000
        );
    }
    #[test]
    fn reject_invalid_gain() {
        for v in [f32::NAN, f32::INFINITY, -1., 4.1] {
            assert!(valid_gain(v).is_err());
        }
    }
}

#[cfg(test)]
mod owner_tests {
    use super::*;
    fn sound(decoder: AudioDecoder) -> Sound {
        Sound {
            decoder,
            standby: LoopStandby::default(),
            volume: 1.,
            looping: false,
            random: None,
            gate: None,
            pcm: VecDeque::new(),
            eof: false,
            first_pts: None,
            loop_frames: None,
            decoded_frames: 0,
            skip: 0,
            had_audio: false,
            #[cfg(test)]
            restart_gate: None,
        }
    }
    #[test]
    fn long_nonzero_resume_catches_up_with_sub_queue_window_service() {
        let root = std::env::temp_dir().join(format!("wlr-sound-cadence-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("long.mp3");
        assert!(
            std::process::Command::new("/usr/bin/ffmpeg")
                .args([
                    "-nostdin",
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=frequency=750:sample_rate=48000:duration=120",
                    "-c:a",
                    "libmp3lame",
                    "-n",
                ])
                .arg(&path)
                .status()
                .unwrap()
                .success()
        );
        let AudioSource::Decoder(decoder) = AudioDecoder::open(File::open(&path).unwrap()).unwrap()
        else {
            panic!("missing audio")
        };
        let mut voice = sound(decoder);
        voice.first_pts = Some(voice.decoder.info().header_start_ns.unwrap_or(0));
        voice.loop_frames = Some(120 * 48000);
        voice.resume(84 * 48000).unwrap();
        // Model a one-second seek/startup deficit at a long, nonzero scene epoch.
        // Readiness comes from the real FFmpeg producer's Full payload event, not sleeps.
        voice.discard_frames(48000).unwrap();
        let mut accepted = voice.decoder.wait_payload_full_after(10);
        for _ in 0..3 {
            voice.discard_frames(4800).unwrap(); //100ms service, equal to queue capacity.
            voice.fill().unwrap();
            assert!(voice.pcm.is_empty());
            assert!(voice.skip > 0);
            accepted = voice.decoder.wait_payload_full_after(accepted + 10);
        }
        // At34ms, each full100ms producer window can retire more debt than time adds.
        // Use precisely the production discard/fill methods on the same real decoder.
        for _ in 0..80 {
            voice.discard_frames(1632).unwrap();
            voice.fill().unwrap();
            if voice.pcm.len() >= 960 {
                break;
            }
            accepted = voice.decoder.wait_payload_full_after(accepted + 10);
        }
        assert_eq!(voice.skip, 0);
        assert!(
            voice.pcm.len() >= 960,
            "34ms service must reach current PCM"
        );
        assert!(voice.pcm.iter().any(|sample| sample.abs() > 0.01));
        voice.decoder.stop().unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn retirement_failure_blocks_reopen_even_after_other_pending_worker_finishes() {
        let (pending, release) = crate::audio::timeout_decoder();
        let mut sounds = [
            sound(pending),
            sound(crate::audio::cleanup_failed_decoder()),
        ];
        // An actual pending worker cannot turn the fatal owner into successful all-ready.
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            match poll_sound_retirement(&mut sounds) {
                Err(_) => break,
                Ok(false) => {
                    assert!(Instant::now() < deadline);
                    std::thread::yield_now();
                }
                Ok(true) => panic!("pending gate cannot retire successfully"),
            }
        }
        release.send(()).unwrap();
        sounds[0].decoder.stop().unwrap();
        assert!(poll_sound_retirement(&mut sounds).is_err());
    }
    #[test]
    fn preparations_are_send_and_budgets_precede_native_activation() {
        fn send<T: Send>() {}
        send::<PreparedSceneSound>();
        send::<crate::PreparedVideoAudio>();
        let inputs = (0..9)
            .map(|_| SceneSoundInput {
                input: File::open("/dev/null").unwrap(),
                looping: false,
                volume: 1.,
                random: None,
            })
            .collect();
        assert!(matches!(
            SceneSoundSession::prepare(inputs),
            Err(SceneSoundError::Input(_))
        ));
    }
}

#[cfg(test)]
mod tail_tests {
    use super::*;
    #[test]
    fn looping_formats_measure_actual_tail_and_seek_many_cycles_without_prefix_scan() {
        let root = std::env::temp_dir().join(format!("wlr-sound-tail-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        for (extension, codec) in [
            ("wav", "pcm_s16le"),
            ("mp3", "libmp3lame"),
            ("ogg", "libvorbis"),
            ("flac", "flac"),
        ] {
            let path = root.join(format!("tone.{extension}"));
            assert!(
                std::process::Command::new("/usr/bin/ffmpeg")
                    .args([
                        "-nostdin",
                        "-v",
                        "error",
                        "-f",
                        "lavfi",
                        "-i",
                        "aevalsrc='if(lt(t,0.1),0.05*sin(2*PI*750*t),if(lt(t,0.2),0.25*sin(2*PI*1500*t),0.1*sin(2*PI*3000*t)))':s=44100:d=0.3",
                        "-c:a",
                        codec,
                        "-n"
                    ])
                    .arg(&path)
                    .status()
                    .unwrap()
                    .success()
            );
            // Sequential full decode is independent of the cached tail/seek path.
            let AudioSource::Decoder(mut sequential) =
                AudioDecoder::open(File::open(&path).unwrap()).unwrap()
            else {
                panic!("missing reference audio")
            };
            let mut reference = Vec::new();
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                match sequential.poll_block().unwrap() {
                    AudioPoll::Block(block) => reference.extend(block.samples),
                    AudioPoll::Eof => break,
                    AudioPoll::Pending => std::thread::yield_now(),
                };
                assert!(Instant::now() < deadline);
            }
            let mut prepared = SceneSoundSession::prepare(vec![SceneSoundInput {
                input: File::open(path).unwrap(),
                looping: true,
                volume: 2.,
                random: None,
            }])
            .unwrap();
            let sound = &mut prepared.sounds.as_mut().unwrap()[0];
            let duration = sound
                .loop_frames
                .expect("actual bounded tail must establish duration");
            assert_eq!(
                duration,
                reference.len() as u64 / 2,
                "{extension}: tail span must equal independent full decoded frame count"
            );
            let first = sound.first_pts.unwrap();
            sound.decoder.stop().unwrap();
            sound.resume(duration * 10000 + duration / 2).unwrap();
            assert_eq!(sound.skip, 0);
            let deadline = Instant::now() + Duration::from_secs(2);
            while sound.pcm.len() < 960 {
                sound.fill().unwrap();
                assert!(Instant::now() < deadline, "{extension} prefix scan");
                std::thread::yield_now();
            }
            assert_eq!(sound.first_pts, Some(first));
            let actual = sound.pcm.iter().copied().collect::<Vec<_>>();
            let offset = (duration / 2) as usize;
            let start = 64;
            let count = 400;
            let rms = |samples: &[f32]| {
                (samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32).sqrt()
            };
            let actual_marker = (start..start + count)
                .map(|i| actual[i * 2])
                .collect::<Vec<_>>();
            let expected_marker = (start..start + count)
                .map(|i| reference[(offset + i) * 2])
                .collect::<Vec<_>>();
            let ratio = rms(&actual_marker) / rms(&expected_marker);
            assert!(
                (0.98..=1.02).contains(&ratio),
                "{extension} marker amplitude ratio={ratio}"
            );
            let best = (-2_i32..=2)
                .map(|shift| {
                    let expected = (start..start + count)
                        .map(|i| reference[((offset + i) as i64 + i64::from(shift)) as usize * 2])
                        .collect::<Vec<_>>();
                    let dot = actual_marker
                        .iter()
                        .zip(&expected)
                        .map(|(a, b)| a * b)
                        .sum::<f32>();
                    dot / (actual_marker.iter().map(|s| s * s).sum::<f32>()
                        * expected.iter().map(|s| s * s).sum::<f32>())
                    .sqrt()
                })
                .fold(-1_f32, f32::max);
            assert!(
                best > 0.98,
                "{extension} wrong phase marker correlation={best}"
            );
            prepared.stop().unwrap();
        }
        std::fs::remove_dir_all(root).unwrap();
    }
}
