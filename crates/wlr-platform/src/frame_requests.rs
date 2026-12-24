//! Surface requests that go with one presented frame (decision
//! `power/divisor-vblank-lock`), behind a seam so a test counts them; the
//! Wayland loop implements it on its surface.
//!
//! One `wl_surface.commit` per frame: the frame callback and presentation
//! feedback are double-buffered state, requested right before the present so
//! the presenter's buffer commit carries them. No commit of their own.

use crate::schedule::Schedule;

/// Per-frame requests on the presented surface.
pub(crate) trait FrameRequests {
    /// `wl_surface.frame`: double-buffered, it applies with the next commit.
    fn frame_callback(&mut self, sequence: u64);
    /// `wp_presentation.feedback` for frame number `frame`; it too applies
    /// with the next commit. `purpose` says who reads its events.
    fn presentation_feedback(&mut self, frame: u64, purpose: FeedbackUse);
}

/// Who a frame's `wp_presentation.feedback` is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FeedbackUse {
    /// The schedule paces by it (and the cadence probe logs it).
    Schedule,
    /// Only the cadence probe (`sim` feature, `WLR_CADENCE_PROBE`) logs it;
    /// the schedule never sees its events.
    ProbeOnly,
}

/// The one feedback request of a frame, if any: the schedule's when it wants
/// one, else the probe's when the probe is on. Never both: two feedback
/// objects on one commit repeat the same `presented` event.
pub(crate) fn feedback_request(schedule_wants: bool, probe: bool) -> Option<FeedbackUse> {
    if schedule_wants {
        Some(FeedbackUse::Schedule)
    } else if probe {
        Some(FeedbackUse::ProbeOnly)
    } else {
        None
    }
}

/// Tracks the requests for one surface, including retries of the same frame.
#[derive(Debug, Default)]
pub(crate) struct RequestedFrame {
    frame: Option<u64>,
    callback_sequence: u64,
}

impl RequestedFrame {
    /// A skipped or pending attempt can reuse its requests until a commit
    /// consumes them. Return true when this attempt sends a new set.
    pub(crate) fn before_present(
        &mut self,
        schedule: &Schedule,
        probe: bool,
        requests: &mut impl FrameRequests,
    ) -> bool {
        let frame = schedule.frame_id();
        if self.frame == Some(frame) {
            return false;
        }
        self.frame = Some(frame);
        self.callback_sequence += 1;
        requests.frame_callback(self.callback_sequence);
        if let Some(purpose) = feedback_request(schedule.wants_feedback(), probe) {
            requests.presentation_feedback(frame, purpose);
        }
        true
    }

    /// A state-only commit takes the requests off the pending surface state.
    /// Its callback can still give permission until a new request supersedes it.
    pub(crate) fn state_only_commit(&mut self) {
        self.frame = None;
    }

    pub(crate) fn accepts_callback(&self, sequence: u64) -> bool {
        self.callback_sequence == sequence
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schedule::{Backend, pacing};
    use crate::{FpsMode, PresentOutcome, RefreshDivisor};
    use std::time::{Duration, Instant};

    /// Counts requests and plays the compositor: a frame callback that a
    /// commit carried answers 0.3 ms after the next vblank.
    #[derive(Default)]
    struct Counter {
        commits: usize,
        callbacks: usize,
        feedback: usize,
        probe_feedback: usize,
        callback_pending: Option<u64>,
        feedback_pending: Option<(u64, FeedbackUse)>,
    }

    impl FrameRequests for Counter {
        fn frame_callback(&mut self, sequence: u64) {
            self.callbacks += 1;
            self.callback_pending = Some(sequence);
        }
        fn presentation_feedback(&mut self, frame: u64, purpose: FeedbackUse) {
            match purpose {
                FeedbackUse::Schedule => self.feedback += 1,
                FeedbackUse::ProbeOnly => self.probe_feedback += 1,
            }
            self.feedback_pending = Some((frame, purpose));
        }
    }

    impl Counter {
        /// A `wl_surface.commit` carries the pending requests.
        fn commit(&mut self) -> (Option<u64>, Option<(u64, FeedbackUse)>) {
            self.commits += 1;
            (self.callback_pending.take(), self.feedback_pending.take())
        }
    }

    /// Requests of `frames` frames on `refresh_mhz` under `max_fps`/`mode`,
    /// driven through the real [`Schedule`] at 0.1 ms steps; the presenter's
    /// buffer commit is one [`Counter::commit`], the only commit a frame may
    /// make.
    fn requests(
        max_fps: u32,
        mode: FpsMode,
        refresh_mhz: u32,
        frames: usize,
        probe: bool,
    ) -> Counter {
        let base = Instant::now();
        let period = Duration::from_secs_f64(1000.0 / f64::from(refresh_mhz));
        let mut schedule = Schedule::new(base, max_fps, Backend::Feedback);
        schedule.set_period(Some(period));
        schedule.set_pacing(pacing(max_fps, mode, Some(refresh_mhz), None));
        let mut counter = Counter::default();
        let mut callback_at: Option<Instant> = None;
        let mut requested = RequestedFrame::default();
        let mut retried = false;
        let mut presented = 0;
        let step = Duration::from_micros(100);
        let mut now = base;
        while presented < frames {
            now += step;
            if callback_at.is_some_and(|at| at <= now) {
                schedule.permission = true;
                callback_at = None;
            }
            if schedule.ready(now) {
                requested.before_present(&schedule, probe, &mut counter);
                // Every tenth frame the first attempt is skipped: no commit,
                // and the retry makes no second set of requests.
                if presented.is_multiple_of(10) && !retried {
                    retried = true;
                    assert!(!schedule.completed(now, now, PresentOutcome::Skipped));
                    continue;
                }
                retried = false;
                let (callback, _) = counter.commit(); // the presenter's buffer commit
                let done = now + Duration::from_millis(2);
                assert!(schedule.completed(now, done, PresentOutcome::Presented));
                presented += 1;
                if callback.is_some_and(|sequence| requested.accepts_callback(sequence)) {
                    let next = (now.duration_since(base).as_nanos() / period.as_nanos() + 1) as u32;
                    callback_at = Some(base + period * next + Duration::from_micros(300));
                }
            }
        }
        assert_eq!(counter.callbacks, presented, "one frame callback a frame");
        counter
    }

    #[test]
    fn resize_consuming_skipped_frame_requests_leaves_the_retry_its_own_callback() {
        for callback_before_retry in [true, false] {
            let start = Instant::now();
            let mut schedule = Schedule::new(start, 30, Backend::Feedback);
            schedule.set_period(crate::schedule::refresh_period(Some(120_000)));
            schedule.set_pacing(pacing(30, FpsMode::Cap, Some(120_000), None));
            schedule.held_commit = true;
            assert!(schedule.holds_commit());
            assert!(schedule.ready(start));

            let mut requested = RequestedFrame::default();
            let mut surface = Counter::default();
            let frame = schedule.frame_id();
            assert!(requested.before_present(&schedule, false, &mut surface));
            let skipped = start + Duration::from_millis(8);
            assert!(!schedule.completed(start, skipped, PresentOutcome::Skipped));

            requested.state_only_commit();
            let (resize_callback, resize_feedback) = surface.commit();
            let resize_callback = resize_callback.expect("resize commit took the skipped callback");
            assert_eq!(resize_feedback, Some((frame, FeedbackUse::Schedule)));
            if callback_before_retry {
                assert!(requested.accepts_callback(resize_callback));
                schedule.permission = true;
            }

            let retry = schedule.next_frame;
            let tick = Duration::from_nanos(1);
            assert!(!schedule.ready(retry - tick), "retry backoff still applies");
            assert!(schedule.ready(retry));
            assert_eq!(schedule.frame_id(), frame, "retry uses the same frame ID");
            assert!(requested.before_present(&schedule, false, &mut surface));
            let (buffer_callback, buffer_feedback) = surface.commit();
            let buffer_callback = buffer_callback.expect("retry commit needs a callback");
            assert_eq!(buffer_feedback, Some((frame, FeedbackUse::Schedule)));
            assert!(schedule.completed(retry, retry, PresentOutcome::Presented));

            let next = schedule.next_frame;
            if !callback_before_retry {
                schedule.permission |= requested.accepts_callback(resize_callback);
            }
            assert!(
                !schedule.ready(next),
                "resize callback cannot permit the next frame"
            );
            assert!(requested.accepts_callback(buffer_callback));
            schedule.permission = true;
            assert!(
                !schedule.ready(next - tick),
                "buffer callback cannot bypass pacing"
            );
            assert!(schedule.ready(next));
        }
    }

    #[test]
    fn one_commit_per_frame_and_feedback_only_for_a_divisor() {
        let three = FpsMode::RefreshDivisor(RefreshDivisor::new(3).unwrap());
        let one = FpsMode::RefreshDivisor(RefreshDivisor::new(1).unwrap());
        for (max_fps, mode, refresh_mhz, feedback) in [
            (60, three, 120_000, true),
            (60, one, 120_000, false),
            (100, FpsMode::Cap, 144_000, false),
            (30, FpsMode::Cap, 60_000, true),
        ] {
            let counter = requests(max_fps, mode, refresh_mhz, 300, false);
            assert_eq!(
                counter.commits, 300,
                "{max_fps} {mode:?} {refresh_mhz}: commits for 300 frames"
            );
            assert_eq!(
                counter.feedback,
                if feedback { 300 } else { 0 },
                "{max_fps} {mode:?} {refresh_mhz}: feedback requests"
            );
            assert_eq!(counter.probe_feedback, 0, "no probe, no probe feedback");
        }
    }

    #[test]
    fn the_probe_asks_only_when_the_schedule_does_not() {
        assert_eq!(feedback_request(true, false), Some(FeedbackUse::Schedule));
        assert_eq!(feedback_request(true, true), Some(FeedbackUse::Schedule));
        assert_eq!(feedback_request(false, true), Some(FeedbackUse::ProbeOnly));
        assert_eq!(feedback_request(false, false), None);
    }

    #[test]
    fn with_the_probe_every_frame_gets_exactly_one_feedback() {
        let three = FpsMode::RefreshDivisor(RefreshDivisor::new(3).unwrap());
        let one = FpsMode::RefreshDivisor(RefreshDivisor::new(1).unwrap());
        for (max_fps, mode, refresh_mhz, schedule_wants) in [
            (60, three, 120_000, true),
            (60, one, 120_000, false),
            (100, FpsMode::Cap, 144_000, false),
            (30, FpsMode::Cap, 60_000, true),
        ] {
            let counter = requests(max_fps, mode, refresh_mhz, 300, true);
            assert_eq!(counter.commits, 300, "{max_fps} {mode:?}: commits");
            assert_eq!(
                counter.feedback + counter.probe_feedback,
                300,
                "{max_fps} {mode:?} {refresh_mhz}: one feedback a frame, retries included"
            );
            assert_eq!(
                counter.feedback,
                if schedule_wants { 300 } else { 0 },
                "{max_fps} {mode:?} {refresh_mhz}: the schedule's feedback is unchanged"
            );
        }
    }
}
