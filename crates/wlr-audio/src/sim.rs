//! Deterministic simulated output stream on injected time (feature `sim`).
//!
//! It keeps the contract of the Pulse-backed [`crate::Playback`] that owners
//! depend on: PCM validation and continuity, bounded backpressure, cork without
//! rebasing, both [`UnderrunPolicy`] reactions, sealed drain with its deadline,
//! and release. The test plays the server: it moves time with
//! [`SimulatedOutput::set_now`], [`SimulatedOutput::advance`] and timing replies
//! with [`SimulatedOutput::refresh`]. No thread, sleep or audio device.
//!
//! Model: one server queue of accepted frames consumed in real time while
//! running. Consuming past the last accepted frame is an underrun, except once
//! the final frame is sealed, where it completes the drain. Under `Hold` the
//! position stays at the dry point and resumes once PCM past it exists;
//! timing replies then report the held position, so `played` never goes back.
//! Under `Retire` the generation fails exactly like the native stream.
//! The device plays what the server took [`SimulatedOutput::set_device_latency`] later.
use crate::{
    AudioError, PlaybackFinishReport, PlaybackRecoveryReason, PlaybackRetirement, PlaybackSnapshot,
    PlaybackState, QUEUE_FRAMES, SubmitStatus, UnderrunPolicy,
    frames::{frame_time, saturating_frames},
    playback::{
        FINISH_TIMEOUT, GapVerdict, gap_verdict, next_generation, validate_block, validate_gain,
    },
};
use std::{
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

const UNDERRUN: &str = "playback underrun; restart required";

#[derive(Debug, Clone, Copy)]
struct Seal {
    final_frame: u64,
    deadline: Instant,
}

#[derive(Debug)]
struct State {
    generation: u64,
    policy: UnderrunPolicy,
    /// Instant the owner is executing at; owner calls act at this time.
    now: Instant,
    /// Server time consumed up to.
    clock: Instant,
    /// Media time the server took since the first accepted frame.
    taken: Duration,
    /// How far the device is behind the server.
    device_latency: Duration,
    /// Audible media time; a growing device latency holds it, as the native stream does.
    position: Duration,
    accepted: u64,
    base_pts: Option<Duration>,
    started: bool,
    paused: bool,
    /// How long the server keeps playing after a pause request.
    stop_delay: Duration,
    /// A requested pause that the server applies at this instant.
    stops_at: Option<Instant>,
    volume: f32,
    muted: bool,
    /// `Hold`: the server ran dry and holds the position until PCM past it exists.
    stalled: bool,
    /// `Hold` after a dispatch gap: reported as an underrun hold with the
    /// pre-gap timing until the next timing reply.
    gap_hold: bool,
    underruns: u64,
    /// Latest timing reply (audible media time, media time taken, observed at).
    evidence: Option<(Duration, Duration, Instant)>,
    /// A timing reply landing after the owner read `now`, before its snapshot.
    race_at: Option<Instant>,
    /// Timing replies arrive only from this instant on (slow first timing).
    evidence_from: Option<Instant>,
    finish: Option<Seal>,
    drained: bool,
    finish_report: Option<PlaybackFinishReport>,
    finish_fault: Option<Arc<str>>,
    recovery: Option<PlaybackRecoveryReason>,
    error: Option<Arc<str>>,
    /// Fault of the simulated worker itself, reported again at retirement.
    operational_fault: Option<Arc<str>>,
    cancelled: bool,
    released: bool,
    /// Accepted PCM, recorded only after [`SimulatedOutput::capture`].
    captured: Option<Vec<f32>>,
}

impl State {
    fn running(&self) -> bool {
        self.started
            && !self.paused
            && !self.cancelled
            && !self.released
            && self.error.is_none()
            && !self.drained
    }
    fn end(&self) -> Duration {
        frame_time(self.accepted)
    }
    fn sealed_at_end(&self) -> bool {
        self.finish
            .is_some_and(|seal| seal.final_frame == self.accepted)
    }
    fn advance(&mut self, to: Instant) {
        if let Some(at) = self.stops_at.filter(|at| *at <= to) {
            self.play(at);
            self.stops_at = None;
            self.paused = true;
        }
        self.play(to);
    }
    fn play(&mut self, to: Instant) {
        assert!(to >= self.clock, "simulated server time went backwards");
        if self.running() {
            let end = self.end();
            if self.stalled {
                // Silence until PCM past the dry point exists; then play on from
                // the held position (the server never skips media). A sealed
                // stream has no more PCM: the drain is complete.
                self.stalled = end <= self.taken;
                if self.stalled && self.sealed_at_end() {
                    self.stalled = false;
                    self.drained = true;
                }
            } else {
                let next = self.taken + (to - self.clock);
                if next >= end && self.sealed_at_end() {
                    // Consuming the sealed final frame is the drain, not an underrun.
                    self.drained = true;
                } else if next > end {
                    self.underruns += 1;
                    match self.policy {
                        UnderrunPolicy::Hold => self.stalled = true,
                        UnderrunPolicy::Retire => {
                            self.recovery = Some(PlaybackRecoveryReason::Underrun);
                            self.error = Some(UNDERRUN.into());
                            self.operational_fault = Some(UNDERRUN.into());
                        }
                    }
                }
                self.taken = next.min(end);
            }
        }
        self.position = self
            .position
            .max(self.taken.saturating_sub(self.device_latency));
        self.clock = to;
    }
    fn refresh(&mut self, at: Instant) {
        self.advance(at);
        if self.started && self.evidence_from.is_none_or(|from| at >= from) {
            self.evidence = Some((self.position, self.taken, at));
            self.gap_hold = false;
        }
    }
    fn fail_finish<T>(&mut self, error: AudioError) -> Result<T, AudioError> {
        self.cancelled = true;
        self.finish_report = None;
        let fault: Arc<str> = error.to_string().into();
        self.finish_fault = Some(Arc::clone(&fault));
        self.error.get_or_insert(fault);
        Err(error)
    }
}

/// Shared handle to one simulated stream: the owner drives it through
/// [`crate::AudioOutput`], the test keeps a clone and plays the server.
#[derive(Debug, Clone)]
pub struct SimulatedOutput(Arc<Mutex<State>>);

impl SimulatedOutput {
    /// A corked, empty stream whose server and owner clocks start at `start`.
    ///
    /// # Errors
    /// Exhausted process-unique generation counter.
    pub fn new(start: Instant) -> Result<Self, AudioError> {
        Ok(Self(Arc::new(Mutex::new(State {
            generation: next_generation()?,
            policy: UnderrunPolicy::Retire,
            now: start,
            clock: start,
            taken: Duration::ZERO,
            device_latency: Duration::ZERO,
            position: Duration::ZERO,
            accepted: 0,
            base_pts: None,
            started: false,
            paused: false,
            stop_delay: Duration::ZERO,
            stops_at: None,
            volume: 1.,
            muted: false,
            stalled: false,
            gap_hold: false,
            underruns: 0,
            evidence: None,
            race_at: None,
            evidence_from: None,
            finish: None,
            drained: false,
            finish_report: None,
            finish_fault: None,
            recovery: None,
            error: None,
            operational_fault: None,
            cancelled: false,
            released: false,
            captured: None,
        }))))
    }
    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().expect("simulated output lock poisoned")
    }
    pub(crate) fn set_underrun_policy(&self, policy: UnderrunPolicy) {
        self.state().policy = policy;
    }

    // Test control: the server side.

    /// Set the instant the owner executes at; owner calls take effect then.
    pub fn set_now(&self, now: Instant) {
        self.state().now = now;
    }
    /// The server consumes PCM up to `to` without a timing reply.
    pub fn advance(&self, to: Instant) {
        self.state().advance(to);
    }
    /// The server consumes up to `at` and delivers a timing reply observed then.
    pub fn refresh(&self, at: Instant) {
        self.state().refresh(at);
    }
    /// Deliver a timing reply at `at` just before the owner's next snapshot.
    pub fn refresh_before_next_snapshot(&self, at: Instant) {
        self.state().race_at = Some(at);
    }
    /// The whole system stalls for `gap` from `at` (scheduler or server
    /// freeze): the server consumes nothing and replies with no timing; the
    /// test must not run the owner meanwhile. A running stream then applies
    /// the native worker's dispatch-gap verdict: nothing, a `Hold` until the
    /// next timing reply, or `SuspendGap`.
    pub fn freeze(&self, at: Instant, gap: Duration) {
        let mut state = self.state();
        state.advance(at);
        if state.running() {
            match gap_verdict(state.policy, gap) {
                GapVerdict::Continue => {}
                GapVerdict::Hold => state.gap_hold = true,
                GapVerdict::Resync => {
                    const GAP: &str = "running playback dispatch gap; resynchronization required";
                    state.recovery = Some(PlaybackRecoveryReason::SuspendGap);
                    state.error = Some(GAP.into());
                    state.operational_fault = Some(GAP.into());
                }
            }
        }
        state.clock = at + gap;
    }
    /// Keep playing for `delay` after each later pause request, as a real
    /// server does until its cork takes effect.
    pub fn delay_stop(&self, delay: Duration) {
        self.state().stop_delay = delay;
    }
    /// Drop timing replies observed before `from` (a late first timing).
    pub fn delay_timing_until(&self, from: Instant) {
        self.state().evidence_from = Some(from);
    }
    /// Play everything the server takes `latency` later from now on, as after
    /// a change of the device behind the same sink.
    pub fn set_device_latency(&self, latency: Duration) {
        self.state().device_latency = latency;
    }
    /// Audible media time since the first accepted frame.
    pub fn position(&self) -> Duration {
        self.state().position
    }
    /// Accepted media the server has not taken yet: all the PCM anyone holds.
    pub fn unread(&self) -> Duration {
        let state = self.state();
        state.end().saturating_sub(state.taken)
    }
    /// Running-stream underruns so far.
    pub fn underruns(&self) -> u64 {
        self.state().underruns
    }
    /// Whether the owner has started (uncorked) the stream.
    pub fn started(&self) -> bool {
        self.state().started
    }
    /// Record every accepted sample from now on, so a test can check what
    /// the owner actually wrote (mixing, ramps, silence).
    pub fn capture(&self) {
        self.state().captured.get_or_insert_with(Vec::new);
    }
    /// Samples accepted since [`Self::capture`] or the previous call.
    pub fn take_captured(&self) -> Vec<f32> {
        self.state()
            .captured
            .as_mut()
            .map(std::mem::take)
            .unwrap_or_default()
    }
    /// Current master gain and mute.
    pub fn gain(&self) -> (f32, bool) {
        let state = self.state();
        (state.volume, state.muted)
    }

    // Owner side: the `AudioOutput` contract.

    pub(crate) fn submit(
        &self,
        samples: &[f32],
        pts: Duration,
    ) -> Result<SubmitStatus, AudioError> {
        validate_block(samples)?;
        let mut state = self.state();
        if state.finish.is_some() {
            return Err(AudioError::Input("playback input is finished"));
        }
        if state.policy == UnderrunPolicy::Retire && state.underruns > 0 {
            return Err(AudioError::Backend(UNDERRUN.into()));
        }
        if state.cancelled || state.released {
            return Err(AudioError::Input("playback stopped"));
        }
        if let Some(error) = &state.error {
            return Err(AudioError::Backend(error.to_string()));
        }
        if let Some(base) = state.base_pts {
            let expected = base + frame_time(state.accepted);
            if expected.abs_diff(pts) > frame_time(1) {
                return Err(AudioError::Input("discontinuous PCM timestamp"));
            }
        }
        let frames = (samples.len() / crate::CHANNELS) as u64;
        if state.accepted + frames - saturating_frames(state.taken) > QUEUE_FRAMES as u64 {
            return Ok(SubmitStatus::Full);
        }
        state.base_pts.get_or_insert(pts);
        state.accepted += frames;
        if let Some(captured) = &mut state.captured {
            captured.extend_from_slice(samples);
        }
        Ok(SubmitStatus::Accepted)
    }
    pub(crate) fn start(&self) {
        let mut state = self.state();
        let now = state.now;
        state.advance(now);
        if state.error.is_none() && !state.cancelled {
            state.started = true;
        }
    }
    pub(crate) fn set_policy_paused(&self, paused: bool) -> Result<(), AudioError> {
        let mut state = self.state();
        let now = state.now;
        state.advance(now);
        if state.finish.is_some() {
            if paused {
                state.cancelled = true;
            }
            return Err(AudioError::Input(
                "policy pause cannot resume a sealed generation",
            ));
        }
        if state.cancelled || state.released {
            return Err(AudioError::Input("playback stopped"));
        }
        if let Some(error) = &state.error {
            return Err(AudioError::Backend(error.to_string()));
        }
        if state.recovery.is_some() {
            return Err(AudioError::Input("playback requires resynchronization"));
        }
        if !paused {
            state.paused = false;
            state.stops_at = None;
        } else if !state.paused && state.stops_at.is_none() {
            state.stops_at = Some(now + state.stop_delay);
            state.advance(now);
        }
        Ok(())
    }
    pub(crate) fn set_volume(&self, volume: f32) -> Result<(), AudioError> {
        validate_gain(volume)?;
        self.state().volume = volume;
        Ok(())
    }
    pub(crate) fn set_muted(&self, muted: bool) {
        self.state().muted = muted;
    }
    pub(crate) fn snapshot(&self) -> PlaybackSnapshot {
        let mut state = self.state();
        if let Some(at) = state.race_at.take() {
            state.refresh(at);
        }
        let state = &*state;
        PlaybackSnapshot {
            generation: state.generation,
            recovery_reason: state.recovery,
            state: if state.error.is_some() {
                PlaybackState::Failed
            } else if state.released {
                PlaybackState::Stopped
            } else if !state.started || state.paused {
                PlaybackState::Ready
            } else if state.stalled || state.gap_hold {
                PlaybackState::Underrun
            } else {
                PlaybackState::Playing
            },
            played: state
                .base_pts
                .zip(state.evidence)
                .map(|(base, (played, _, _))| base + played),
            consumed: state
                .base_pts
                .zip(state.evidence)
                .map(|(base, (_, taken, _))| base + taken),
            latency: None,
            timing_at: state.evidence.map(|(_, _, at)| at),
            // The model hands every accepted frame to the server at once: the
            // application queue is always empty, as for a well-serviced worker.
            queued_frames: 0,
            underruns: state.underruns,
            terminal_underflows: 0,
            last_underflow_index: None,
            error: state.error.clone(),
        }
    }
    pub(crate) fn begin_finish(&mut self) -> Result<(), AudioError> {
        let mut state = self.state();
        if let Some(error) = &state.finish_fault {
            return Err(AudioError::Backend(error.to_string()));
        }
        if state.finish.is_some() {
            return Ok(());
        }
        if state.cancelled || state.released {
            return Err(AudioError::Input("playback stopped"));
        }
        if let Some(error) = &state.error {
            return Err(AudioError::Backend(error.to_string()));
        }
        if state.policy == UnderrunPolicy::Retire && state.underruns > 0 {
            return Err(AudioError::Backend(UNDERRUN.into()));
        }
        let paused = state.paused || state.stops_at.is_some();
        if (!state.started || paused) && state.accepted != 0 {
            return Err(AudioError::Input("playback finish deferred while paused"));
        }
        state.finish = Some(Seal {
            final_frame: state.accepted,
            deadline: state.now + FINISH_TIMEOUT,
        });
        Ok(())
    }
    pub(crate) fn poll_finish(&mut self) -> Result<Option<PlaybackFinishReport>, AudioError> {
        let mut state = self.state();
        if let Some(error) = &state.finish_fault {
            return Err(AudioError::Backend(error.to_string()));
        }
        if let Some(report) = &state.finish_report {
            return Ok(Some(report.clone()));
        }
        let seal = state
            .finish
            .ok_or(AudioError::Input("playback finish not requested"))?;
        if state.cancelled {
            return state.fail_finish(AudioError::Input("playback finish cancelled"));
        }
        if let Some(error) = state.error.clone() {
            return state.fail_finish(AudioError::Backend(error.to_string()));
        }
        let complete = seal.final_frame == 0 || state.drained;
        if !complete {
            if state.now >= seal.deadline {
                return state.fail_finish(AudioError::Timeout("finishing playback"));
            }
            return Ok(None);
        }
        state.released = true;
        let report = PlaybackFinishReport {
            generation: state.generation,
            final_frame: seal.final_frame,
            base_pts: state.base_pts,
            empty: seal.final_frame == 0,
            drained: seal.final_frame != 0,
            terminal_underflows: 0,
        };
        state.finish_report = Some(report.clone());
        Ok(Some(report))
    }
    pub(crate) fn retirement_pending(&self) -> bool {
        !self.state().released
    }
    pub(crate) fn poll_retire(&mut self) -> Result<Option<PlaybackRetirement>, AudioError> {
        let mut state = self.state();
        state.cancelled = true;
        state.released = true;
        Ok(Some(PlaybackRetirement {
            operational_fault: state.operational_fault.clone(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AudioOutput, BufferRequest};

    const BLOCK: [f32; 960] = [0.; 960];
    const TEN_MS: Duration = Duration::from_millis(10);

    fn open(policy: UnderrunPolicy) -> (SimulatedOutput, AudioOutput, Instant) {
        let start = Instant::now();
        let sim = SimulatedOutput::new(start).unwrap();
        let output = AudioOutput::open_simulated(&sim, BufferRequest::default(), policy).unwrap();
        (sim, output, start)
    }
    fn feed(output: &AudioOutput, blocks: u64, from: u64) {
        for block in from..from + blocks {
            assert_eq!(
                output.submit(&BLOCK, frame_time(block * 480)).unwrap(),
                SubmitStatus::Accepted
            );
        }
    }

    #[test]
    fn retire_policy_fails_the_generation_on_the_first_underrun() {
        let (sim, output, start) = open(UnderrunPolicy::Retire);
        feed(&output, 2, 0);
        output.start();
        sim.refresh(start + 15 * TEN_MS / 10);
        assert_eq!(output.snapshot().state, PlaybackState::Playing);
        sim.refresh(start + 3 * TEN_MS);
        let snapshot = output.snapshot();
        assert_eq!(snapshot.state, PlaybackState::Failed);
        assert_eq!(
            snapshot.recovery_reason,
            Some(PlaybackRecoveryReason::Underrun)
        );
        assert_eq!(snapshot.underruns, 1);
        assert!(matches!(
            output.submit(&BLOCK, frame_time(960)),
            Err(AudioError::Backend(_))
        ));
        let mut output = output;
        assert!(output.begin_finish().is_err());
        let retired = output.poll_retire().unwrap().unwrap();
        assert_eq!(retired.operational_fault.as_deref(), Some(UNDERRUN));
    }

    #[test]
    fn hold_policy_freezes_played_and_resumes_on_new_pcm() {
        let (sim, output, start) = open(UnderrunPolicy::Hold);
        feed(&output, 2, 0);
        output.start();
        sim.refresh(start + 5 * TEN_MS);
        let held = output.snapshot();
        assert_eq!(held.state, PlaybackState::Underrun);
        assert_eq!(held.underruns, 1);
        assert_eq!(held.played, Some(2 * TEN_MS));
        sim.refresh(start + 8 * TEN_MS);
        assert_eq!(
            output.snapshot().played,
            Some(2 * TEN_MS),
            "held, not rewound"
        );
        // New PCM: the stream, its generation and PTS mapping survive.
        sim.set_now(start + 8 * TEN_MS);
        feed(&output, 2, 2);
        sim.refresh(start + 9 * TEN_MS);
        sim.refresh(start + 10 * TEN_MS);
        let resumed = output.snapshot();
        assert_eq!(resumed.state, PlaybackState::Playing);
        assert_eq!(resumed.generation, held.generation);
        assert_eq!(resumed.played, Some(3 * TEN_MS));
        assert!(resumed.error.is_none());
    }

    #[test]
    fn dispatch_gap_holds_under_hold_and_resyncs_otherwise() {
        let gap = Duration::from_millis(600);
        let (sim, output, start) = open(UnderrunPolicy::Hold);
        feed(&output, 20, 0);
        output.start();
        sim.refresh(start + TEN_MS);
        sim.freeze(start + 2 * TEN_MS, gap);
        let held = output.snapshot();
        assert_eq!(held.state, PlaybackState::Underrun);
        assert_eq!(held.played, Some(TEN_MS), "pre-gap timing held");
        assert!(held.error.is_none() && held.recovery_reason.is_none());
        assert_eq!(held.underruns, 0, "a gap is not a server underrun");
        sim.refresh(start + 2 * TEN_MS + gap + TEN_MS);
        let resumed = output.snapshot();
        assert_eq!(resumed.state, PlaybackState::Playing);
        assert_eq!(
            resumed.played,
            Some(3 * TEN_MS),
            "the server consumed nothing during the gap"
        );

        let (sim, output, start) = open(UnderrunPolicy::Hold);
        feed(&output, 20, 0);
        output.start();
        sim.freeze(start + TEN_MS, Duration::from_millis(2_001));
        assert_eq!(
            output.snapshot().recovery_reason,
            Some(PlaybackRecoveryReason::SuspendGap)
        );

        let (sim, output, start) = open(UnderrunPolicy::Retire);
        feed(&output, 20, 0);
        output.start();
        sim.freeze(start + TEN_MS, gap);
        assert_eq!(
            output.snapshot().recovery_reason,
            Some(PlaybackRecoveryReason::SuspendGap)
        );
    }

    #[test]
    fn drain_completes_at_the_sealed_frame_without_an_underrun() {
        for policy in [UnderrunPolicy::Retire, UnderrunPolicy::Hold] {
            let (sim, mut output, start) = open(policy);
            feed(&output, 3, 0);
            output.start();
            sim.refresh(start + TEN_MS);
            output.begin_finish().unwrap();
            assert!(output.submit(&BLOCK, frame_time(1440)).is_err());
            assert_eq!(output.poll_finish().unwrap(), None);
            assert!(output.retirement_pending());
            sim.refresh(start + 10 * TEN_MS);
            let report = output.poll_finish().unwrap().unwrap();
            assert_eq!(report.final_frame, 1440);
            assert!(report.drained && !report.empty);
            assert_eq!(output.snapshot().underruns, 0, "{policy:?}");
            assert!(!output.retirement_pending());
            assert_eq!(output.snapshot().state, PlaybackState::Stopped);
        }
    }

    #[test]
    fn drain_after_a_held_underrun_completes_and_a_stall_cannot_hang_it() {
        let (sim, mut output, start) = open(UnderrunPolicy::Hold);
        feed(&output, 1, 0);
        output.start();
        sim.refresh(start + 5 * TEN_MS);
        assert_eq!(output.snapshot().state, PlaybackState::Underrun);
        output.begin_finish().unwrap();
        sim.refresh(start + 6 * TEN_MS);
        assert!(output.poll_finish().unwrap().unwrap().drained);
    }

    #[test]
    fn drain_has_the_native_deadline_and_finish_rules() {
        let (_, mut output, _) = open(UnderrunPolicy::Hold);
        feed(&output, 1, 0);
        output.set_policy_paused(true).unwrap();
        output.start();
        assert!(matches!(output.begin_finish(), Err(AudioError::Input(_))));
        output.set_policy_paused(false).unwrap();
        output.begin_finish().unwrap();
        // Corked by a pause after sealing: cancelled, never a fake EOS.
        assert!(output.set_policy_paused(true).is_err());
        assert!(matches!(output.poll_finish(), Err(AudioError::Input(_))));

        let (sim, mut stuck, start) = open(UnderrunPolicy::Hold);
        feed(&stuck, 1, 0);
        stuck.start();
        stuck.begin_finish().unwrap();
        sim.set_now(start + FINISH_TIMEOUT - TEN_MS);
        assert_eq!(stuck.poll_finish().unwrap(), None);
        sim.set_now(start + FINISH_TIMEOUT);
        assert!(matches!(stuck.poll_finish(), Err(AudioError::Timeout(_))));
    }

    #[test]
    fn empty_finish_reports_empty_without_drain() {
        let (_, mut output, _) = open(UnderrunPolicy::Retire);
        output.begin_finish().unwrap();
        let report = output.poll_finish().unwrap().unwrap();
        assert!(report.empty && !report.drained && report.base_pts.is_none());
    }

    #[test]
    fn submit_keeps_native_validation_and_backpressure() {
        let (_, output, _) = open(UnderrunPolicy::Hold);
        assert!(output.submit(&[], Duration::ZERO).is_err());
        assert!(output.submit(&[f32::NAN, 0.], Duration::ZERO).is_err());
        feed(&output, 1, 0);
        assert!(matches!(
            output.submit(&BLOCK, frame_time(482)),
            Err(AudioError::Input(_))
        ));
        let mut block = 1;
        while output.submit(&BLOCK, frame_time(block * 480)).unwrap() == SubmitStatus::Accepted {
            block += 1;
        }
        assert_eq!(block * 480, QUEUE_FRAMES as u64);
        assert!(output.set_volume(1.5).is_err());
        output.set_volume(0.5).unwrap();
        output.set_muted(true);
    }
}
