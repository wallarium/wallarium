//! Host-polled retirement and reconnect of video and scene sound, by the
//! shared reopen policy `wlr_audio::reopen` (decision `audio/one-reopen-policy`).
use std::{
    cell::Cell,
    time::{Duration, Instant},
};
use wlr_audio::reopen::{self, ReopenBackoff};
use wlr_audio::{
    AudioError, BufferRequest, Playback, PlaybackOptions, PlaybackRecoveryReason,
    PlaybackRetirement, PlaybackSnapshot, PlaybackState, SubmitStatus, UnderrunPolicy,
};
/// Observable generation/anchor handoff; frames from an older generation must be discarded.
#[derive(Debug, Clone)]
pub struct AudioRecoverySnapshot {
    /// Process-wide unique current native playback owner generation.
    pub generation: u64,
    /// Current media position, including video-only outage progression.
    pub media_position: Duration,
    /// True while retiring, backing off, connecting or preparing resynchronized PCM.
    pub recovering: bool,
    /// Most recent operational recovery reason, retained through reconnect.
    pub reason: Option<PlaybackRecoveryReason>,
    /// Consecutive reconnect attempts, with backoff capped at two seconds.
    pub attempts: u32,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RecoveryStep {
    Waiting,
    Reopened,
}
#[cfg(test)]
#[path = "recovery_test_output.rs"]
pub(crate) mod test_output;
/// The native stream; tests may stand in a stream they drain themselves.
#[cfg(not(test))]
type Native = Playback;
#[cfg(test)]
type Native = test_output::Native;
#[derive(Debug)]
pub(crate) struct RecoveringPlayback {
    playback: Native,
    sink: Option<String>,
    group: Option<String>,
    volume: Cell<f32>,
    muted: Cell<bool>,
    pub(crate) recovering: bool,
    retired: bool,
    retry_at: Option<Instant>,
    pub(crate) reason: Option<PlaybackRecoveryReason>,
    backoff: ReopenBackoff,
    creation_error: Option<std::sync::Arc<str>>,
    submitted: Cell<bool>,
    stream: Stream,
}
/// How a session's stream buffers and what it does when it runs dry.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Stream {
    pub(crate) buffer: BufferRequest,
    pub(crate) underrun: UnderrunPolicy,
}
impl RecoveringPlayback {
    pub(crate) fn new_grouped(
        options: PlaybackOptions,
        group: Option<String>,
        stream: Stream,
    ) -> Result<Self, AudioError> {
        let playback = create_playback(options.clone(), group.as_deref(), stream)?;
        Ok(Self {
            playback,
            sink: options.sink,
            group,
            volume: Cell::new(options.volume),
            muted: Cell::new(options.muted),
            recovering: false,
            retired: false,
            retry_at: None,
            reason: None,
            backoff: ReopenBackoff::default(),
            creation_error: None,
            submitted: Cell::new(false),
            stream,
        })
    }
    /// A playback whose stream the test drains (see [`test_output::TestOutput`]).
    #[cfg(test)]
    pub(crate) fn simulated(output: test_output::TestOutput) -> Self {
        Self {
            playback: Native::Test(output),
            sink: None,
            group: None,
            volume: Cell::new(1.),
            muted: Cell::new(false),
            recovering: false,
            retired: false,
            retry_at: None,
            reason: None,
            backoff: ReopenBackoff::default(),
            creation_error: None,
            submitted: Cell::new(false),
            stream: Stream {
                buffer: BufferRequest::CONTINUOUS,
                underrun: UnderrunPolicy::Hold,
            },
        }
    }
    pub(crate) fn begin(&mut self) {
        if !self.recovering {
            let snapshot = self.playback.snapshot();
            // A stream that holds through an underrun leaves it to its host to give up.
            self.reason = snapshot.recovery_reason.or_else(|| {
                (snapshot.state == PlaybackState::Underrun)
                    .then_some(PlaybackRecoveryReason::Underrun)
            });
            self.recovering = true;
            self.retired = false;
            self.retry_at = None;
            self.backoff.interrupted();
        }
    }
    /// Reopens begun since the stream last played healthy.
    pub(crate) fn attempts(&self) -> u32 {
        self.backoff.attempts()
    }
    pub(crate) fn ready_to_reopen(&self, now: Instant) -> bool {
        reopen_allowed(self.retired, true, self.retry_at, now)
    }
    pub(crate) fn poll_recovery(
        &mut self,
        now: Instant,
        owners_ready: bool,
    ) -> Result<RecoveryStep, AudioError> {
        if !self.retired {
            let retirement = self.playback.poll_retire();
            let final_reason = self.playback.snapshot().recovery_reason;
            let Some(retry) = retirement_retry(
                retirement,
                self.reason,
                final_reason,
                self.backoff.attempts(),
            )?
            else {
                return Ok(RecoveryStep::Waiting);
            };
            self.reason = retry.reason;
            self.retired = true;
            self.retry_at = Some(now + retry.delay);
            if std::env::var_os("WLR_AUDIO_CONTINUITY_TRACE").is_some() {
                let at = Instant::now();
                let snapshot = self.playback.snapshot();
                eprintln!(
                    "audio-recovery-trace event=retired-success at={at:?} generation={} reason={:?} final_reason={:?} attempts={} owners_ready={owners_ready} scheduled_delay_ms={} retry_at={:?}",
                    snapshot.generation,
                    self.reason,
                    snapshot.recovery_reason,
                    self.backoff.attempts(),
                    retry.delay.as_millis(),
                    self.retry_at,
                );
            }
        }
        if !reopen_allowed(self.retired, owners_ready, self.retry_at, now) {
            return Ok(RecoveryStep::Waiting);
        }
        self.backoff.attempt();
        if std::env::var_os("WLR_AUDIO_CONTINUITY_TRACE").is_some() {
            let snapshot = self.playback.snapshot();
            let at = Instant::now();
            eprintln!(
                "audio-recovery-trace event=create-attempt at={at:?} generation={} reason={:?} attempts={} owners_ready={owners_ready} scheduled_delay_ms={} retry_at={:?}",
                snapshot.generation,
                self.reason,
                self.backoff.attempts(),
                retry_delay(self.reason, self.backoff.attempts().saturating_sub(1)).as_millis(),
                self.retry_at,
            );
        }
        match self.reopened() {
            Ok(playback) => {
                self.playback = playback;
                self.submitted.set(false);
                self.recovering = false;
                self.retired = false;
                self.retry_at = None;
                Ok(RecoveryStep::Reopened)
            }
            Err(error) if !reopen_retryable(&error) => Err(error),
            Err(error) => {
                self.creation_error = Some(error.to_string().into());
                self.reason = Some(PlaybackRecoveryReason::BackendUnavailable);
                self.retry_at = Some(now + reopen::delay(self.backoff.attempts()));
                Ok(RecoveryStep::Waiting)
            }
        }
    }
    /// The next stream after the retired one.
    fn reopened(&self) -> Result<Native, AudioError> {
        #[cfg(test)]
        if let Native::Test(output) = &self.playback {
            output.reopen();
            return Ok(Native::Test(output.clone()));
        }
        create_playback(
            PlaybackOptions {
                sink: self.sink.clone(),
                volume: self.volume.get(),
                muted: self.muted.get(),
            },
            self.group.as_deref(),
            self.stream,
        )
    }
    pub(crate) fn snapshot(&self) -> PlaybackSnapshot {
        let mut snapshot = self.playback.snapshot();
        if let Some(error) = &self.creation_error {
            snapshot.error = Some(std::sync::Arc::clone(error));
        }
        snapshot
    }
    pub(crate) fn confirm_healthy(&mut self, now: Instant) {
        let snapshot = self.playback.snapshot();
        let playing =
            snapshot.state == wlr_audio::PlaybackState::Playing && snapshot.played.is_some();
        if self.backoff.observe_playing(playing, now) {
            self.creation_error = None;
        }
    }
    pub(crate) fn poll_retire(&mut self) -> Result<Option<PlaybackRetirement>, AudioError> {
        self.playback.poll_retire()
    }
    pub(crate) fn submit(&self, s: &[f32], pts: Duration) -> Result<SubmitStatus, AudioError> {
        let status = self.playback.submit(s, pts)?;
        if status == SubmitStatus::Accepted {
            self.submitted.set(true);
        }
        Ok(status)
    }
    pub(crate) fn has_submitted(&self) -> bool {
        self.submitted.get()
    }
    pub(crate) fn start(&self) {
        self.playback.start();
    }
    pub(crate) fn pause(&self) {
        self.playback.pause();
    }
    pub(crate) fn set_volume(&self, gain: f32) -> Result<(), AudioError> {
        self.playback.set_volume(gain)?;
        self.volume.set(gain);
        Ok(())
    }
    pub(crate) fn set_muted(&self, muted: bool) {
        self.muted.set(muted);
        self.playback.set_muted(muted);
    }
    pub(crate) fn retire(&mut self) -> Result<PlaybackRetirement, AudioError> {
        self.playback.retire()
    }
}
struct RetirementRetry {
    reason: Option<PlaybackRecoveryReason>,
    delay: Duration,
}
fn retirement_retry(
    retirement: Result<Option<PlaybackRetirement>, AudioError>,
    earlier_reason: Option<PlaybackRecoveryReason>,
    final_reason: Option<PlaybackRecoveryReason>,
    attempts: u32,
) -> Result<Option<RetirementRetry>, AudioError> {
    let Some(_) = retirement? else {
        return Ok(None);
    };
    // A producer can observe the underflow atomic before the worker publishes
    // its reason. Fill only a missing reason after the actual successful join.
    let reason = earlier_reason.or(final_reason);
    Ok(Some(RetirementRetry {
        reason,
        delay: retry_delay(reason, attempts),
    }))
}
fn retry_delay(reason: Option<PlaybackRecoveryReason>, attempts: u32) -> Duration {
    reopen::retry_delay(reason == Some(PlaybackRecoveryReason::Underrun), attempts)
}
fn reopen_allowed(
    retired: bool,
    owners_ready: bool,
    retry_at: Option<Instant>,
    now: Instant,
) -> bool {
    retired && owners_ready && retry_at.is_some_and(|at| now >= at)
}
fn create_playback(
    options: PlaybackOptions,
    group: Option<&str>,
    stream: Stream,
) -> Result<Native, AudioError> {
    let group = group.map(str::to_owned);
    let playback = Playback::open(options, group, stream.buffer, stream.underrun)?;
    #[cfg(test)]
    let playback = Native::Pulse(playback);
    Ok(playback)
}

/// Invalid options and a missing native backend never heal by waiting; only a
/// backend, timeout or I/O failure is retried with backoff.
fn reopen_retryable(error: &AudioError) -> bool {
    !matches!(error, AudioError::Input(_) | AudioError::Unsupported(_))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn first_underrun_retry_requires_successful_retirement_and_all_owners() {
        use PlaybackRecoveryReason::{
            BackendUnavailable, DefaultOutputChanged, SuspendGap, Underrun,
        };
        let retired = || {
            Ok(Some(PlaybackRetirement {
                operational_fault: Some("known operational fault".into()),
            }))
        };
        // The actual production retirement decision sees a reason published only
        // after begin(), and never overwrites an earlier concrete first reason.
        let late = retirement_retry(retired(), None, Some(Underrun), 0)
            .unwrap()
            .unwrap();
        assert_eq!(late.reason, Some(Underrun));
        assert_eq!(late.delay, Duration::ZERO);
        let early = retirement_retry(retired(), Some(BackendUnavailable), Some(Underrun), 0)
            .unwrap()
            .unwrap();
        assert_eq!(early.reason, Some(BackendUnavailable));
        assert_eq!(early.delay, Duration::from_millis(250));
        for reason in [
            None,
            Some(BackendUnavailable),
            Some(DefaultOutputChanged),
            Some(SuspendGap),
        ] {
            assert_eq!(
                retirement_retry(retired(), reason, None, 0)
                    .unwrap()
                    .unwrap()
                    .delay,
                Duration::from_millis(250)
            );
        }
        for (attempt, ms) in [(1, 500), (2, 1000), (3, 2000), (4, 2000)] {
            assert_eq!(
                retirement_retry(retired(), Some(Underrun), None, attempt)
                    .unwrap()
                    .unwrap()
                    .delay,
                Duration::from_millis(ms)
            );
        }
        let now = Instant::now();
        assert!(!reopen_allowed(false, true, Some(now), now));
        assert!(!reopen_allowed(true, false, Some(now), now));
        assert!(!reopen_allowed(true, true, None, now));
        assert!(reopen_allowed(true, true, Some(now), now));
        assert!(!reopen_allowed(true, true, Some(now + early.delay), now));
        assert!(reopen_allowed(
            true,
            true,
            Some(now + early.delay),
            now + early.delay
        ));
        for _ in 0..3 {
            assert!(
                retirement_retry(Ok(None), None, Some(Underrun), 0)
                    .unwrap()
                    .is_none()
            );
            assert!(!reopen_allowed(false, true, Some(now), now));
        }
        for error in [
            AudioError::Backend("worker panic/disconnect failure".into()),
            AudioError::Timeout("joining playback"),
        ] {
            assert!(retirement_retry(Err(error), None, Some(Underrun), 0).is_err());
            assert!(!reopen_allowed(false, true, Some(now), now));
        }
        // A new creation failure remains BackendUnavailable, with the existing
        // attempt1 backoff; an old Underrun never pins later retries to zero.
        let failed_creation =
            retirement_retry(retired(), Some(BackendUnavailable), Some(Underrun), 1)
                .unwrap()
                .unwrap();
        assert_eq!(failed_creation.reason, Some(BackendUnavailable));
        assert_eq!(failed_creation.delay, Duration::from_millis(500));
    }
    #[test]
    fn missing_backend_and_invalid_options_are_not_retried() {
        assert!(!reopen_retryable(&AudioError::Unsupported("no backend")));
        assert!(!reopen_retryable(&AudioError::Input("bad sink")));
        assert!(reopen_retryable(&AudioError::Backend("server gone".into())));
        assert!(reopen_retryable(&AudioError::Timeout("connect")));
    }
}
