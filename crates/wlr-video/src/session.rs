//! One persistent audio-master timeline for video frames and decoded PCM.
use crate::audio::LoopStandby;
use crate::frame::FrameUnavailable;
use crate::recovery::{RecoveringPlayback, RecoveryStep};
use crate::{
    AudioBlock, AudioDecoder, AudioPoll, AudioSource, MediaFrame, VideoDecodePolicy, VideoDecoder,
    VideoError, VideoFallbackReason, VideoFrame, VideoOutput,
};
use std::{
    collections::VecDeque,
    fs::File,
    ops::Bound,
    time::{Duration, Instant},
};
use wlr_audio::frames::{checked_frames, frame_time, saturating_frames};
use wlr_audio::{PlaybackOptions, PlaybackSnapshot, PlaybackState, SubmitStatus};

/// Delay before the first audio return after entering video-only fallback.
const AUDIO_RETURN_FIRST_DELAY: Duration = Duration::from_secs(2);
/// Maximum delay before trying to restore audio from video-only fallback.
const AUDIO_RETURN_MAX_DELAY: Duration = Duration::from_secs(60);
/// Time after a confirmed audio return before the next fallback resets the backoff.
const AUDIO_RETURN_HEALTHY: Duration = Duration::from_secs(60);

/// First accepted recovery PCM submission, exposed only for actual pipeline tests.
/// A zero `consumed_frames` denotes padding, even when a future source block is held.
#[cfg(feature = "test-support")]
#[derive(Debug, Clone, Copy)]
pub struct RecoverySubmitSnapshot {
    pub before: Instant,
    pub after: Instant,
    pub media_pts: Duration,
    pub target: Duration,
    pub source_pts_ns: Option<i64>,
    pub block_used_frames: usize,
    pub consumed_frames: usize,
    pub submitted_frames: usize,
    pub epoch_frames: i128,
}
/// Audio absence does not silently create a successful playback session.
#[derive(Debug)]
pub enum VideoAudioOpen {
    NoAudio,
    Session(Box<VideoAudioSession>),
}
/// Decode, timing and actual playback failures remain distinct.
#[derive(Debug, thiserror::Error)]
pub enum VideoAudioError {
    /// Sticky session retirement failure; automatic video fallback is forbidden.
    #[error("video/audio cleanup: {0}")]
    Cleanup(std::sync::Arc<str>),
    /// Owned video/audio decoder failed.
    #[error(transparent)]
    Decode(#[from] VideoError),
    /// Audio device, timeline or PCM submission failed.
    #[error(transparent)]
    Audio(#[from] wlr_audio::AudioError),
}

/// Longest wait of the picture for a stream that ran dry (decision
/// `audio/stall-degradation-wallclock`).
const STARVATION_BOUND: Duration = Duration::from_millis(500);

fn audio_return_retryable(error: &VideoAudioError) -> bool {
    use wlr_audio::AudioError;
    matches!(
        error,
        VideoAudioError::Decode(
            VideoError::Timeout(_)
                | VideoError::Backend(..)
                | VideoError::Unreadable(_)
                | VideoError::Undecodable(_)
                | VideoError::Io(_)
        ) | VideoAudioError::Audio(
            AudioError::Backend(_) | AudioError::Timeout(_) | AudioError::Io(_)
        )
    )
}

fn audio_return_delay(attempts: u32) -> Duration {
    AUDIO_RETURN_FIRST_DELAY
        .saturating_mul(2_u32.saturating_pow(attempts))
        .min(AUDIO_RETURN_MAX_DELAY)
}

/// Prepared decoders, movable to the host after an authorized output lease.
#[derive(Debug)]
pub struct PreparedVideoAudio {
    video: Option<VideoDecoder>,
    audio: Option<AudioDecoder>,
    cleanup_fault: Option<std::sync::Arc<str>>,
    first_frame: Option<MediaFrame>,
    first_block: Option<AudioBlock>,
}
impl PreparedVideoAudio {
    /// Create native playback only after preparation and group/lease authorization.
    /// # Errors
    /// Invalid playback policy or worker creation failure.
    pub fn activate(
        &mut self,
        options: PlaybackOptions,
        group: Option<String>,
    ) -> Result<VideoAudioSession, VideoAudioError> {
        self.activate_with(|| {
            RecoveringPlayback::new_grouped(
                options,
                group,
                crate::recovery::Stream {
                    buffer: wlr_audio::BufferRequest::CONTINUOUS,
                    underrun: wlr_audio::UnderrunPolicy::Hold,
                },
            )
        })
    }
    fn activate_with(
        &mut self,
        playback: impl FnOnce() -> Result<RecoveringPlayback, wlr_audio::AudioError>,
    ) -> Result<VideoAudioSession, VideoAudioError> {
        if let Some(fault) = &self.cleanup_fault {
            return Err(VideoAudioError::Cleanup(std::sync::Arc::clone(fault)));
        }
        let video = self.video.as_ref().ok_or(VideoError::Protocol(
            "prepared video already activated/retired",
        ))?;
        let audio = self.audio.as_ref().ok_or(VideoError::Protocol(
            "prepared audio already activated/retired",
        ))?;
        let first_video = self
            .first_frame
            .as_ref()
            .ok_or(VideoError::Protocol("missing prepared video frame"))?
            .source_pts();
        let first_audio = self
            .first_block
            .as_ref()
            .ok_or(VideoError::Protocol("missing prepared audio block"))?
            .source_pts_ns;
        let video_start = first_video;
        let audio_start = first_audio;
        let origin = video_start.min(audio_start);
        let header_end = |start: i64, duration: Duration| {
            i128::from(start) + duration.as_nanos() as i128 - i128::from(origin)
        };
        let hinted_end = match (video.info().stream_duration, audio.info().source_duration) {
            (Some(v), Some(a)) => Some(header_end(video_start, v).max(header_end(audio_start, a))),
            _ => video.info().duration.map(|d| d.as_nanos() as i128),
        };
        let period_hint = hinted_end
            .and_then(|ns| u64::try_from((ns * 48000 + 999_999_999) / 1_000_000_000).ok())
            .filter(|frames| *frames > 0);
        let frame_ref = self
            .first_frame
            .as_ref()
            .expect("validated first video frame");
        let mapped_pts = frame_time(source_frame(frame_ref.source_pts(), origin)?);
        let video_end = checked_media_frames(
            mapped_pts
                .checked_add(frame_ref.duration())
                .ok_or(VideoError::Limit("prepared video end"))?,
        )?;
        let block_ref = self
            .first_block
            .as_ref()
            .expect("validated first audio block");
        let audio_end = source_frame(block_ref.source_pts_ns, origin)?
            .checked_add(block_ref.samples.len() as u64 / 2)
            .ok_or(VideoError::Limit("prepared audio end"))?;
        let playback = playback()?;
        let mut frame = self
            .first_frame
            .take()
            .expect("validated first video frame");
        frame.set_pts(mapped_pts);
        let frame_bytes = frame.byte_len();
        let block = self
            .first_block
            .take()
            .expect("validated first audio block");
        let mut session = VideoAudioSession {
            video: self.video.take().expect("validated prepared video"),
            audio: self.audio.take().expect("validated prepared audio"),
            standby: LoopStandby::default(),
            playback,
            frames: VecDeque::from([frame]),
            frame_bytes,
            block: Some(block),
            block_used: 0,
            video_eof: false,
            audio_eof: false,
            first_video: Some(first_video),
            first_audio: Some(first_audio),
            origin: Some(origin),
            video_end,
            audio_end,
            cursor: 0,
            epoch: 0,
            loop_base: 0,
            source_anchor: None,
            #[cfg(feature = "test-support")]
            next_resync_fault: None,
            #[cfg(feature = "test-support")]
            next_resync_delay: None,
            #[cfg(feature = "test-support")]
            recovery_submit: None,
            cycle: None,
            running: true,
            stopped: false,
            started: false,
            last_clock: Duration::ZERO,
            starved: None,
            standing: None,
            fallback: None,
            audio_return: AudioReturn::default(),
            retirement_fault: None,
            audio_recovering: false,
            resync_pending: false,
            resync_started: false,
            video_retiring: false,
            period_hint,
            audio_cycle: None,
            video_tail: true,
            audio_tail: true,
            handed_over: false,
            tempo: crate::session_tempo::SessionTempo::default(),
        };
        // The next cycle decodes ahead from the lead before its end (the
        // header duration until a cycle is measured); a failure drops the
        // session, whose `stop` retires every owner.
        let position = session.audio_end;
        let hint = session.audio.length_hint_frames();
        session.standby.keep(&session.audio, position, hint)?;
        Ok(session)
    }
    /// Explicitly retire all CPU owners; cleanup failures remain sticky and observable.
    /// # Errors
    /// Any decoder join/process retirement failure; every owned decoder is attempted.
    pub fn poll_stop(&mut self) -> Result<bool, VideoAudioError> {
        let video = self
            .video
            .as_mut()
            .map(VideoDecoder::poll_stop)
            .unwrap_or(Ok(true));
        let audio = self
            .audio
            .as_mut()
            .map(AudioDecoder::poll_stop)
            .unwrap_or(Ok(true));
        let ready = video.as_ref().is_ok_and(|v| *v) && audio.as_ref().is_ok_and(|v| *v);
        for result in [video, audio] {
            if let Err(error) = result {
                self.cleanup_fault
                    .get_or_insert_with(|| error.to_string().into());
            }
        }
        self.first_frame = None;
        self.first_block = None;
        if let Some(fault) = &self.cleanup_fault {
            return Err(VideoAudioError::Cleanup(std::sync::Arc::clone(fault)));
        }
        if ready {
            self.video = None;
            self.audio = None;
        }
        Ok(ready)
    }
    pub fn stop(&mut self) -> Result<(), VideoAudioError> {
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            let _ = self.poll_stop();
            let pending = self
                .video
                .as_ref()
                .is_some_and(VideoDecoder::retirement_pending)
                || self
                    .audio
                    .as_ref()
                    .is_some_and(AudioDecoder::retirement_pending);
            if !pending {
                break;
            }
            if Instant::now() >= deadline {
                self.cleanup_fault
                    .get_or_insert_with(|| "prepared media retirement deadline".into());
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        self.poll_stop().map(|_| ())
    }
}
impl Drop for PreparedVideoAudio {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

#[derive(Debug, Default)]
struct AudioReturn {
    at: Option<Instant>,
    attempts: u32,
    permanent: bool,
    /// Set on confirmed playback and consumed when the next return is scheduled.
    returned_at: Option<Instant>,
}

/// A single audio stream, two bounded decoders and one continuous looping timeline.
///
/// Each loop spans the earliest source start through the latest actual decoded end.
/// Short audio is padded with silence; short video holds its last presented frame.
/// Video frames returned by `tick` carry absolute session `pts`. Source PTS is retained.
/// Decoder PCM read-ahead is 100 ms plus one held 10 ms block. Playback separately
/// bounds application and server queues to 250 ms each. Staged video is <=64 MiB/64
/// frames, in addition to VideoDecoder's own bounded queue. No callback waits on decode.
#[derive(Debug)]
pub struct VideoAudioSession {
    video: VideoDecoder,
    audio: AudioDecoder,
    /// The next loop cycle's audio, decoding ahead from the first frame since
    /// the current cycle started. A seek or recovery keeps it: whatever position
    /// the current decoder resumes, the next cycle still starts at the first frame.
    standby: LoopStandby,
    playback: RecoveringPlayback,
    frames: VecDeque<MediaFrame>,
    frame_bytes: usize,
    block: Option<AudioBlock>,
    block_used: usize,
    video_eof: bool,
    audio_eof: bool,
    first_video: Option<i64>,
    first_audio: Option<i64>,
    origin: Option<i64>,
    video_end: u64,
    audio_end: u64,
    cursor: u64,
    epoch: i128,
    loop_base: i128,
    source_anchor: Option<(Duration, i64)>,
    #[cfg(feature = "test-support")]
    next_resync_fault: Option<crate::AudioTestFault>,
    #[cfg(feature = "test-support")]
    next_resync_delay: Option<Duration>,
    #[cfg(feature = "test-support")]
    recovery_submit: Option<RecoverySubmitSnapshot>,
    cycle: Option<u64>,
    running: bool,
    stopped: bool,
    started: bool,
    last_clock: Duration,
    /// Since when this host has seen the stream dry.
    starved: Option<Instant>,
    /// Audible position of the running stream and since when it stands there.
    standing: Option<(Duration, Instant)>,
    fallback: Option<(Instant, Duration)>,
    audio_return: AudioReturn,
    retirement_fault: Option<std::sync::Arc<str>>,
    audio_recovering: bool,
    resync_pending: bool,
    resync_started: bool,
    video_retiring: bool,
    period_hint: Option<u64>,
    /// Audio frames of a cycle from the media origin, measured at the first
    /// boundary that ended on the audio EOF (decision `audio/loop-boundary-last-block-swap`).
    audio_cycle: Option<u64>,
    /// Since its last seek each stream has delivered something, so its end in this cycle
    /// is known. A seek behind the last frame or block of a stream delivers nothing.
    video_tail: bool,
    audio_tail: bool,
    /// The audio of this cycle already continued on the standby at its last
    /// block ([`LoopStandby::hand_over`]); the boundary only resets state.
    handed_over: bool,
    /// Playback rate: stretches the PCM before submission and maps the
    /// audible output frame back to media.
    tempo: crate::session_tempo::SessionTempo,
}
impl VideoAudioSession {
    /// Open one retained regular media file and start a corked audio-master session.
    /// # Errors
    /// Invalid media, unsupported audio/video semantics, worker or playback failures.
    pub fn open(input: File, options: PlaybackOptions) -> Result<VideoAudioOpen, VideoAudioError> {
        Self::open_with_output(input, options, VideoOutput::RgbaSrgb)
    }
    /// `open` with an explicit video output preference; ineligible streams stay RGBA.
    /// # Errors
    /// Same as `open`.
    pub fn open_with_output(
        input: File,
        options: PlaybackOptions,
        output: VideoOutput,
    ) -> Result<VideoAudioOpen, VideoAudioError> {
        Self::open_with_output_and_policy(input, options, output, VideoDecodePolicy::Software)
    }

    /// Opens an audio-master session with a caller-selected video decode policy.
    ///
    /// # Errors
    /// Invalid media, unsupported semantics or worker or playback failure.
    pub fn open_with_output_and_policy(
        input: File,
        options: PlaybackOptions,
        output: VideoOutput,
        policy: VideoDecodePolicy,
    ) -> Result<VideoAudioOpen, VideoAudioError> {
        let control = crate::PrepareCancel::new();
        let Some(mut prepared) =
            Self::prepare_cancellable_with_output_and_policy(input, &control, output, policy)?
        else {
            return Ok(VideoAudioOpen::NoAudio);
        };
        Ok(VideoAudioOpen::Session(Box::new(
            prepared.activate(options, None)?,
        )))
    }
    /// Probe/open CPU-only decoders without connecting to any audio server.
    /// # Errors
    /// Invalid media, unsupported source semantics or decoder worker creation failure.
    pub fn prepare(input: File) -> Result<Option<PreparedVideoAudio>, VideoAudioError> {
        Self::prepare_cancellable(input, &crate::PrepareCancel::new())
    }
    /// Prepare within one shared budget and cancellation owner.
    /// # Errors
    /// Cancellation/timeout/source failure; partial owners are explicitly retired first.
    pub fn prepare_cancellable(
        input: File,
        control: &crate::PrepareCancel,
    ) -> Result<Option<PreparedVideoAudio>, VideoAudioError> {
        Self::prepare_cancellable_with_output(input, control, VideoOutput::RgbaSrgb)
    }
    /// `prepare_cancellable` with an explicit video output preference. The decoder
    /// keeps RGBA for streams outside the 4:2:0 profile; frames declare their format.
    /// # Errors
    /// Same as `prepare_cancellable`.
    pub fn prepare_cancellable_with_output(
        input: File,
        control: &crate::PrepareCancel,
        output: VideoOutput,
    ) -> Result<Option<PreparedVideoAudio>, VideoAudioError> {
        Self::prepare_cancellable_with_output_and_policy(
            input,
            control,
            output,
            VideoDecodePolicy::Software,
        )
    }

    /// Prepares video with the given decode policy and audio without opening a playback device.
    ///
    /// # Errors
    /// Same as [`Self::prepare_cancellable`].
    pub fn prepare_cancellable_with_output_and_policy(
        input: File,
        control: &crate::PrepareCancel,
        output: VideoOutput,
        policy: VideoDecodePolicy,
    ) -> Result<Option<PreparedVideoAudio>, VideoAudioError> {
        control.check(crate::PrepareStage::Probe)?;
        let AudioSource::Decoder(audio) =
            AudioDecoder::open_cancellable(input.try_clone().map_err(VideoError::from)?, control)
                .map_err(promote_source_error)?
        else {
            return Ok(None);
        };
        let video = match VideoDecoder::open_cancellable_with_output(input, control, policy, output)
        {
            Ok(video) => video,
            Err(error) => {
                let mut audio = audio;
                if let Err(cleanup) = audio.stop() {
                    return Err(VideoAudioError::Cleanup(cleanup.to_string().into()));
                }
                return Err(promote_source_error(error));
            }
        };
        let mut prepared = PreparedVideoAudio {
            video: Some(video),
            audio: Some(audio),
            cleanup_fault: None,
            first_frame: None,
            first_block: None,
        };
        let initial = (|| {
            let frame = crate::prepare::first_video(prepared.video.as_mut().unwrap(), control)?;
            let block = crate::prepare::first_audio(prepared.audio.as_mut().unwrap(), control)?;
            Ok::<_, VideoError>((frame, block))
        })();
        match initial {
            Ok((frame, block)) => {
                prepared.first_frame = Some(frame);
                prepared.first_block = Some(block);
                Ok(Some(prepared))
            }
            Err(error) => {
                prepared.stop()?;
                Err(promote_source_error(error))
            }
        }
    }
    /// Inject an actual owned audio-worker fault before the first session tick.
    ///
    /// Available only with the opt-in `test-support` feature. The original decoder is
    /// retired first; video, playback and timeline owners remain intact for integration
    /// tests to exercise the real host error/fallback path.
    /// # Errors
    /// Rejects an active/stopped/fallback session, real retirement failure, or inability
    /// to create/finish the replacement fault worker within the bounded deadline.
    #[cfg(feature = "test-support")]
    pub fn inject_audio_test_fault(
        &mut self,
        fault: crate::AudioTestFault,
    ) -> Result<(), VideoAudioError> {
        if self.started || self.cursor != 0 || self.fallback.is_some() || self.stopped {
            return Err(VideoError::Protocol(
                "audio fault injection requires a session before its first tick",
            )
            .into());
        }
        self.audio.inject_test_fault(fault)?;
        self.block = None;
        self.block_used = 0;
        Ok(())
    }
    /// Inject a one-shot actual decoder-worker fault after the next resync seek.
    /// # Errors
    /// Stopped session or sticky cleanup failure. Available only with `test-support`.
    #[cfg(feature = "test-support")]
    pub fn inject_next_resync_audio_test_fault(
        &mut self,
        fault: crate::AudioTestFault,
    ) -> Result<(), VideoAudioError> {
        if let Some(fault) = &self.retirement_fault {
            return Err(VideoAudioError::Cleanup(std::sync::Arc::clone(fault)));
        }
        if self.stopped {
            return Err(VideoError::Protocol("fault injection on stopped session").into());
        }
        self.next_resync_fault = Some(fault);
        Ok(())
    }
    /// Delay delivery of actual decoded seek PCM while the host clock keeps advancing.
    /// The real FFmpeg/worker still fills its bounded queue; cancellation bypasses the gate.
    /// # Errors
    /// Delay exceeds one second, stopped session or sticky cleanup failure.
    #[cfg(feature = "test-support")]
    pub fn inject_next_resync_audio_delay(
        &mut self,
        delay: Duration,
    ) -> Result<(), VideoAudioError> {
        if delay > Duration::from_secs(1) {
            return Err(VideoError::Limit("test resync audio delay").into());
        }
        if let Some(fault) = &self.retirement_fault {
            return Err(VideoAudioError::Cleanup(std::sync::Arc::clone(fault)));
        }
        if self.stopped {
            return Err(VideoError::Protocol("delay injection on stopped session").into());
        }
        self.next_resync_delay = Some(delay);
        Ok(())
    }
    /// Validated video metadata for renderer preparation.
    pub fn info(&self) -> &crate::VideoInfo {
        self.video.info()
    }

    /// Requests CPU decoding after an import failure while keeping the audio clock
    /// and native playback owner in place. The source bound controls whether the
    /// failed frame is retried in the current epoch. Later ticks advance video
    /// retirement and report cleanup or worker creation errors.
    ///
    /// # Errors
    /// Returns unrepresentable epoch or seek timestamps.
    pub fn fall_back_to_cpu(
        &mut self,
        reason: VideoFallbackReason,
        media_pts: Duration,
        source_start: Bound<i64>,
    ) -> Result<(), VideoAudioError> {
        self.frames.clear();
        self.frame_bytes = 0;
        // The audio master can prepare the next loop before the previous loop's
        // last visual frame is presented. In that case resume at the new loop head.
        let epoch = frame_time(
            u64::try_from(self.epoch.max(0)).map_err(|_| VideoError::Limit("video epoch"))?,
        );
        let start = if media_pts >= epoch {
            source_start
        } else {
            Bound::Unbounded
        };
        self.video
            .fall_back_to_cpu(reason, start, None)
            .map_err(promote_source_error)?;
        self.video_eof = false;
        Ok(())
    }

    /// Audible server clock and explicit backend availability, without native waits.
    pub fn playback_snapshot(&self) -> PlaybackSnapshot {
        let mut snapshot = self.playback.snapshot();
        if self.fallback.is_some() {
            snapshot.played = Some(self.last_clock);
            return snapshot;
        }
        snapshot.played = snapshot.played.map(|clock| {
            // The stream plays output frames; the picture follows media.
            let clock = if self.tempo.engaged() {
                frame_time(self.tempo.media_at(saturating_frames(clock)))
            } else {
                clock
            };
            clock.max(self.last_clock).min(frame_time(self.cursor))
        });
        snapshot
    }
    /// First accepted PCM of the latest recovery; absent until actual acceptance.
    #[cfg(feature = "test-support")]
    pub fn recovery_submit_snapshot(&self) -> Option<RecoverySubmitSnapshot> {
        self.recovery_submit
    }
    /// Recovery generation and authoritative current media anchor for host frame retirement.
    pub fn recovery_snapshot(&self) -> crate::AudioRecoverySnapshot {
        let snapshot = self.playback.snapshot();
        crate::AudioRecoverySnapshot {
            generation: snapshot.generation,
            media_position: self.current_position(),
            recovering: self.audio_recovering
                || self.playback.recovering
                || snapshot.state == PlaybackState::Connecting,
            reason: self.playback.reason,
            attempts: self.playback.attempts(),
        }
    }
    fn current_position(&self) -> Duration {
        if !self.running {
            return self.last_clock;
        }
        if let Some((at, anchor)) = self.fallback {
            if self.running {
                anchor + self.tempo.media_span(at.elapsed())
            } else {
                anchor
            }
        } else {
            self.playback_snapshot().played.unwrap_or(self.last_clock)
        }
    }
    /// Enqueue a new normalized media position; retirement/resync proceeds on later ticks.
    /// Old staged frames are discarded immediately. A paused seek remains frozen.
    /// # Errors
    /// A stopped session or sticky fatal retirement failure.
    pub fn seek_to_media(&mut self, position: Duration) -> Result<(), VideoAudioError> {
        checked_media_frames(position)?;
        if let Some(fault) = &self.retirement_fault {
            return Err(VideoAudioError::Cleanup(std::sync::Arc::clone(fault)));
        }
        if self.stopped {
            return Err(VideoError::Protocol("seek on stopped session").into());
        }
        #[cfg(feature = "test-support")]
        {
            self.recovery_submit = None;
        }
        self.source_anchor = None;
        self.fallback = Some((Instant::now(), position));
        self.last_clock = position;
        self.frames.clear();
        self.frame_bytes = 0;
        self.audio_recovering = true;
        self.resync_pending = false;
        self.resync_started = false;
        self.video_retiring = false;

        self.playback.begin();
        Ok(())
    }
    /// Handoff an observed source phase at a normalized media position.
    /// Original A/V source starts remain fixed; a signed epoch preserves audio lead.
    /// Before first PCM commit, smooth pending hints coalesce without another native
    /// generation. A discontinuity/wrap triggers only CPU re-seek of that candidate.
    /// # Errors
    /// Unrepresentable media/source offset, stopped session or sticky cleanup failure.
    pub fn seek_to_source_at(
        &mut self,
        media_position: Duration,
        source_pts_ns: i64,
    ) -> Result<(), VideoAudioError> {
        checked_media_frames(media_position)?;
        if let Some(fault) = &self.retirement_fault {
            return Err(VideoAudioError::Cleanup(std::sync::Arc::clone(fault)));
        }
        if self.audio_recovering {
            if self.playback.has_submitted() {
                return Ok(());
            }
            let discontinuity = self.source_anchor.is_some_and(|(media, source)| {
                let delta = media_position.as_nanos() as i128 - media.as_nanos() as i128;
                (i128::from(source_pts_ns) - i128::from(source) - delta).abs() > 1_000_000
            });
            self.source_anchor = Some((media_position, source_pts_ns));
            self.fallback = Some((Instant::now(), media_position));
            self.last_clock = media_position;
            if discontinuity && !self.playback.recovering {
                self.resync_pending = true;
            }
            return Ok(());
        }
        self.seek_to_media(media_position)?;
        self.source_anchor = Some((media_position, source_pts_ns));
        Ok(())
    }
    fn begin_recovery(&mut self) {
        #[cfg(feature = "test-support")]
        {
            self.recovery_submit = None;
        }
        let position = self.current_position();
        self.fallback = Some((Instant::now(), position));
        self.last_clock = position;
        self.audio_recovering = true;
        self.resync_pending = false;
        self.resync_started = false;
        self.video_retiring = false;

        self.playback.begin();
        self.block = None;
        self.block_used = 0;
    }
    fn take_due(&mut self) -> Option<MediaFrame> {
        let mut due = None;
        while self
            .frames
            .front()
            .is_some_and(|f| f.pts() <= self.last_clock)
        {
            let frame = self.frames.pop_front().expect("front exists");
            self.frame_bytes -= frame.byte_len();
            due = Some(frame);
        }
        due
    }
    fn latch_cleanup(&mut self, error: impl std::fmt::Display) -> VideoAudioError {
        let fault = self
            .retirement_fault
            .get_or_insert_with(|| error.to_string().into());
        VideoAudioError::Cleanup(std::sync::Arc::clone(fault))
    }
    fn recovery_tick(&mut self) -> Result<Option<MediaFrame>, VideoAudioError> {
        self.last_clock = self.current_position();
        if self.playback.snapshot().state == PlaybackState::Failed && !self.playback.recovering {
            #[cfg(feature = "test-support")]
            {
                self.recovery_submit = None;
            }
            self.playback.begin();
            self.video_retiring = false;

            self.resync_started = false;
        }
        if self.playback.recovering {
            let audio = self.audio.poll_stop();
            // Poll retirement independently, with reopening forbidden until every decoder
            // owner has really joined. Any cleanup failure is latched before retry.
            let native = self.playback.poll_recovery(Instant::now(), false);
            if let Err(error) = audio {
                let _ = self.playback.poll_retire();
                return Err(self.latch_cleanup(error));
            }
            if let Err(error) = native {
                return Err(self.latch_cleanup(error));
            }
            if self.playback.ready_to_reopen(Instant::now()) && self.running {
                self.video_retiring = true;
                let video = self.video.poll_stop();
                match video {
                    Err(error) => {
                        let _ = self.playback.poll_retire();
                        return Err(self.latch_cleanup(error));
                    }
                    Ok(false) => return Ok(self.take_due()),
                    Ok(true) => {}
                }
                if !audio.unwrap_or(false) {
                    return Ok(self.take_due());
                }
                match self.playback.poll_recovery(Instant::now(), true) {
                    Err(error) => return Err(self.latch_cleanup(error)),
                    Ok(RecoveryStep::Waiting) => return Ok(self.take_due()),
                    Ok(RecoveryStep::Reopened) => self.resync_pending = true,
                }
            } else {
                return if self.video_retiring {
                    Ok(self.take_due())
                } else {
                    self.fallback_tick()
                };
            }
        }
        if self.resync_pending {
            let audio = self.audio.poll_stop();
            let video = self.video.poll_stop();
            if let Err(error) = audio {
                return Err(self.latch_cleanup(error));
            }
            if let Err(error) = video {
                return Err(self.latch_cleanup(error));
            }
            if !audio.unwrap_or(false) || !video.unwrap_or(false) {
                return Ok(self.take_due());
            }
            let anchor = self.current_position();
            let cursor = saturating_frames(anchor);
            let origin = self
                .origin
                .or_else(|| {
                    self.video
                        .info()
                        .source_start_ns
                        .map(|v| v.min(self.audio.info().header_start_ns.unwrap_or(v)))
                })
                .unwrap_or(0);
            let (epoch, source) = if let Some((media, source)) = self.source_anchor {
                let source = i64::try_from(
                    i128::from(source) + anchor.as_nanos() as i128 - media.as_nanos() as i128,
                )
                .map_err(|_| VideoError::Limit("handoff source position"))?;
                let epoch = i128::from(cursor) - signed_source_frame(source, origin);
                self.loop_base = epoch;
                (epoch, source)
            } else {
                let epoch = self
                    .cycle
                    .or(self.period_hint)
                    .filter(|c| *c > 0)
                    .map(|period| epoch_for(cursor, self.loop_base, period))
                    .unwrap_or(self.epoch.min(i128::from(cursor)));
                let offset = u64::try_from(i128::from(cursor) - epoch)
                    .map_err(|_| VideoError::Limit("recovery source phase"))?;
                let source =
                    i64::try_from(i128::from(origin) + frame_time(offset).as_nanos() as i128)
                        .map_err(|_| VideoError::Limit("recovery source position"))?;
                (epoch, source)
            };
            let video_span = i128::from(self.video_end) - self.epoch;
            let audio_span = i128::from(self.audio_end) - self.epoch;
            self.audio.seek_to_source(source)?;
            self.video.seek_to_source(source)?;
            #[cfg(feature = "test-support")]
            if let Some(fault) = self.next_resync_fault.take() {
                self.audio.inject_test_fault(fault)?;
            }
            #[cfg(feature = "test-support")]
            if let Some(delay) = self.next_resync_delay.take() {
                self.audio.delay_reads_for(delay)?;
            }

            self.frames.clear();
            self.frame_bytes = 0;
            self.block = None;
            self.block_used = 0;
            self.video_eof = false;
            self.audio_eof = false;
            self.video_tail = false;
            self.audio_tail = false;
            self.epoch = epoch;
            self.cursor = cursor;
            self.tempo.reset(cursor);
            self.video_end = u64::try_from((epoch + video_span).max(0))
                .map_err(|_| VideoError::Limit("video resync end"))?;
            self.audio_end = u64::try_from((epoch + audio_span).max(0))
                .map_err(|_| VideoError::Limit("audio resync end"))?;
            self.started = false;
            self.resync_pending = false;
            self.resync_started = true;
            // The decoder was re-sought: its cycle ends on a block or EOF again.
            self.handed_over = false;
        }
        if !self.playback.has_submitted() {
            let target = checked_media_frames(self.current_position())?;
            let period = self.cycle.or(self.period_hint);
            let epoch = if self.source_anchor.is_some() {
                self.epoch
            } else {
                period
                    .filter(|c| *c > 0)
                    .map(|c| epoch_for(target, self.loop_base, c))
                    .unwrap_or(self.epoch)
            };
            if epoch != self.epoch {
                self.resync_pending = true;
                return Ok(self.take_due());
            }
            self.cursor = target;
            self.tempo.reset(target);
        }
        let result = self.tick_inner();
        if self.playback.snapshot().state == PlaybackState::Playing
            && self.playback.snapshot().played.is_some()
        {
            self.audio_recovering = false;
            self.source_anchor = None;
            self.fallback = None;
            self.resync_started = false;
            self.video_retiring = false;
            let now = Instant::now();
            if self.audio_return.attempts > 0 && self.audio_return.returned_at.is_none() {
                self.audio_return.at = None;
                self.audio_return.returned_at = Some(now);
                eprintln!("video audio returned after video-only fallback");
            }
            self.playback.confirm_healthy(now);
        }
        result
    }
    /// Number of complete loop boundaries crossed by the audible clock.
    pub fn completed_loops(&self) -> u64 {
        self.cycle
            .filter(|c| *c > 0)
            .and_then(|c| {
                self.playback_snapshot().played.map(|t| {
                    u64::try_from(
                        (i128::from(saturating_frames(t)) - self.loop_base).max(0) / i128::from(c),
                    )
                    .unwrap_or(u64::MAX)
                })
            })
            .unwrap_or(0)
    }
    /// Resume audio and video using their shared stopped clock.
    pub fn start(&mut self) {
        self.running = true;
        if self.fallback.is_some() {
            self.fallback = Some((Instant::now(), self.last_clock));
            return;
        }
        if self.started {
            self.playback.start();
        }
    }
    /// Pause this stream while retaining queued media and its clock.
    pub fn pause(&mut self) {
        self.last_clock = self.current_position();
        if let Some((at, anchor)) = self.fallback {
            if self.running {
                self.last_clock = anchor + self.tempo.media_span(at.elapsed());
            }
            self.fallback = Some((Instant::now(), self.last_clock));
        }
        self.running = false;
        self.playback.pause();
    }
    /// Change only this session's PCM volume.
    /// # Errors
    /// Nonfinite or out-of-range gain.
    pub fn set_volume(&self, volume: f32) -> Result<(), wlr_audio::AudioError> {
        self.playback.set_volume(volume)
    }
    /// Mute PCM while preserving the audio-master timeline.
    pub fn set_muted(&self, muted: bool) {
        self.playback.set_muted(muted);
    }
    /// Plays sound and picture at `hundredths / 100` of normal speed, pitch
    /// kept: the sound is stretched from the next submitted hop on, the
    /// picture follows the audible media position, the video-only fallback
    /// clock runs at the rate, and the decoders' cold-start leads cover the
    /// same wall time (decisions `audio/rate-loop-standby-lead`,
    /// `video/playback-rate-with-sound`).
    ///
    /// # Panics
    /// `hundredths` outside `25..=400` (the caller validates).
    pub fn set_playback_rate(&mut self, hundredths: u16) {
        if let Some((at, anchor)) = self.fallback
            && self.running
        {
            // The fallback clock keeps its position and changes its slope.
            self.fallback = Some((Instant::now(), anchor + self.tempo.media_span(at.elapsed())));
        }
        self.tempo.set_rate(hundredths, self.cursor);
        self.standby.set_rate(hundredths);
        self.video.set_playback_rate(hundredths);
    }
    /// Playback rate in hundredths.
    pub fn playback_rate(&self) -> u16 {
        self.tempo.rate()
    }
    /// Advance bounded decoding/submission and return the newest frame due at audible time.
    ///
    /// Call regularly from the host tick, independently of presentation callbacks.
    /// `None` means retain the last frame. A missing audio clock never advances video
    /// using wall time. Explicit audio failure is returned for host fallback policy.
    /// # Errors
    /// Decoder failure, invalid timestamps or failed real playback stream; a 4:2:0
    /// publication from a session prepared with 4:2:0 output.
    pub fn tick(&mut self) -> Result<Option<VideoFrame>, VideoAudioError> {
        match self.tick_output()? {
            None => Ok(None),
            Some(MediaFrame::Rgba(frame)) => Ok(Some(frame)),
            Some(MediaFrame::Yuv420(_)) => {
                Err(VideoError::Protocol("RGBA-only consumer received YUV 4:2:0").into())
            }
            Some(MediaFrame::Dmabuf(_)) => {
                Err(VideoError::Protocol("RGBA-only consumer received dmabuf").into())
            }
        }
    }
    /// Same scheduling as `tick`, returning the frame in the decoder's actual output.
    /// # Errors
    /// Decoder failure, invalid timestamps or failed real playback stream.
    pub fn tick_output(&mut self) -> Result<Option<MediaFrame>, VideoAudioError> {
        if self.stopped {
            return Ok(None);
        }
        if let Some(fault) = &self.retirement_fault {
            return Err(VideoAudioError::Cleanup(std::sync::Arc::clone(fault)));
        }
        let result = self.tick_dispatch();
        if matches!(
            &result,
            Err(VideoAudioError::Audio(
                wlr_audio::AudioError::Backend(_)
                    | wlr_audio::AudioError::Timeout(_)
                    | wlr_audio::AudioError::Io(_)
            ))
        ) {
            self.begin_recovery();
            return Ok(None);
        }
        if let Err(VideoAudioError::Decode(VideoError::Cleanup(fault))) = &result {
            self.retirement_fault
                .get_or_insert_with(|| std::sync::Arc::clone(fault));
        }
        if let Some(fault) = &self.retirement_fault {
            let fault = std::sync::Arc::clone(fault);
            let _ = self.playback.poll_retire();
            let _ = self.audio.poll_stop();
            let _ = self.standby.poll_stop();
            let _ = self.video.poll_stop();
            return Err(VideoAudioError::Cleanup(fault));
        }
        result
    }
    fn tick_dispatch(&mut self) -> Result<Option<MediaFrame>, VideoAudioError> {
        if self.fallback.is_none()
            && !self.audio_recovering
            && self.playback.snapshot().state == PlaybackState::Failed
        {
            self.begin_recovery();
        }
        if self.audio_recovering {
            return self.recovery_tick();
        }
        if self.fallback.is_some() {
            if self.running
                && !self.stopped
                && self.retirement_fault.is_none()
                && !self.audio_return.permanent
                && self.audio_return.at.is_some_and(|at| Instant::now() >= at)
            {
                self.audio_return.at = None;
                let position = self.current_position();
                let attempt = self.audio_return.attempts;
                let next_delay = audio_return_delay(attempt);
                eprintln!(
                    "video audio return: reopening audio at {position:?} after video-only fallback (attempt {attempt}, next delay {next_delay:?})"
                );
                self.begin_recovery();
                return self.recovery_tick();
            }
            return self.fallback_tick();
        }
        let result = self.tick_inner();
        self.playback.confirm_healthy(Instant::now());
        if matches!(
            &result,
            Err(VideoAudioError::Audio(
                wlr_audio::AudioError::Backend(_)
                    | wlr_audio::AudioError::Timeout(_)
                    | wlr_audio::AudioError::Io(_)
            ))
        ) {
            self.begin_recovery();
            return self.recovery_tick();
        }
        if let Err(VideoAudioError::Decode(VideoError::Cleanup(fault))) = &result {
            self.retirement_fault
                .get_or_insert_with(|| std::sync::Arc::clone(fault));
        }
        if let Err(error) = &result {
            // A known operational fault permits fallback only after both owners retire.
            // Real cleanup failures take precedence over the original tick failure.
            if !audio_return_retryable(error) {
                self.audio_return.permanent = true;
            }
            self.retire_audio()?;
        }
        result
    }
    /// Whether video still uses its fallback clock, including during audio recovery.
    #[must_use]
    pub fn video_only(&self) -> bool {
        self.fallback.is_some()
    }
    /// Switch to video-only playback from the last audible position.
    /// After a temporary failure, audio recovery resumes from the running video clock.
    /// # Errors
    /// Bounded stop failure or invalid first video source timestamp.
    pub fn enter_video_fallback(&mut self) -> Result<(), VideoAudioError> {
        if let Some(fault) = &self.retirement_fault {
            return Err(VideoAudioError::Cleanup(std::sync::Arc::clone(fault)));
        }
        if self.fallback.is_some() {
            return Ok(());
        }
        let anchor_at = Instant::now();
        self.retire_audio()?;
        if self.origin.is_none()
            && let Some(origin) = self.first_video
        {
            self.origin = Some(origin);
            for frame in &mut self.frames {
                frame.set_pts(frame_time(source_frame(frame.source_pts(), origin)?));
            }
            self.update_video_end()?;
        }
        self.fallback = Some((anchor_at, self.last_clock));
        if !self.audio_return.permanent {
            if self
                .audio_return
                .returned_at
                .take()
                .is_some_and(|at| anchor_at.saturating_duration_since(at) >= AUDIO_RETURN_HEALTHY)
            {
                self.audio_return.attempts = 0;
            }
            self.audio_return.at = Some(anchor_at + audio_return_delay(self.audio_return.attempts));
            self.audio_return.attempts = self.audio_return.attempts.saturating_add(1);
        }
        Ok(())
    }
    fn retire_audio(&mut self) -> Result<(), VideoAudioError> {
        // Evaluate both cleanup operations before propagating either failure.
        let playback = self.playback.retire();
        let standby = self.standby.stop();
        let result = finish_audio_retirement(playback, &mut self.audio, &mut self.retirement_fault);
        latch_audio_retirement(
            result.and(standby.map_err(VideoAudioError::from)),
            &mut self.retirement_fault,
        )
    }
    fn fallback_tick(&mut self) -> Result<Option<MediaFrame>, VideoAudioError> {
        let (at, anchor) = self.fallback.expect("fallback initialized");
        let clock = if self.running {
            anchor + self.tempo.media_span(at.elapsed())
        } else {
            anchor
        };
        self.last_clock = clock;
        let mut due = None;
        for _ in 0..32 {
            while self.frames.front().is_some_and(|f| f.pts() <= clock) {
                let frame = self.frames.pop_front().expect("front exists");
                self.frame_bytes -= frame.byte_len();
                due = Some(frame);
            }
            if self.frames.front().is_some_and(|f| f.pts() > clock) {
                break;
            }
            if self.video_eof {
                let length = self.cycle.unwrap_or(
                    u64::try_from((i128::from(self.video_end) - self.epoch).max(0))
                        .map_err(|_| VideoError::Limit("fallback cycle"))?,
                );
                if length == 0 {
                    return Err(VideoError::Protocol("empty fallback video cycle").into());
                }
                self.epoch += i128::from(length);
                self.video_end = u64::try_from(self.epoch.max(0))
                    .map_err(|_| VideoError::Limit("fallback epoch"))?;
                self.video.restart()?;
                self.video_eof = false;
            }
            self.read_video()?;
            if self.origin.is_none()
                && let Some(origin) = self.first_video
            {
                self.origin = Some(origin);
                for frame in &mut self.frames {
                    frame.set_pts(frame_time(mapped_frame(
                        self.epoch,
                        frame.source_pts(),
                        origin,
                    )?));
                }
                self.update_video_end()?;
            }
        }
        Ok(due)
    }
    fn tick_inner(&mut self) -> Result<Option<MediaFrame>, VideoAudioError> {
        #[cfg(feature = "test-support")]
        let tick_started = Instant::now();
        if self.stopped {
            return Ok(None);
        }
        let snapshot = self.playback_snapshot();
        if snapshot.state == PlaybackState::Failed {
            return Err(wlr_audio::AudioError::Backend(
                snapshot
                    .error
                    .map(|e| e.to_string())
                    .unwrap_or_else(|| "audio stream failed".into()),
            )
            .into());
        }
        self.watch_starvation(&snapshot)?;
        if let Some(clock) = snapshot.played {
            self.last_clock = clock;
        }
        let mut due = None;
        if let Some(clock) = snapshot.played {
            while self.frames.front().is_some_and(|f| f.pts() <= clock) {
                let frame = self.frames.pop_front().expect("front exists");
                self.frame_bytes -= frame.byte_len();
                due = Some(frame);
            }
        }
        self.standby.poll_draining()?;
        // Bound host work and staging even when a tiny clip loops faster than the host.
        for _ in 0..32 {
            self.read_video()?;
            if self.block.is_none() && !self.audio_eof {
                match self.audio.poll_block()? {
                    AudioPoll::Block(block) => {
                        self.audio_tail = true;
                        self.first_audio.get_or_insert(block.source_pts_ns);
                        self.after_audio_block(&block)?;
                        self.block = Some(block);
                        self.block_used = 0;
                    }
                    AudioPoll::Eof => self.audio_eof = true,
                    AudioPoll::Pending => {}
                }
            }
            if self.audio_eof && self.first_audio.is_none() {
                return Err(VideoError::Protocol("empty actual audio stream").into());
            }
            if self.video_eof && self.first_video.is_none() {
                return Err(VideoError::Protocol("empty actual video stream").into());
            }
            if self.origin.is_none() {
                let (Some(v), Some(a)) = (self.first_video, self.first_audio) else {
                    break;
                };
                let origin = v.min(a);
                self.origin = Some(origin);
                for frame in &mut self.frames {
                    frame.set_pts(frame_time(source_frame(frame.source_pts(), origin)?));
                }
                self.update_video_end()?;
            }
            let origin = self.origin.expect("initialized origin");
            let mut samples = Vec::new();
            let mut consume = 0;
            if let Some(block) = &self.block {
                let start = self.epoch + signed_source_frame(block.source_pts_ns, origin);
                // Actual source end is authoritative even when all bytes are now stale.
                self.audio_end = self.audio_end.max(
                    u64::try_from((start + block.samples.len() as i128 / 2).max(0))
                        .map_err(|_| VideoError::Limit("audio mapped end"))?,
                );
                let available = (block.samples.len() / 2 - self.block_used) as u64;
                let position = start + self.block_used as i128;
                if i128::from(self.cursor) < position {
                    samples.resize(
                        (position - i128::from(self.cursor)).min(480) as usize * 2,
                        0.,
                    );
                } else if i128::from(self.cursor) == position {
                    consume = available.min(480) as usize;
                    samples.extend_from_slice(
                        &block.samples[self.block_used * 2..(self.block_used + consume) * 2],
                    );
                } else {
                    let skipped =
                        (i128::from(self.cursor) - position).min(i128::from(available)) as usize;
                    self.block_used += skipped;
                    if self.block_used * 2 == block.samples.len() {
                        self.block = None;
                        self.block_used = 0;
                    }
                    continue;
                }
            } else if self.audio_eof {
                let measured = self.video_tail && self.audio_tail;
                let mut end = self.video_end.max(self.audio_end);
                if !measured && let Some(length) = self.cycle.or(self.period_hint) {
                    let known = u64::try_from(self.epoch + i128::from(length))
                        .map_err(|_| VideoError::Limit("media cycle end"))?;
                    end = end.max(known);
                }
                if self.cursor < end {
                    samples.resize((end - self.cursor).min(480) as usize * 2, 0.);
                } else if self.video_eof {
                    let length = u64::try_from(i128::from(end) - self.epoch)
                        .ok()
                        .filter(|n| *n > 0)
                        .ok_or(VideoError::Protocol("empty media cycle"))?;
                    if self.cycle.is_some_and(|old| old != length) {
                        return Err(VideoError::Protocol("changed media loop duration").into());
                    }
                    if measured {
                        self.cycle = Some(length);
                    } else if self.cycle.is_none() {
                        // Later cycles count from here, whatever this one lasted.
                        self.loop_base = i128::from(end);
                    }
                    if !self.handed_over {
                        if self.audio_tail {
                            // Ended on the audio EOF: that cycle's audio length.
                            self.audio_cycle =
                                u64::try_from(i128::from(self.audio_end) - self.epoch)
                                    .ok()
                                    .filter(|frames| *frames > 0);
                        }
                        // The standby started the lead before the end: no FFmpeg
                        // start on the audio path.
                        self.standby.take_over(&mut self.audio)?;
                    }
                    self.handed_over = false;
                    self.epoch = i128::from(end);
                    let hint = self.audio.length_hint_frames();
                    self.standby
                        .keep(&self.audio, 0, self.audio_cycle.or(hint))?;
                    self.video.restart()?;
                    self.audio_eof = false;
                    self.video_eof = false;
                    self.video_tail = true;
                    self.audio_tail = true;
                    self.audio_end = end;
                    self.video_end = end;
                    continue;
                }
            }
            if samples.is_empty() {
                break;
            }
            if self.audio_recovering
                && !self.playback.has_submitted()
                && self.playback.snapshot().state == PlaybackState::Connecting
            {
                break;
            }
            #[cfg(feature = "test-support")]
            let first_recovery_submit = (self.audio_recovering && !self.playback.has_submitted())
                .then(|| {
                    (
                        Instant::now(),
                        self.current_position(),
                        self.block.as_ref().map(|block| block.source_pts_ns),
                        self.block_used,
                    )
                });
            if self.tempo.engaged() {
                if self.submit_stretched(&samples, consume)? {
                    continue;
                }
                break;
            }
            match self.playback.submit(&samples, frame_time(self.cursor))? {
                SubmitStatus::Full => break,
                SubmitStatus::Accepted => {
                    #[cfg(feature = "test-support")]
                    if let Some((at, target, source_pts, block_used)) = first_recovery_submit {
                        let after = Instant::now();
                        self.recovery_submit = Some(RecoverySubmitSnapshot {
                            before: at,
                            after,
                            media_pts: frame_time(self.cursor),
                            target,
                            source_pts_ns: source_pts,
                            block_used_frames: block_used,
                            consumed_frames: consume,
                            submitted_frames: samples.len() / 2,
                            epoch_frames: self.epoch,
                        });
                        if std::env::var_os("WLR_AUDIO_TRACE").is_some() {
                            eprintln!(
                                "video-audio-trace event=first-recovery-submit generation={} before={at:?} after={after:?} media_pts={:?} target={target:?} source_pts_ns={source_pts:?} block_used_frames={block_used} consumed_frames={consume} submitted_frames={} epoch_frames={} tick_work_us={}",
                                self.playback.snapshot().generation,
                                frame_time(self.cursor),
                                samples.len() / 2,
                                self.epoch,
                                tick_started.elapsed().as_micros(),
                            );
                        }
                    }
                    self.cursor += samples.len() as u64 / 2;
                    if consume > 0 {
                        self.block_used += consume;
                        if self
                            .block
                            .as_ref()
                            .is_some_and(|b| self.block_used * 2 == b.samples.len())
                        {
                            self.block = None;
                            self.block_used = 0;
                        }
                    }
                }
            }
        }
        // Every tick, not only with a submission: a pause can leave the queue full, and
        // then nothing more is accepted until the stream runs.
        if self.playback.has_submitted() {
            self.start_when_filled();
        }
        Ok(due)
    }
    /// A dry stream keeps its place: the clock, and with it the picture, waits for the PCM
    /// this session goes on submitting. Past [`STARVATION_BOUND`] the wait shows, so the
    /// session returns to its own clock and reopens the stream.
    ///
    /// A server that stopped serving reports no such thing: the stream stays `Playing` with a
    /// full queue while its position stands still.
    fn watch_starvation(&mut self, snapshot: &PlaybackSnapshot) -> Result<(), VideoAudioError> {
        let full = snapshot.queued_frames + wlr_audio::BLOCK_FRAMES > wlr_audio::QUEUE_FRAMES;
        self.standing = snapshot
            .played
            .filter(|_| self.running && full && snapshot.state == PlaybackState::Playing)
            .map(|played| match self.standing {
                Some((at, since)) if at == played => (at, since),
                _ => (played, Instant::now()),
            });
        let stands = self
            .standing
            .is_some_and(|(_, since)| since.elapsed() >= STARVATION_BOUND);
        if stands {
            self.standing = None;
            return Err(wlr_audio::AudioError::Backend(
                "playback position stands still; restart required".into(),
            )
            .into());
        }
        if snapshot.state != PlaybackState::Underrun {
            if let Some(since) = self.starved.take() {
                eprintln!("video audio ran dry; resumed after {:?}", since.elapsed());
            }
            return Ok(());
        }
        if self.starved.get_or_insert_with(Instant::now).elapsed() < STARVATION_BOUND {
            return Ok(());
        }
        self.starved = None;
        self.standing = None;
        Err(wlr_audio::AudioError::Backend("playback stayed dry; restart required".into()).into())
    }
    /// One submission through the playback rate: stretched audio left from a
    /// full stream goes first (and `samples` waits); otherwise `samples` (the
    /// next media frames, `consume` of them from the current block) is taken
    /// now and stretched, and whatever is ready is submitted. `false`: the
    /// stream is full.
    fn submit_stretched(
        &mut self,
        samples: &[f32],
        consume: usize,
    ) -> Result<bool, VideoAudioError> {
        if !self.tempo.has_staged() {
            self.tempo.stretch(samples);
            self.cursor += samples.len() as u64 / 2;
            if consume > 0 {
                self.block_used += consume;
                if self
                    .block
                    .as_ref()
                    .is_some_and(|b| self.block_used * 2 == b.samples.len())
                {
                    self.block = None;
                    self.block_used = 0;
                }
            }
            if !self.tempo.has_staged() {
                // The stretcher holds its lookahead; more media first.
                return Ok(true);
            }
        }
        let (staged, output) = self.tempo.staged(480);
        let samples = staged.len();
        match self.playback.submit(staged, frame_time(output))? {
            SubmitStatus::Full => Ok(false),
            SubmitStatus::Accepted => {
                self.tempo.accepted(samples);
                if let Some(played) = self.playback.snapshot().played {
                    self.tempo.forget_before(saturating_frames(played));
                }
                Ok(true)
            }
        }
    }

    /// Starts the stream once enough is queued. A helper waiting for staged surfaces cannot
    /// extend the prefill until the audio clock advances and presentation releases them.
    fn start_when_filled(&mut self) {
        if self.running
            && (self.started
                || self.cursor >= 4800
                || self.video.waiting_for_surface_release()
                || self.frames.len() >= 64
                || self.frame_bytes
                    + self.video.info().width as usize * self.video.info().height as usize * 4
                    > 64 << 20)
        {
            self.started = true;
            self.playback.start();
        }
    }

    /// Start the standby by the lead before the end of the audio cycle and,
    /// once the cycle length is measured, continue on it right after its last
    /// block instead of on the EOF, which waits for FFmpeg to exit (decision
    /// 391). The block itself is still played; the audio counts as ended.
    fn after_audio_block(&mut self, block: &AudioBlock) -> Result<(), VideoError> {
        let Some(origin) = self.origin else {
            return Ok(());
        };
        let end =
            signed_source_frame(block.source_pts_ns, origin) + block.samples.len() as i128 / 2;
        let Ok(position) = u64::try_from(end) else {
            return Ok(());
        };
        let hint = self.audio.length_hint_frames();
        self.standby
            .keep(&self.audio, position, self.audio_cycle.or(hint))?;
        if self.audio_cycle == Some(position) && self.standby.hand_over(&mut self.audio) {
            self.audio_eof = true;
            self.handed_over = true;
        }
        Ok(())
    }
    fn read_video(&mut self) -> Result<(), VideoError> {
        if self.video_eof
            || self.frames.len() >= 64
            || self.frame_bytes
                + self.video.info().width as usize * self.video.info().height as usize * 4
                > 64 << 20
        {
            return Ok(());
        }
        match MediaFrame::from_poll(self.video.poll_frame()?) {
            Err(FrameUnavailable::Eof) => self.video_eof = true,
            Err(FrameUnavailable::Pending) => {}
            Ok(mut frame) => {
                self.video_tail = true;
                self.first_video.get_or_insert(frame.source_pts());
                if let Some(origin) = self.origin {
                    frame.set_pts(frame_time(mapped_frame(
                        self.epoch,
                        frame.source_pts(),
                        origin,
                    )?));
                }
                self.frame_bytes += frame.byte_len();
                self.frames.push_back(frame);
                self.update_video_end()?;
            }
        }
        Ok(())
    }
    fn update_video_end(&mut self) -> Result<(), VideoError> {
        if let (Some(origin), Some(frame)) = (self.origin, self.frames.back()) {
            let source_end = i128::from(frame.source_pts()) + frame.duration().as_nanos() as i128;
            let end = source_end - i128::from(origin);
            if end < 0 {
                return Err(VideoError::Protocol("negative video end"));
            }
            let frames = u64::try_from((end * 48000 + 999_999_999) / 1_000_000_000)
                .map_err(|_| VideoError::Limit("video cycle end"))?;
            self.video_end = self.video_end.max(
                u64::try_from((self.epoch + i128::from(frames)).max(0))
                    .map_err(|_| VideoError::Limit("mapped video end"))?,
            );
        }
        Ok(())
    }
    /// Stop both decoders and playback, attempting every owned cleanup even on failure.
    /// # Errors
    /// Any teardown failure is a sticky `Cleanup`, retaining the initial retirement cause.
    pub fn stop(&mut self) -> Result<(), VideoAudioError> {
        self.stopped = true;
        let video = self.video.stop();
        let audio = self.audio.stop();
        let standby = self.standby.stop();
        let audio = audio.and(standby);
        let playback = self.playback.retire();
        self.frames.clear();
        self.frame_bytes = 0;
        self.block = None;
        finish_session_retirement(video, audio, playback, &mut self.retirement_fault)
    }
}
impl Drop for VideoAudioSession {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}
fn promote_source_error(error: VideoError) -> VideoAudioError {
    match error {
        VideoError::Cleanup(fault) => VideoAudioError::Cleanup(fault),
        error => VideoAudioError::Decode(error),
    }
}

// Owners are all attempted before this gate, in video/audio/playback order.
// Playback retirement reports operational failure separately from cleanup failure.
// A successful retry must not erase the first actual retirement failure.
fn finish_session_retirement(
    video: Result<(), VideoError>,
    audio: Result<(), VideoError>,
    playback: Result<wlr_audio::PlaybackRetirement, wlr_audio::AudioError>,
    fault: &mut Option<std::sync::Arc<str>>,
) -> Result<(), VideoAudioError> {
    let retirement = video
        .map_err(VideoAudioError::from)
        .and(audio.map_err(VideoAudioError::from))
        .and(playback.map(|_| ()).map_err(VideoAudioError::from));
    latch_audio_retirement(retirement, fault)
}

fn finish_audio_retirement(
    playback: Result<wlr_audio::PlaybackRetirement, wlr_audio::AudioError>,
    audio: &mut AudioDecoder,
    fault: &mut Option<std::sync::Arc<str>>,
) -> Result<(), VideoAudioError> {
    let decoder = audio.stop();
    let result = playback
        .map(|_| ())
        .map_err(VideoAudioError::from)
        .and(decoder.map_err(VideoAudioError::from));
    latch_audio_retirement(result, fault)
}
fn latch_audio_retirement(
    result: Result<(), VideoAudioError>,
    fault: &mut Option<std::sync::Arc<str>>,
) -> Result<(), VideoAudioError> {
    if let Err(error) = result {
        fault.get_or_insert_with(|| error.to_string().into());
    }
    if let Some(fault) = fault {
        return Err(VideoAudioError::Cleanup(std::sync::Arc::clone(fault)));
    }
    Ok(())
}

fn signed_source_frame(pts: i64, origin: i64) -> i128 {
    let ns = i128::from(pts) - i128::from(origin);
    (ns * 48000 + if ns >= 0 { 500_000_000 } else { -500_000_000 }) / 1_000_000_000
}
fn mapped_frame(epoch: i128, pts: i64, origin: i64) -> Result<u64, VideoError> {
    u64::try_from((epoch + signed_source_frame(pts, origin)).max(0))
        .map_err(|_| VideoError::Limit("mapped frame"))
}
fn epoch_for(cursor: u64, base: i128, period: u64) -> i128 {
    base + (i128::from(cursor) - base).div_euclid(i128::from(period)) * i128::from(period)
}

fn source_frame(pts: i64, origin: i64) -> Result<u64, VideoError> {
    let delta = i128::from(pts) - i128::from(origin);
    if delta < 0 {
        return Err(VideoError::Protocol("source precedes epoch origin"));
    }
    u64::try_from((delta * 48000 + 500_000_000) / 1_000_000_000)
        .map_err(|_| VideoError::Limit("source epoch timestamp"))
}
fn checked_media_frames(time: Duration) -> Result<u64, VideoError> {
    checked_frames(time).ok_or(VideoError::Limit("media sample position"))
}

#[cfg(all(test, target_os = "linux"))]
#[path = "session_surface_tests.rs"]
mod surface_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_return_backoff_doubles_from_2_s_to_60_s() {
        assert_eq!(
            [0, 1, 2, 3, 4, 5, 6, u32::MAX].map(audio_return_delay),
            [2, 4, 8, 16, 32, 60, 60, 60].map(Duration::from_secs)
        );
    }

    #[test]
    fn unsupported_failures_never_return_audio() {
        use wlr_audio::AudioError;

        for error in [
            VideoError::Timeout("video").into(),
            VideoError::Backend("decoder", Some(1)).into(),
            VideoError::Io(std::io::ErrorKind::Other.into()).into(),
            AudioError::Timeout("audio").into(),
            AudioError::Backend("output".into()).into(),
            AudioError::Io(std::io::ErrorKind::Other.into()).into(),
        ] {
            assert!(audio_return_retryable(&error), "{error:?}");
        }
        for error in [
            VideoError::Unsupported("video").into(),
            VideoError::Limit("video").into(),
            VideoError::Protocol("video").into(),
            VideoError::Cancelled.into(),
            VideoError::Json(serde_json::from_str::<()>("").unwrap_err()).into(),
            VideoError::Cleanup("decoder cleanup".into()).into(),
            VideoAudioError::Cleanup("session cleanup".into()),
            AudioError::Input("audio").into(),
            AudioError::Unsupported("audio").into(),
        ] {
            assert!(!audio_return_retryable(&error), "{error:?}");
        }
    }

    /// Tagged BT.709 limited H.264 with audio: the NV12 profile with an audio stream.
    fn h264_with_audio(dir: &std::path::Path) -> std::path::PathBuf {
        h264_with_audio_lasting(dir, 20, "0.5", "0.5")
    }
    /// The same profile at `rate` frames per second with streams of these lengths.
    fn h264_with_audio_lasting(
        dir: &std::path::Path,
        rate: u32,
        video: &str,
        audio: &str,
    ) -> std::path::PathBuf {
        let path = dir.join("clip.mp4");
        let status = std::process::Command::new("/usr/bin/ffmpeg")
            .args([
                "-nostdin",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                &format!("testsrc=size=64x64:rate={rate}:duration={video}"),
                "-f",
                "lavfi",
                "-i",
                &format!("sine=frequency=1000:sample_rate=48000:duration={audio}"),
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                // FFmpeg 9 output colour options do not tag lavfi frames; tag them in the graph.
                "-vf",
                "setparams=range=tv:color_primaries=bt709:color_trc=bt709:colorspace=bt709",
                "-chroma_sample_location",
                "left",
                "-threads",
                "1",
                "-c:a",
                "aac",
                "-y",
            ])
            .arg(&path)
            .status()
            .expect("ffmpeg fixture");
        assert!(status.success());
        path
    }
    #[test]
    fn nv12_preparation_keeps_audio_and_first_frame_timing_of_rgba() {
        let dir = std::env::temp_dir().join(format!("wlr-video-nv12-audio-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = h264_with_audio(&dir);
        let prepare = |output| {
            VideoAudioSession::prepare_cancellable_with_output(
                File::open(&path).unwrap(),
                &crate::PrepareCancel::new(),
                output,
            )
            .unwrap()
            .expect("fixture has audio")
        };
        let mut rgba = prepare(VideoOutput::RgbaSrgb);
        let mut nv12 = prepare(VideoOutput::Yuv420 { p010: false });
        let (Some(MediaFrame::Rgba(a)), Some(MediaFrame::Yuv420(b))) =
            (&rgba.first_frame, &nv12.first_frame)
        else {
            panic!("each preparation keeps its decoder's actual output");
        };
        // The audio-master timeline only reads timestamps, never pixel format.
        assert_eq!((a.source_pts, a.duration), (b.source_pts, b.duration));
        assert_eq!(
            nv12.first_frame.as_ref().unwrap().byte_len(),
            64 * 64 * 3 / 2
        );
        let (Some(x), Some(y)) = (&rgba.first_block, &nv12.first_block) else {
            panic!("prepared audio block");
        };
        assert_eq!(x.source_pts_ns, y.source_pts_ns);
        assert_eq!(x.samples, y.samples);
        rgba.stop().unwrap();
        nv12.stop().unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn explicit_stop_gate_separates_operational_reports_from_sticky_cleanup() {
        let operational = || {
            Ok(wlr_audio::PlaybackRetirement {
                operational_fault: Some("owner-requested connect cancellation".into()),
            })
        };
        let mut healthy = crate::audio::completed_decoder();
        let mut fault = None;
        assert!(
            finish_session_retirement(Ok(()), healthy.stop(), operational(), &mut fault).is_ok()
        );
        assert!(
            finish_session_retirement(Ok(()), healthy.stop(), operational(), &mut fault).is_ok()
        );
        assert!(fault.is_none());
        let mut native_fault = None;
        assert!(matches!(
            finish_session_retirement(
                Ok(()),
                healthy.stop(),
                Err(wlr_audio::AudioError::Backend(
                    "native disconnect failed".into()
                )),
                &mut native_fault
            ),
            Err(VideoAudioError::Cleanup(_))
        ));
        let original_native_fault = native_fault.clone();
        assert!(matches!(
            finish_session_retirement(Ok(()), healthy.stop(), operational(), &mut native_fault),
            Err(VideoAudioError::Cleanup(_))
        ));
        assert_eq!(native_fault, original_native_fault);
        for mut decoder in [
            crate::audio::panicking_decoder(),
            crate::audio::cleanup_failed_decoder(),
        ] {
            let mut fault = None;
            assert!(matches!(
                finish_session_retirement(Ok(()), decoder.stop(), operational(), &mut fault),
                Err(VideoAudioError::Cleanup(_))
            ));
            let original = fault.clone();
            assert!(matches!(
                finish_session_retirement(Ok(()), decoder.stop(), operational(), &mut fault),
                Err(VideoAudioError::Cleanup(_))
            ));
            assert_eq!(fault, original);
        }
        let (mut decoder, release) = crate::audio::timeout_decoder();
        let first = decoder.stop_with_timeout(Duration::ZERO);
        // Release before any assertion: a changed first result must not strand
        // the real held worker during test unwinding.
        let released = release.send(());
        let joined = decoder.stop();
        assert!(released.is_ok(), "worker release failed: {released:?}");
        let Err(VideoError::Cleanup(first_cause)) = &first else {
            panic!("expected first sticky Cleanup, got {first:?}");
        };
        assert!(
            !decoder.retirement_pending(),
            "actual worker must be joined"
        );
        assert!(
            matches!(&joined, Err(VideoError::Cleanup(cause)) if cause == first_cause),
            "joined retry must retain first Cleanup {first:?}, got {joined:?}"
        );
        let mut fault = None;
        assert!(matches!(
            finish_session_retirement(Ok(()), first, operational(), &mut fault),
            Err(VideoAudioError::Cleanup(_))
        ));
        let original = fault.clone();
        assert!(matches!(
            finish_session_retirement(Ok(()), decoder.stop(), operational(), &mut fault),
            Err(VideoAudioError::Cleanup(ref cause)) if Some(cause) == original.as_ref()
        ));
        assert_eq!(
            fault, original,
            "successful later join must not erase initial timeout"
        );
        let mut decoder = crate::audio::cleanup_failed_decoder();
        let mut fault = None;
        assert!(
            finish_session_retirement(
                Err(VideoError::Cleanup("video first".into())),
                decoder.stop(),
                operational(),
                &mut fault
            )
            .is_err()
        );
        assert!(
            fault.as_deref().unwrap().contains("video first"),
            "video must retain first-error priority over audio and playback"
        );
    }
    #[test]
    fn fatal_decoder_retirement_blocks_repeated_common_style_fallback_gate() {
        for mut decoder in [
            crate::audio::panicking_decoder(),
            crate::audio::cleanup_failed_decoder(),
        ] {
            // Production tick and subsequent fallback use this same retirement gate.
            // The common handler itself is outside this CPU-only regression.
            let retired = || {
                Ok(wlr_audio::PlaybackRetirement {
                    operational_fault: None,
                })
            };
            let mut retirement_fault = None;
            let tick_retirement =
                finish_audio_retirement(retired(), &mut decoder, &mut retirement_fault);
            assert!(matches!(tick_retirement, Err(VideoAudioError::Cleanup(_))));
            let fallback_enabled = if tick_retirement.is_err() {
                finish_audio_retirement(retired(), &mut decoder, &mut retirement_fault).is_ok()
            } else {
                false
            };
            assert!(
                !fallback_enabled,
                "repeat cleanup must not enable common-style fallback"
            );
            assert!(matches!(decoder.stop(), Err(VideoError::Cleanup(_))));
            assert!(matches!(decoder.restart(), Err(VideoError::Cleanup(_))));
            assert!(matches!(decoder.poll_block(), Err(VideoError::Cleanup(_))));
        }
        let mut healthy = crate::audio::completed_decoder();
        let operational = Ok(wlr_audio::PlaybackRetirement {
            operational_fault: Some("known playback fault".into()),
        });
        assert!(finish_audio_retirement(operational, &mut healthy, &mut None).is_ok());
    }
    #[test]
    fn first_cleanup_timeout_stays_fatal_after_actual_successful_join() {
        let (mut decoder, release) = crate::audio::timeout_decoder();
        let mut fault = None;
        let first = decoder.stop_with_timeout(Duration::ZERO);
        let released = release.send(());
        // Cleanup can join on retry while the first deadline remains fatal.
        let joined = decoder.stop();
        assert!(released.is_ok(), "worker release failed: {released:?}");
        let Err(VideoError::Cleanup(first_cause)) = &first else {
            panic!("expected first sticky Cleanup, got {first:?}");
        };
        assert!(
            !decoder.retirement_pending(),
            "actual worker must be joined"
        );
        assert!(
            matches!(&joined, Err(VideoError::Cleanup(cause)) if cause == first_cause),
            "joined retry must retain first Cleanup {first:?}, got {joined:?}"
        );
        // Keep the decoder's diagnostic separately from the session's formatted latch.
        let decoder_cause = std::sync::Arc::clone(first_cause);
        assert!(matches!(
            latch_audio_retirement(first.map_err(VideoAudioError::from), &mut fault),
            Err(VideoAudioError::Cleanup(_))
        ));
        let original = fault.clone();
        let playback = Ok(wlr_audio::PlaybackRetirement {
            operational_fault: None,
        });
        let fallback = finish_audio_retirement(playback, &mut decoder, &mut fault);
        assert!(
            matches!(fallback, Err(VideoAudioError::Cleanup(ref cause)) if Some(cause) == original.as_ref()),
            "automatic fallback must retain first cleanup timeout: {fallback:?}"
        );
        assert_eq!(fault, original);
        let repeated = decoder.stop();
        assert!(
            matches!(&repeated, Err(VideoError::Cleanup(cause)) if cause == &decoder_cause),
            "explicit cleanup retry must retain original cause: {repeated:?}"
        );
        assert!(!decoder.retirement_pending());
    }
    #[test]
    fn signed_handoff_preserves_source_phase_across_delayed_commit_and_loops() {
        let origin = 0;
        let media = 65 * 48000;
        let source = 5_000_000_000;
        let epoch = i128::from(media) - signed_source_frame(source, origin);
        assert_eq!(epoch, 60 * 48000);
        // After400ms readiness delay, skip source5.0..5.4, never relabel it ascurrent.
        let target = media + 19200;
        assert_eq!(mapped_frame(epoch, 5_400_000_000, origin).unwrap(), target);
        assert_eq!(
            mapped_frame(epoch, 40_000_000_000, origin).unwrap(),
            100 * 48000
        );
        assert_eq!(epoch_for(120 * 48000, epoch, 40 * 48000), 100 * 48000);
        let negative_epoch = -14400;
        assert_eq!(
            mapped_frame(negative_epoch, 300_000_000, origin).unwrap(),
            0
        );
        assert_eq!(
            mapped_frame(negative_epoch, 100_000_000, origin).unwrap(),
            0
        );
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
    fn signed_origins_and_sample_grid_do_not_accumulate_rounding() {
        assert_eq!(source_frame(-250_000_000, -500_000_000).unwrap(), 12000);
        assert!(source_frame(-1, 0).is_err());
        for frames in [1, 479, 480, 48000, 48000 * 3600] {
            assert!(frame_time(frames).as_nanos() * 48000 / 1_000_000_000 <= u128::from(frames));
            assert_eq!(
                source_frame(frame_time(frames).as_nanos() as i64, 0).unwrap(),
                frames
            );
        }
    }
    /// A video loop boundary must not wait for a cold audio FFmpeg start: the
    /// video twin of the scene-sound regression (decisions `audio/looped-source-spare-decoder`, `audio/deterministic-regression-test-clock`).
    ///
    /// The test plays the server: each step it consumes one 480-frame block
    /// from a 250 ms queue and moves the test clock, then ticks the session until
    /// the queue is full again. Every audio decoder the session starts withholds
    /// its first block for half a loop of that clock. A boundary that only then
    /// starts its decoder cannot refill the queue at a fixed clock; a decoder
    /// started a loop earlier is long released when the boundary arrives.
    #[test]
    fn loop_boundaries_never_wait_for_a_slow_audio_decoder_start() {
        use crate::recovery::test_output::TestOutput;
        use std::sync::{
            Arc,
            atomic::{AtomicU64, Ordering},
        };
        let dir =
            std::env::temp_dir().join(format!("wlr-video-loop-standby-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = h264_with_audio_lasting(&dir, 20, "1", "1");
        let mut prepared = VideoAudioSession::prepare(File::open(&path).unwrap())
            .unwrap()
            .expect("fixture has audio");
        let output = TestOutput::new(12_000);
        let mut session = prepared
            .activate_with(|| Ok(RecoveringPlayback::simulated(output.clone())))
            .unwrap();
        let length = session.period_hint.expect("header loop length");
        assert!(
            (48_000..=50_000).contains(&length),
            "loop of {length} frames"
        );
        let clock = Arc::new(AtomicU64::new(0));
        session.standby.start_delay = Some((Arc::clone(&clock), length / 2));
        let mut audible = 0;
        let fill = |session: &mut VideoAudioSession, audible: u64| {
            let deadline = Instant::now() + Duration::from_secs(2);
            while output.queued() + 480 <= output.capacity() {
                session.tick_output().unwrap();
                assert!(
                    Instant::now() < deadline,
                    "session stalled with {} queued frames at audible frame {audible} \
                     (loop {} of {length} frames)",
                    output.queued(),
                    audible / length
                );
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        fill(&mut session, audible);
        assert!(output.running(), "a full queue starts the stream");
        while audible < 4 * length {
            clock.fetch_add(480, Ordering::AcqRel);
            assert!(output.consume(480), "gap at audible frame {audible}");
            audible += 480;
            fill(&mut session, audible);
        }
        let cycle = session.cycle.expect("a measured loop");
        assert!(
            cycle.abs_diff(length) < 2_400,
            "measured loop {cycle} vs header {length}"
        );
        assert!(
            session.completed_loops() >= 3,
            "three boundaries were heard"
        );
        session.stop().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A 1 s looping video with audio, activated on a 250 ms test server.
    fn looping_session(
        tag: &str,
    ) -> (
        std::path::PathBuf,
        VideoAudioSession,
        crate::recovery::test_output::TestOutput,
        u64,
    ) {
        looping_clip(tag, 20, "1", "1")
    }

    fn looping_clip(
        tag: &str,
        rate: u32,
        video: &str,
        audio: &str,
    ) -> (
        std::path::PathBuf,
        VideoAudioSession,
        crate::recovery::test_output::TestOutput,
        u64,
    ) {
        use crate::recovery::test_output::TestOutput;
        let dir = std::env::temp_dir().join(format!("wlr-video-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = h264_with_audio_lasting(&dir, rate, video, audio);
        let mut prepared = VideoAudioSession::prepare(File::open(&path).unwrap())
            .unwrap()
            .expect("fixture has audio");
        let output = TestOutput::new(12_000);
        let session = prepared
            .activate_with(|| Ok(RecoveringPlayback::simulated(output.clone())))
            .unwrap();
        let length = session.period_hint.expect("header loop length");
        (dir, session, output, length)
    }

    #[cfg(feature = "test-support")]
    #[test]
    fn permanent_tick_failure_does_not_schedule_audio_return() {
        let (dir, mut session, _, _) = looping_session("permanent-audio-return");
        session
            .inject_audio_test_fault(crate::AudioTestFault::OperationalDecode)
            .unwrap();
        assert!(matches!(
            session.tick_output(),
            Err(VideoAudioError::Decode(VideoError::Protocol(
                "injected operational audio decode failure"
            )))
        ));

        session.enter_video_fallback().unwrap();
        assert!(session.video_only());
        assert!(session.audio_return.permanent);
        assert!(session.audio_return.at.is_none());
        assert_eq!(session.audio_return.attempts, 0);

        session.stop().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Play `loops` cycles as the server: consume 480 frames per step, move
    /// `clock` (pacing each step by `pace` of wall time), refill the queue;
    /// panics when the session cannot refill for 2 s.
    fn play_loops(
        session: &mut VideoAudioSession,
        output: &crate::recovery::test_output::TestOutput,
        clock: &std::sync::atomic::AtomicU64,
        loops: u64,
        pace: Duration,
    ) {
        use std::sync::atomic::Ordering;
        let length = session.period_hint.expect("header loop length");
        let fill = |session: &mut VideoAudioSession, audible: u64| {
            let deadline = Instant::now() + Duration::from_secs(2);
            while output.queued() + 480 <= output.capacity() {
                session.tick_output().unwrap();
                assert!(
                    Instant::now() < deadline,
                    "session stalled with {} queued frames at audible frame {audible} \
                     (loop {} of {length} frames)",
                    output.queued(),
                    audible / length
                );
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        let mut audible = 0;
        fill(session, audible);
        while audible < loops * length {
            clock.fetch_add(480, Ordering::AcqRel);
            assert!(output.consume(480), "gap at audible frame {audible}");
            audible += 480;
            std::thread::sleep(pace);
            fill(session, audible);
        }
    }

    /// A temporary video-only fallback must let audio recover after a backoff.
    /// Recovery starts from the running video clock to keep sound and picture in sync.
    #[test]
    fn transient_video_fallback_reopens_audio_after_backoff() {
        let (dir, mut session, output, _length) = looping_session("audio-return");
        let fill = |session: &mut VideoAudioSession| {
            let deadline = Instant::now() + Duration::from_secs(2);
            while output.queued() + 480 <= output.capacity() {
                session.tick_output().unwrap();
                assert!(
                    Instant::now() < deadline,
                    "session stalled with {} queued audio frames",
                    output.queued()
                );
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        fill(&mut session);
        assert!(output.running(), "a full queue starts the stream");
        for block in 0..20 {
            assert!(output.consume(480), "audio underrun at block {block}");
            fill(&mut session);
        }
        assert!(
            session.recovery_snapshot().media_position > Duration::ZERO,
            "test playback must advance the audible clock"
        );

        session.enter_video_fallback().unwrap();
        let anchor = session.recovery_snapshot().media_position;
        let entered = Instant::now();
        let min_backoff = Duration::from_millis(1500);
        let timeout = Duration::from_secs(4);
        let deadline = entered + timeout;
        let recovery = loop {
            if Instant::now() >= deadline {
                break None;
            }
            session.tick_output().unwrap();
            let snapshot = session.recovery_snapshot();
            let elapsed = entered.elapsed();
            if elapsed < min_backoff {
                assert!(
                    !snapshot.recovering,
                    "audio recovery started too early after {elapsed:?}, expected at least {min_backoff:?}"
                );
            }
            if snapshot.recovering {
                // Stop ticking before recovery opens a real Pulse playback stream.
                break Some((elapsed, snapshot));
            }
            std::thread::sleep(Duration::from_millis(5));
        };

        session.stop().unwrap();
        std::fs::remove_dir_all(dir).unwrap();

        let (elapsed, snapshot) = recovery
            .expect("audio recovery did not start within 4 s of entering video-only fallback");
        assert!(
            elapsed >= min_backoff,
            "audio recovery started after {elapsed:?}, expected at least {min_backoff:?}"
        );
        let position = snapshot.media_position;
        let latest = anchor + elapsed + Duration::from_millis(500);
        assert!(
            position >= anchor,
            "audio recovery position {position:?} is behind fallback anchor {anchor:?}"
        );
        assert!(
            position <= latest,
            "audio recovery position {position:?} is ahead of the allowed fallback position {latest:?}"
        );
    }

    /// After an interruption the sound resumes behind the last frame of the clip, where
    /// neither stream has anything left to decode. That pass says nothing about the length
    /// of a cycle, whether or not one was measured before.
    #[test]
    fn a_return_behind_the_last_frame_does_not_change_the_loop_length() {
        use std::sync::atomic::AtomicU64;
        for heard in [0, 2] {
            // Frames at 0 s and 1 s, sound until 0.5 s: from 1 s to 2 s nothing is left.
            let (dir, mut session, output, length) =
                looping_clip(&format!("tail-{heard}"), 1, "2", "0.5");
            let clock = AtomicU64::new(0);
            play_loops(&mut session, &output, &clock, heard, Duration::ZERO);
            let measured = session.cycle;
            let position = heard * length + 52_800;
            session.seek_to_media(frame_time(position)).unwrap();
            play_loops(&mut session, &output, &clock, 3, Duration::ZERO);
            let cycle = session.cycle.expect("three cycles measured");
            assert!(cycle.abs_diff(length) < 2_400, "{cycle} vs header {length}");
            assert!(measured.is_none_or(|before| before == cycle));
            session.stop().unwrap();
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    /// A second pause while the sound is still returning from a long one: the queue of the
    /// new stream fills up, and the resume has to start it all the same.
    #[cfg(feature = "test-support")]
    #[test]
    fn a_pause_during_the_return_of_the_sound_does_not_silence_it() {
        let (dir, mut session, output, length) = looping_session("second-pause");
        let clock = std::sync::atomic::AtomicU64::new(0);
        play_loops(&mut session, &output, &clock, 1, Duration::ZERO);
        // The new stream opens before its decoder delivers anything.
        session
            .inject_next_resync_audio_delay(Duration::from_millis(300))
            .unwrap();
        session.seek_to_media(frame_time(length / 4)).unwrap();
        let tick_until = |session: &mut VideoAudioSession, done: &dyn Fn() -> bool| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !done() {
                session.tick_output().unwrap();
                assert!(Instant::now() < deadline, "no progress");
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        tick_until(&mut session, &|| output.opened() == 2);
        session.pause();
        tick_until(&mut session, &|| output.queued() + 480 > output.capacity());
        assert!(!output.running(), "paused");
        session.start();
        session.tick_output().unwrap();
        assert!(output.running(), "resumed with a full queue");
        play_loops(&mut session, &output, &clock, 1, Duration::ZERO);
        session.stop().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The server ran dry for a moment: sound and picture wait and go on from the same
    /// place on the same stream.
    #[test]
    fn a_short_starvation_resumes_the_same_stream_where_it_stopped() {
        let (dir, mut session, output, length) = looping_session("starved");
        let clock = std::sync::atomic::AtomicU64::new(0);
        play_loops(&mut session, &output, &clock, 1, Duration::ZERO);
        while output.consume(480) {}
        let held = session.playback_snapshot().played.expect("audible");
        assert!(session.tick_output().is_ok());
        assert!(!session.recovery_snapshot().recovering);
        assert_eq!(session.playback_snapshot().played, Some(held));
        play_loops(&mut session, &output, &clock, 2, Duration::ZERO);
        assert_eq!(output.opened(), 1, "the stream was kept");
        let played = session.playback_snapshot().played.expect("audible");
        assert_eq!(
            saturating_frames(played) - saturating_frames(held),
            (2 * length).next_multiple_of(480),
            "nothing skipped or repeated"
        );
        session.stop().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A stream that stays dry does not hold the picture for long.
    #[test]
    fn a_long_starvation_returns_the_picture_to_its_own_clock() {
        let (dir, mut session, output, _) = looping_session("starved-long");
        let clock = std::sync::atomic::AtomicU64::new(0);
        play_loops(&mut session, &output, &clock, 1, Duration::ZERO);
        while output.consume(480) {}
        let held = session.recovery_snapshot().media_position;
        let started = Instant::now();
        while output.opened() == 1 {
            session.tick_output().unwrap();
            assert!(started.elapsed() < Duration::from_secs(10), "no new stream");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(started.elapsed() >= STARVATION_BOUND);
        assert_eq!(
            session.recovery_snapshot().reason,
            Some(wlr_audio::PlaybackRecoveryReason::Underrun)
        );
        assert!(session.recovery_snapshot().media_position > held);
        session.stop().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The server stops serving without a word: the position stands, nothing runs dry.
    #[test]
    fn a_position_that_stands_still_returns_the_picture_to_its_own_clock() {
        let (dir, mut session, output, _) = looping_session("standing");
        let clock = std::sync::atomic::AtomicU64::new(0);
        play_loops(&mut session, &output, &clock, 1, Duration::ZERO);
        let held = session.recovery_snapshot().media_position;
        let started = Instant::now();
        while output.opened() == 1 {
            session.tick_output().unwrap();
            assert!(started.elapsed() < Duration::from_secs(10), "no new stream");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(started.elapsed() >= STARVATION_BOUND);
        assert!(session.recovery_snapshot().media_position > held);
        session.stop().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The server's audible output frame: what the stream reports as played.
    fn audible_output(session: &VideoAudioSession) -> u64 {
        saturating_frames(session.playback.snapshot().played.unwrap_or_default())
    }

    /// A Video with sound plays
    /// four media loops at 2x and at 0.5x without a gap on the server (the
    /// stretched stream keeps the queue full across every boundary), and the
    /// picture's clock is the audible media position: media advances `rate`
    /// times as fast as the output the server played.
    #[test]
    fn video_sound_plays_four_loops_at_2x_and_half_speed_without_a_gap() {
        use std::sync::{Arc, atomic::AtomicU64};
        for rate in [200_u16, 50] {
            let (dir, mut session, output, _) = looping_session(&format!("rate-{rate}"));
            session.set_playback_rate(rate);
            assert_eq!(session.playback_rate(), rate);
            let clock = Arc::new(AtomicU64::new(0));
            // Four media loops are `4 · length · 100 / rate` output frames.
            let loops = (4 * u64::from(rate)).div_ceil(100).max(1);
            let output_loops = 4 * 100 / u64::from(rate);
            play_loops(
                &mut session,
                &output,
                &clock,
                output_loops.max(1),
                Duration::ZERO,
            );
            let heard = audible_output(&session);
            let media = saturating_frames(session.playback_snapshot().played.expect("audible"));
            let expected = heard * u64::from(rate) / 100;
            assert!(
                media.abs_diff(expected) <= 2 * 512 + 480,
                "rate {rate}: media {media} for {heard} output frames, expected {expected}"
            );
            assert!(
                session.completed_loops() + 1 >= loops.min(4),
                "rate {rate}: {} of four media loops heard",
                session.completed_loops()
            );
            session.stop().unwrap();
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    /// A rate change on the fly: the picture's media clock is continuous at the
    /// switch (no jump back or ahead of what is heard) and then advances at the
    /// new slope; the server never runs dry.
    #[test]
    fn video_sound_rate_change_keeps_the_media_clock_continuous() {
        use std::sync::{Arc, atomic::AtomicU64};
        let (dir, mut session, output, length) = looping_session("rate-switch");
        let clock = Arc::new(AtomicU64::new(0));
        play_loops(&mut session, &output, &clock, 1, Duration::ZERO);
        let before = saturating_frames(session.playback_snapshot().played.expect("audible"));
        let heard_before = audible_output(&session);
        assert!(
            before.abs_diff(heard_before) <= 480,
            "1x: media {before} is the output {heard_before}"
        );
        session.set_playback_rate(200);
        let after_switch = saturating_frames(session.playback_snapshot().played.expect("audible"));
        assert!(
            after_switch.abs_diff(before) <= 480,
            "no jump at the switch: {before} -> {after_switch}"
        );
        play_loops(&mut session, &output, &clock, 1, Duration::ZERO);
        let heard = audible_output(&session) - heard_before;
        let media =
            saturating_frames(session.playback_snapshot().played.expect("audible")) - before;
        // The queued 1x audio (up to the 250 ms queue) plays first, then 2x.
        let queue = output.capacity();
        assert!(
            media + queue >= 2 * heard - queue && media <= 2 * heard,
            "after the switch {media} media frames for {heard} output frames"
        );
        assert!(
            session.completed_loops() >= 1,
            "loop of {length} frames heard"
        );
        session.stop().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The video twin of the producer's exit regression (decision `audio/loop-boundary-last-block-swap`): every
    /// standby holds its EOF for half a loop after its last block. The first
    /// boundary ends on the original decoder's EOF and measures the audio
    /// cycle; from the second on, a boundary that waits for the EOF stalls.
    #[test]
    fn loop_boundaries_never_wait_for_the_previous_audio_decoder_exit() {
        use std::sync::{Arc, atomic::AtomicU64};
        let (dir, mut session, output, length) = looping_session("audio-exit");
        let clock = Arc::new(AtomicU64::new(0));
        session.standby.hold_eof(Arc::clone(&clock), length / 2);
        play_loops(&mut session, &output, &clock, 5, Duration::from_millis(1));
        assert!(session.audio_cycle.is_some(), "a measured audio cycle");
        assert!(session.completed_loops() >= 4, "four boundaries were heard");
        session.stop().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The audio standby starts only the lead before the end of its cycle
    /// (decision `audio/loop-boundary-last-block-swap`) and a start latency shorter than the lead still gives a
    /// seamless boundary. Lead L/4, latency L/8; the standby started at
    /// activation under the default lead is replaced.
    #[test]
    fn audio_standby_starts_only_the_lead_before_the_end() {
        use std::sync::{Arc, atomic::AtomicU64};
        let (dir, mut session, output, length) = looping_session("audio-lead");
        let lead = length / 4;
        let clock = Arc::new(AtomicU64::new(0));
        session.standby.stop().unwrap();
        session.standby.started_at.clear();
        session.standby.lead = Some(lead);
        session.standby.start_delay = Some((Arc::clone(&clock), lead / 2));
        play_loops(&mut session, &output, &clock, 4, Duration::ZERO);
        let hint = session.audio.length_hint_frames().expect("header duration");
        let cycle = session.audio_cycle.unwrap_or(hint).min(hint);
        let started = session.standby.started_at.clone();
        assert!(started.len() >= 3, "one start per cycle: {started:?}");
        assert!(
            started.iter().all(|&position| position + lead >= cycle),
            "every start within the lead before the end of {cycle}: {started:?}"
        );
        assert!(
            session.completed_loops() >= 3,
            "three boundaries were heard"
        );
        session.stop().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }
}
