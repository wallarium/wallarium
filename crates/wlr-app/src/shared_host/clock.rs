//! The source clock of a Shared group or an independent output: visual time
//! from hosted sound while it drives the picture, else from local time at
//! the playback rate.
//!
//! Local time is the wall time without intentional desktop pauses, scaled by
//! the rate through [`RateClock`], the same link the ordinary presenter uses
//! (decision `scene/playback-rate-clock`): a rate change keeps the position
//! and changes only the slope. The host sets the rate at startup.
use std::time::{Duration, Instant};

use wlr_control::protocol::PlaybackRate;

use super::single::ClockPolicy;
use crate::managed_audio::clock::MediaTime;
use crate::manager::WorkerControl;
use crate::playback_rate::{RateClock, media_span};

/// Hosted sound and its picture are paused together, but the sound stops and
/// resumes a moment later or earlier. An advance up to this long (wall time) is
/// that skew, and the picture resumes at the sound's position: excluding it
/// would leave the picture behind the sound for good, a little more with every
/// pause. A longer advance means that the sound played while the picture stood
/// still. The value is the allowed A/V distance at transitions.
const PAUSE_SKEW: Duration = Duration::from_millis(200);

/// Presenter-local elapsed time excludes intentional policy pauses. Hosted
/// controller media time remains owned by App. Only media advance actually
/// observed across a pause and longer than [`PAUSE_SKEW`] is excluded, so
/// already-frozen PCM is not rebased twice.
pub(crate) struct SourceClock {
    started: Instant,
    paused_since: Option<Instant>,
    paused_total: Duration,
    hosted_pause_anchor: Option<Duration>,
    hosted_excluded: Duration,
    /// The managed request whose sound the hosted fields describe.
    request: Option<u64>,
    /// The current request's hosted sound has its place on the picture's
    /// timeline: it drives the picture, which never goes back from then on.
    /// Until then the picture stands at `last_hosted`. A sound that starts
    /// with a source shown again starts where the picture stood.
    placed: bool,
    /// Last visual time derived from the hosted clock, including any look-ahead.
    last_hosted: Option<Duration>,
    /// The hosted sound was detached (decision `groups/sound-failure-keeps-picture`):
    /// local time continued from the last hosted position, so the picture goes
    /// on from where the sound left it instead of jumping.
    detached: bool,
    /// Local media time: pause-free elapsed time at the playback rate. Hosted
    /// time is already scaled by the actor and never passes through it.
    media: RateClock,
    /// The manager was told this clock's rate (status `applied_playback_rate`).
    rate_reported: bool,
    policy: ClockPolicy,
}

impl SourceClock {
    /// A clock at normal speed. A held clock ([`ClockPolicy::hold_until_audio`])
    /// starts at its first sample with sound allowed; otherwise local time is
    /// the elapsed time since `started`.
    pub(crate) fn new(started: Instant, policy: ClockPolicy) -> Self {
        let media = if policy.hold_until_audio {
            RateClock::new(PlaybackRate::NORMAL)
        } else {
            RateClock::from_zero(PlaybackRate::NORMAL)
        };
        Self {
            started,
            paused_since: None,
            paused_total: Duration::ZERO,
            hosted_pause_anchor: None,
            hosted_excluded: Duration::ZERO,
            request: None,
            placed: false,
            last_hosted: None,
            detached: false,
            media,
            rate_reported: false,
            policy,
        }
    }

    pub(crate) fn with_rate(mut self, rate: PlaybackRate) -> Self {
        self.media.set_rate(rate);
        self
    }

    pub(super) fn rate(&self) -> PlaybackRate {
        self.media.rate()
    }

    /// Changes the rate on the fly: local time reached at `now` stays where it
    /// is and runs on at `rate`. The manager learns the new rate from the next
    /// [`Self::report_rate`] (hosted sound reports its own).
    pub(super) fn set_rate(&mut self, now: Instant, rate: PlaybackRate) {
        if rate == self.media.rate() {
            return;
        }
        let elapsed = self.elapsed(now);
        self.media.set_rate_at(elapsed, rate);
        self.rate_reported = false;
    }

    /// Tells the manager the source's rate once this clock is the picture's:
    /// at once without hosted sound, else once the sound is detached (decision
    /// `protocol/playback-rate-executed`: until then the actor reports the
    /// audible rate; after the detach nobody else does).
    /// A clock that does not drive the picture ([`ClockPolicy::reports_rate`])
    /// never reports.
    pub(super) fn report_rate(&mut self, control: &WorkerControl) {
        if !self.policy.reports_rate || self.rate_reported || control.controller_audio() {
            return;
        }
        self.rate_reported = true;
        if let Err(error) = control.playback_rate(self.rate()) {
            eprintln!("shared group: playback rate report: {error:#}");
        }
    }

    /// Visual time at `sample_at`, which can be a future commit deadline.
    /// Hosted sound projects its current position toward `sample_at` through queued PCM.
    pub(super) fn visual(
        &mut self,
        management: Option<&WorkerControl>,
        sample_at: Instant,
    ) -> Duration {
        if let Some(control) = management {
            self.follow_request(control.request());
        }
        // Always validate the real hosted clock, including paused health
        // updates. This visual offset neither owns nor rewrites audio time.
        let allowed = management.is_none_or(WorkerControl::audio_allowed);
        let predict_at =
            (!self.paused() && (!self.policy.hold_until_audio || allowed)).then_some(sample_at);
        let visual = match management.and_then(|control| control.hosted_media_sample(predict_at)) {
            Some(observed) => self.hosted_visual(observed),
            None => {
                if let Some(control) = management {
                    // A detached hosted sound hands the rate report to this clock.
                    self.report_rate(control);
                }
                self.local_elapsed(sample_at, allowed)
            }
        };
        if let Some(control) = management {
            control.note_picture_time(visual);
        }
        visual
    }

    /// A show of a parked source starts a new request: the picture goes on
    /// from where it stood, whichever clock drove it, and the manager is told
    /// the rate again. Its hosted sound starts from there too (`parked`
    /// reported the position), so nothing is added to that sound's time.
    fn follow_request(&mut self, request: u64) {
        let previous = self.request.replace(request);
        if previous.is_none_or(|previous| previous == request) {
            return;
        }
        if self.detached || self.last_hosted.is_none() {
            self.last_hosted = Some(self.media.media());
        }
        self.detached = false;
        self.placed = false;
        self.hosted_pause_anchor = None;
        self.hosted_excluded = Duration::ZERO;
        self.rate_reported = false;
    }

    pub(crate) fn hosted_visual(&mut self, observed: MediaTime) -> Duration {
        self.detached = false;
        if !observed.placed {
            return *self.last_hosted.get_or_insert_default();
        }
        if !std::mem::replace(&mut self.placed, true) {
            // The sound of another output's process can take over this
            // picture at its own position, behind it too (decision
            // `audio/manager-sound-handover`).
            self.last_hosted = None;
        }
        let paused = self.paused();
        let mut elapsed = self.hosted_elapsed(observed.position, paused);
        if !paused {
            let advance = observed
                .projected_position
                .saturating_sub(observed.position);
            elapsed = elapsed.saturating_add(advance);
        }
        // A real-time sample can trail a previous prediction. Keep the
        // visual position until the observed clock catches up.
        elapsed = elapsed.max(self.last_hosted.unwrap_or_default());
        self.last_hosted = Some(elapsed);
        elapsed
    }

    /// Visual time without a hosted clock: local time at the rate, continued
    /// from the last hosted position once hosted sound was detached. A held
    /// clock does not run while `allowed` is false.
    fn local_elapsed(&mut self, now: Instant, allowed: bool) -> Duration {
        let elapsed = self.elapsed(now);
        let local = if allowed || !self.policy.hold_until_audio {
            // RateClock keeps its latest wall sample when a routine service
            // runs before a frame's predicted commit time has been reached.
            self.media.sample(elapsed)
        } else {
            self.media.hold();
            self.media.media()
        };
        if !self.detached
            && let Some(hosted) = self.last_hosted
        {
            self.detached = true;
            self.media.set_media(hosted);
            return hosted;
        }
        local
    }

    pub(super) fn paused(&self) -> bool {
        self.paused_since.is_some()
    }

    pub(crate) fn set_paused(&mut self, now: Instant, paused: bool) {
        if paused {
            self.paused_since.get_or_insert(now);
        } else if let Some(since) = self.paused_since.take() {
            self.paused_total = self
                .paused_total
                .saturating_add(now.saturating_duration_since(since));
        }
    }

    /// Wall time since the start without the desktop pauses.
    fn elapsed(&self, now: Instant) -> Duration {
        let end = self.paused_since.unwrap_or(now);
        end.saturating_duration_since(self.started)
            .saturating_sub(self.paused_total)
    }

    pub(crate) fn hosted_elapsed(&mut self, observed: Duration, paused: bool) -> Duration {
        if paused {
            let anchor = *self.hosted_pause_anchor.get_or_insert(observed);
            anchor.saturating_sub(self.hosted_excluded)
        } else {
            if let Some(anchor) = self.hosted_pause_anchor.take() {
                let advance = observed.saturating_sub(anchor);
                if advance > media_span(self.rate(), PAUSE_SKEW) {
                    self.hosted_excluded = self.hosted_excluded.saturating_add(advance);
                }
            }
            observed.saturating_sub(self.hosted_excluded)
        }
    }
}

#[cfg(test)]
#[path = "clock_tests.rs"]
mod tests;
