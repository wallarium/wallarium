//! One cancellation and progress budget shared by every source in a CPU-only preparation.
use crate::VideoError;
use crate::frame::FrameUnavailable;
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

/// Longest wait without progress. A host short of CPU starts and runs FFmpeg several times
/// slower; twelve processes of two videos on a fifth of a core each finish well within it
/// (decision `video/preparation-counts-progress`).
const STALL_LIMIT: Duration = Duration::from_secs(10);
/// Longest preparation however steady its progress. It ends before the 30 s that the
/// manager gives a candidate, so the reason comes from here and names the stage.
const TOTAL_LIMIT: Duration = Duration::from_secs(25);

/// What a preparation waits for; a timeout names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrepareStage {
    /// Copying packed media into private files.
    Snapshot,
    /// Reading the container and stream headers.
    Probe,
    /// Decoding the first video frame.
    FirstFrame,
    /// Decoding the first sound block, or the tail that gives the loop length.
    Sound,
}
impl PrepareStage {
    fn name(self) -> &'static str {
        match self {
            Self::Snapshot => "copying the media file",
            Self::Probe => "reading the media headers",
            Self::FirstFrame => "decoding the first video frame",
            Self::Sound => "decoding the sound",
        }
    }
}

/// Cloneable cancellation sharing one preparation budget: a limit on the time without
/// progress and a limit on the whole preparation.
#[derive(Debug, Clone)]
pub struct PrepareCancel {
    cancelled: Arc<AtomicBool>,
    /// The stop request of the whole process or group, which its owner sets.
    stop: Option<Arc<AtomicBool>>,
    started: Instant,
    /// Nanoseconds from `started` to the last progress of any clone.
    progress: Arc<AtomicU64>,
    stall: Duration,
    total: Duration,
}
impl PrepareCancel {
    /// Start one budget: ten seconds without progress, twenty-five in all.
    pub fn new() -> Self {
        Self::with_limits(STALL_LIMIT, TOTAL_LIMIT)
    }
    /// [`Self::new`] that also ends as cancelled once `stop` is set: a probe blocks the
    /// thread that would otherwise notice the request.
    pub fn stopped_by(stop: Arc<AtomicBool>) -> Self {
        Self {
            stop: Some(stop),
            ..Self::new()
        }
    }
    /// Start one budget of `budget` in all, whatever the progress.
    pub fn within(budget: Duration) -> Self {
        Self::with_limits(budget, budget)
    }
    pub(crate) fn with_limits(stall: Duration, total: Duration) -> Self {
        Self {
            cancelled: Arc::new(AtomicBool::new(false)),
            stop: None,
            started: Instant::now(),
            progress: Arc::new(AtomicU64::new(0)),
            stall,
            total,
        }
    }
    /// The preparation moved on: data arrived or a step ended.
    pub fn progress(&self) {
        self.progress_at(Instant::now());
    }
    /// Progress observed at `at`; an older observation changes nothing.
    pub(crate) fn progress_at(&self, at: Instant) {
        let elapsed = at.saturating_duration_since(self.started).as_nanos();
        self.progress
            .fetch_max(u64::try_from(elapsed).unwrap_or(u64::MAX), Ordering::AcqRel);
    }
    // Diagnostic checks retain the exact original error and budget. Owner
    // arguments contain only bounded scalar state, never source paths or media.
    pub(crate) fn check_stage(
        &self,
        stage: PrepareStage,
        started: Instant,
        owner: std::fmt::Arguments<'_>,
    ) -> Result<(), VideoError> {
        self.check_stage_with(stage, started, |budget_elapsed, stage_elapsed| {
            if std::env::var_os("WLR_AUDIO_PREPARATION_DIAGNOSTICS")
                .is_some_and(|value| value == "1")
            {
                use std::io::Write;
                let _ = writeln!(
                    std::io::stderr().lock(),
                    "audio-preparation-timeout stage={stage:?} budget_elapsed_us={} stage_elapsed_us={} {owner}",
                    budget_elapsed.as_micros(), stage_elapsed.as_micros(),
                );
            }
        })
    }

    fn check_stage_with(
        &self,
        stage: PrepareStage,
        started: Instant,
        on_timeout: impl FnOnce(Duration, Duration),
    ) -> Result<(), VideoError> {
        let result = self.check(stage);
        if matches!(result, Err(VideoError::Timeout(_))) {
            let now = Instant::now();
            on_timeout(
                now.saturating_duration_since(self.started),
                now.saturating_duration_since(started),
            );
        }
        result
    }

    /// Cancel all probes/first-data waits using this preparation owner.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }
    /// Check cancellation and both limits while waiting in `stage`.
    ///
    /// Checks and clones never extend the budget; only progress does, up to the overall
    /// limit. Use the same control across snapshot copying, probing and first-data waits.
    /// # Errors
    /// Explicit cancellation, or a timeout that names `stage`.
    pub fn check(&self, stage: PrepareStage) -> Result<(), VideoError> {
        let stop = self.stop.as_deref();
        if self.cancelled.load(Ordering::Acquire)
            || stop.is_some_and(|stop| stop.load(Ordering::Acquire))
        {
            return Err(VideoError::Cancelled);
        }
        let progress = Duration::from_nanos(self.progress.load(Ordering::Acquire));
        let elapsed = self.started.elapsed();
        if elapsed >= self.total || elapsed.saturating_sub(progress) >= self.stall {
            return Err(VideoError::Timeout(stage.name()));
        }
        Ok(())
    }
}
impl Default for PrepareCancel {
    fn default() -> Self {
        Self::new()
    }
}

pub(crate) fn first_audio(
    decoder: &mut crate::AudioDecoder,
    control: &PrepareCancel,
) -> Result<crate::AudioBlock, VideoError> {
    let started = Instant::now();
    loop {
        decoder.check_preparation(control, PrepareStage::Sound, started)?;
        match decoder.poll_block()? {
            crate::AudioPoll::Block(block) => {
                control.progress();
                return Ok(block);
            }
            crate::AudioPoll::Eof => return Err(VideoError::Protocol("empty prepared audio")),
            crate::AudioPoll::Pending => std::thread::sleep(Duration::from_millis(1)),
        }
    }
}
pub(crate) fn first_video(
    decoder: &mut crate::VideoDecoder,
    control: &PrepareCancel,
) -> Result<crate::MediaFrame, VideoError> {
    loop {
        control.check(PrepareStage::FirstFrame)?;
        match crate::MediaFrame::from_poll(decoder.poll_frame()?) {
            Ok(frame) => return Ok(frame),
            Err(FrameUnavailable::Eof) => {
                return Err(VideoError::Protocol("empty prepared video"));
            }
            Err(FrameUnavailable::Pending) => std::thread::sleep(Duration::from_millis(1)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn expired() -> PrepareCancel {
        PrepareCancel::within(Duration::ZERO)
    }

    /// `control` as it is `elapsed` after its start.
    fn aged(control: PrepareCancel, elapsed: Duration) -> PrepareCancel {
        PrepareCancel {
            started: Instant::now().checked_sub(elapsed).expect("uptime"),
            ..control
        }
    }

    #[test]
    fn progress_extends_the_wait_up_to_the_overall_limit_and_the_stage_is_named() {
        let secs = Duration::from_secs;
        let limits = || PrepareCancel::with_limits(secs(10), secs(25));
        let stalled = aged(limits(), secs(11));
        assert_eq!(
            stalled.check(PrepareStage::Probe).unwrap_err().to_string(),
            "video timeout: reading the media headers"
        );
        assert_eq!(
            stalled
                .check(PrepareStage::FirstFrame)
                .unwrap_err()
                .to_string(),
            "video timeout: decoding the first video frame"
        );
        // A slow host: every step ends, only later. A clone reports it.
        let slow = aged(limits(), secs(20));
        slow.clone().progress_at(slow.started + secs(12));
        slow.check(PrepareStage::Sound).expect("progress 8 s ago");
        // An older observation does not take progress back.
        slow.progress_at(slow.started + secs(3));
        slow.check(PrepareStage::Sound).expect("progress 8 s ago");
        let endless = aged(limits(), secs(26));
        endless.progress();
        assert!(matches!(
            endless.check(PrepareStage::Sound),
            Err(VideoError::Timeout("decoding the sound"))
        ));
    }

    #[test]
    fn timeout_diagnostic_observes_original_budget_once_without_consuming_error() {
        let owner = aged(PrepareCancel::new(), Duration::from_secs(11));
        let shared = owner.clone();
        let mut records = Vec::new();
        let result =
            shared.check_stage_with(PrepareStage::Sound, Instant::now(), |budget, stage| {
                records.push((budget, stage));
            });
        assert!(matches!(
            result,
            Err(VideoError::Timeout("decoding the sound"))
        ));
        assert_eq!(records.len(), 1, "one record at the failing check");
        assert!(records[0].0 >= Duration::from_secs(11));
        assert!(records[0].1 < records[0].0);
        assert!(
            shared.check(PrepareStage::Sound).is_err(),
            "diagnosis cannot renew budget"
        );
    }

    #[test]
    fn diagnostic_does_not_run_on_success_or_cancellation() {
        let control = PrepareCancel::new();
        control
            .check_stage_with(PrepareStage::Sound, Instant::now(), |_, _| {
                panic!("successful check diagnosed")
            })
            .expect("unexpired budget");
        control.cancel();
        let result = control.check_stage_with(PrepareStage::Sound, Instant::now(), |_, _| {
            panic!("cancellation diagnosed as timeout")
        });
        assert!(matches!(result, Err(VideoError::Cancelled)));
    }

    #[test]
    fn first_pcm_timeout_preserves_owned_decoder_until_explicit_retirement() {
        let (mut decoder, release) =
            crate::audio::controlled_first_audio(Ok(crate::AudioPoll::Block(crate::AudioBlock {
                samples: vec![0.25; 960],
                source_pts_ns: 0,
            })));
        let result = first_audio(&mut decoder, &expired());
        assert!(matches!(
            result,
            Err(VideoError::Timeout("decoding the sound"))
        ));
        assert!(
            decoder.retirement_pending(),
            "diagnosis must not join or detach owner"
        );
        assert!(
            matches!(decoder.poll_block(), Ok(crate::AudioPoll::Block(_))),
            "diagnostic check must not consume queued PCM"
        );
        release.send(()).expect("release real owned decoder worker");
        decoder.stop().expect("explicit decoder retirement");
        assert!(!decoder.retirement_pending());
    }

    #[test]
    fn snapshot_preparation_uses_the_expired_budget_without_reset() {
        let shared = expired();
        // Invalid empty input also ensures an accidental fresh control would
        // return the count error instead of hiding behind a real probe timeout.
        let failure =
            crate::SceneSoundSession::prepare_owned_snapshot_cancellable(Vec::new(), &shared)
                .unwrap_err();
        assert!(matches!(
            failure.error(),
            crate::SceneSoundError::Source {
                index: 0,
                error: VideoError::Timeout(_)
            }
        ));
        assert!(!failure.retirement_pending());
        assert!(shared.check(PrepareStage::Sound).is_err());
    }

    #[test]
    fn the_stop_request_of_the_source_cancels_and_a_cancel_leaves_it_alone() {
        let stop = Arc::new(AtomicBool::new(false));
        let cancelled = PrepareCancel::stopped_by(Arc::clone(&stop));
        cancelled.cancel();
        assert!(!stop.load(Ordering::Acquire));
        let stopped = PrepareCancel::stopped_by(Arc::clone(&stop)).clone();
        stopped.check(PrepareStage::Probe).expect("not stopped yet");
        stop.store(true, Ordering::Release);
        assert!(matches!(
            stopped.check(PrepareStage::Probe),
            Err(VideoError::Cancelled)
        ));
    }

    #[test]
    fn clones_share_cancel_and_progress() {
        let owner = aged(PrepareCancel::new(), Duration::from_secs(11));
        let other = owner.clone();
        assert!(owner.check(PrepareStage::Probe).is_err());
        other.progress();
        owner
            .check(PrepareStage::Probe)
            .expect("progress of a clone");
        other.cancel();
        assert!(matches!(
            owner.check(PrepareStage::Probe),
            Err(VideoError::Cancelled)
        ));
    }
}
