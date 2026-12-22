//! One cancellation/deadline budget shared by every source in a CPU-only preparation.
use crate::VideoError;
use crate::frame::FrameUnavailable;
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
/// Cloneable cancellation sharing one overall preparation deadline.
#[derive(Debug, Clone)]
pub struct PrepareCancel {
    cancelled: Arc<AtomicBool>,
    started: Instant,
    deadline: Instant,
}
impl PrepareCancel {
    /// Start one overall budget of five seconds; cloning never extends its deadline.
    pub fn new() -> Self {
        Self::within(Duration::from_secs(5))
    }
    /// Start one overall budget of `budget`; cloning never extends its deadline.
    pub fn within(budget: Duration) -> Self {
        let started = Instant::now();
        Self {
            cancelled: Arc::new(AtomicBool::new(false)),
            started,
            deadline: started + budget,
        }
    }
    // Diagnostic checks retain the exact original error and deadline. Owner
    // arguments contain only bounded scalar state, never source paths or media.
    pub(crate) fn check_stage(
        &self,
        stage: &'static str,
        started: Instant,
        owner: std::fmt::Arguments<'_>,
    ) -> Result<(), VideoError> {
        self.check_stage_with(started, |budget_elapsed, stage_elapsed| {
            if std::env::var_os("WLR_AUDIO_PREPARATION_DIAGNOSTICS")
                .is_some_and(|value| value == "1")
            {
                use std::io::Write;
                let _ = writeln!(
                    std::io::stderr().lock(),
                    "audio-preparation-timeout stage={stage} budget_elapsed_us={} stage_elapsed_us={} {owner}",
                    budget_elapsed.as_micros(), stage_elapsed.as_micros(),
                );
            }
        })
    }

    fn check_stage_with(
        &self,
        started: Instant,
        on_timeout: impl FnOnce(Duration, Duration),
    ) -> Result<(), VideoError> {
        let result = self.check();
        if matches!(result, Err(VideoError::Timeout("preparing audio"))) {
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
    /// Check cancellation and the original shared preparation deadline.
    ///
    /// Repeated checks and cloned controls never restart or extend the budget.
    /// Use the same control across snapshot copying, probing and first-data waits.
    /// # Errors
    /// Explicit cancellation or expiration of the original preparation deadline.
    pub fn check(&self) -> Result<(), VideoError> {
        if self.cancelled.load(Ordering::Acquire) {
            return Err(VideoError::Cancelled);
        }
        if Instant::now() >= self.deadline {
            return Err(VideoError::Timeout("preparing audio"));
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
        decoder.check_preparation(control, "first-pcm", started)?;
        match decoder.poll_block()? {
            crate::AudioPoll::Block(block) => return Ok(block),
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
        control.check()?;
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
    #[test]
    fn timeout_diagnostic_observes_original_budget_once_without_consuming_error() {
        let now = Instant::now();
        let expired = now - Duration::from_millis(1);
        let owner = PrepareCancel {
            started: expired - Duration::from_secs(5),
            deadline: expired,
            ..PrepareCancel::new()
        };
        let shared = owner.clone();
        let mut records = Vec::new();
        let result = shared.check_stage_with(now, |budget, stage| records.push((budget, stage)));
        assert!(matches!(
            result,
            Err(VideoError::Timeout("preparing audio"))
        ));
        assert_eq!(records.len(), 1, "one record at the failing check");
        assert!(records[0].0 >= Duration::from_secs(5));
        assert!(records[0].1 < records[0].0);
        assert_eq!(
            owner.deadline, shared.deadline,
            "diagnosis cannot renew budget"
        );
        assert!(matches!(
            shared.check(),
            Err(VideoError::Timeout("preparing audio"))
        ));
    }

    #[test]
    fn diagnostic_does_not_run_on_success_or_cancellation() {
        let control = PrepareCancel::new();
        control
            .check_stage_with(Instant::now(), |_, _| panic!("successful check diagnosed"))
            .expect("unexpired budget");
        control.cancel();
        let result = control.check_stage_with(Instant::now(), |_, _| {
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
        let control = PrepareCancel {
            deadline: Instant::now() - Duration::from_millis(1),
            ..PrepareCancel::new()
        };
        let result = first_audio(&mut decoder, &control);
        assert!(matches!(
            result,
            Err(VideoError::Timeout("preparing audio"))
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
    fn snapshot_preparation_uses_expired_original_deadline_without_reset() {
        let owner = PrepareCancel {
            deadline: Instant::now() - Duration::from_millis(1),
            ..PrepareCancel::new()
        };
        let shared = owner.clone();
        assert_eq!(owner.deadline, shared.deadline);
        assert!(matches!(
            shared.check(),
            Err(VideoError::Timeout("preparing audio"))
        ));
        // Invalid empty input also ensures an accidental fresh control would
        // return the count error instead of hiding behind a real probe timeout.
        let failure =
            crate::SceneSoundSession::prepare_owned_snapshot_cancellable(Vec::new(), &shared)
                .unwrap_err();
        assert!(matches!(
            failure.error(),
            crate::SceneSoundError::Source {
                index: 0,
                error: VideoError::Timeout("preparing audio")
            }
        ));
        assert!(!failure.retirement_pending());
        assert_eq!(owner.deadline, shared.deadline);
    }

    #[test]
    fn clones_share_cancel_and_deadline() {
        let owner = PrepareCancel::new();
        let other = owner.clone();
        assert_eq!(owner.deadline, other.deadline);
        assert_eq!(owner.deadline - owner.started, Duration::from_secs(5));
        other.cancel();
        assert!(matches!(owner.check(), Err(VideoError::Cancelled)));
    }
}
