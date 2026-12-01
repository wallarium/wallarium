//! Playback rate: which wallpapers change speed, and the clock link that
//! applies it to media time.
//!
//! Scene and Video run on one media clock each, so the speed is a single
//! scale between the wall clock and that media clock ([`RateClock`]). Web
//! pages run on the browser's own clocks and are refused, as are kinds that
//! never run. Inspect, the manager's validators and the CLI ask [`check`] and
//! [`support`], so all of them agree.

use std::time::Duration;

use wlr_content::ProjectKind;
use wlr_control::protocol::{PlaybackRate, PlaybackRateSupport};

/// Highest Video rate. Software decode runs on one FFmpeg decoder thread
/// (`-threads 1`) and its work grows with the rate: at 4× that thread
/// saturates for 1080p60 and 4K30 and is at the edge for 1080p30.
/// At 2×, it keeps up through 4K30.
const VIDEO_MAX_HUNDREDTHS: u16 = 200;

/// Why a project does not accept a playback rate. `code` is a stable
/// kebab-case token (inspect reports it as `capabilities.playback_rate.code`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Refusal {
    pub(crate) code: &'static str,
    pub(crate) reason: &'static str,
}

/// The rates `kind` accepts, inclusive, or why it accepts none.
pub(crate) fn range(kind: ProjectKind) -> Result<(PlaybackRate, PlaybackRate), Refusal> {
    let lowest = PlaybackRate::from_hundredths(PlaybackRate::MIN_HUNDREDTHS)
        .expect("the schema minimum is a rate");
    match kind {
        ProjectKind::Scene => Ok((
            lowest,
            PlaybackRate::from_hundredths(PlaybackRate::MAX_HUNDREDTHS)
                .expect("the schema maximum is a rate"),
        )),
        ProjectKind::Video => Ok((
            lowest,
            PlaybackRate::from_hundredths(VIDEO_MAX_HUNDREDTHS)
                .expect("the Video maximum is within the schema"),
        )),
        ProjectKind::Web => Err(Refusal {
            code: "web-unsupported",
            reason: "Web wallpapers run on the browser's own clocks (page timers, animations, \
                     media); their speed cannot be changed consistently",
        }),
        _ => Err(Refusal {
            code: "kind-unsupported",
            reason: "only Scene and Video wallpapers change playback speed",
        }),
    }
}

/// `capabilities.playback_rate` of inspect for `kind`.
pub(crate) fn support(kind: ProjectKind) -> PlaybackRateSupport {
    match range(kind) {
        Ok((min, max)) => PlaybackRateSupport::Supported {
            min: min.as_f64(),
            max: max.as_f64(),
            step: 0.01,
        },
        Err(refusal) => PlaybackRateSupport::Unsupported {
            code: refusal.code.to_owned(),
            reason: refusal.reason.to_owned(),
        },
    }
}

/// A rate other than normal speed that a project of the given kind does not
/// accept. The message carries the code inspect reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RateRejected {
    pub(crate) rate: PlaybackRate,
    pub(crate) code: &'static str,
    pub(crate) reason: String,
}

impl std::fmt::Display for RateRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "playback_rate {} is not accepted ({}): {}",
            self.rate, self.code, self.reason
        )
    }
}

impl std::error::Error for RateRejected {}

/// Checks `rate` for a project of `kind`; normal speed always passes.
///
/// # Errors
///
/// The kind does not change speed (`web-unsupported`, `kind-unsupported`), or
/// the rate is outside the kind's range (`out-of-range`, e.g. Video above 2).
pub(crate) fn check(rate: PlaybackRate, kind: ProjectKind) -> Result<(), RateRejected> {
    if rate.is_normal() {
        return Ok(());
    }
    match range(kind) {
        Ok((min, max)) if (min..=max).contains(&rate) => Ok(()),
        Ok((min, max)) => Err(RateRejected {
            rate,
            code: "out-of-range",
            reason: format!("this wallpaper accepts {min}..={max}"),
        }),
        Err(refusal) => Err(RateRejected {
            rate,
            code: refusal.code,
            reason: refusal.reason.to_owned(),
        }),
    }
}

/// Media time that passes in `wall` time at `rate`, rounded down.
pub(crate) fn media_span(rate: PlaybackRate, wall: Duration) -> Duration {
    let scaled = wall.as_nanos() * u128::from(rate.hundredths()) / 100;
    duration_from_nanos(scaled)
}

/// Wall time in which `media` time passes at `rate`, rounded up, so a sleep
/// until a media deadline never wakes before it.
pub(crate) fn wall_span(rate: PlaybackRate, media: Duration) -> Duration {
    let scaled = (media.as_nanos() * 100).div_ceil(u128::from(rate.hundredths()));
    duration_from_nanos(scaled)
}

/// A media-time budget that was sized in wall time (a decoder's cold start, a
/// gap the scene treats as a pause): it covers the same wall time at a higher
/// rate and is never shortened at a lower one.
pub(crate) fn at_least_wall(rate: PlaybackRate, budget: Duration) -> Duration {
    if rate.hundredths() > 100 {
        media_span(rate, budget)
    } else {
        budget
    }
}

fn duration_from_nanos(nanos: u128) -> Duration {
    let seconds = u64::try_from(nanos / 1_000_000_000).unwrap_or(u64::MAX);
    let rest = u32::try_from(nanos % 1_000_000_000).expect("a remainder below 10^9 fits u32");
    Duration::new(seconds, rest)
}

/// The scale between wall time and media time: `media += rate · Δwall`.
///
/// Integer nanoseconds times hundredths; the part below one nanosecond is
/// carried to the next sample, so hours at 0.29× drift by nothing. A rate
/// change takes effect from the last sample on: the position is continuous and
/// only the slope changes. At normal speed media advances exactly as wall time.
#[derive(Debug, Clone)]
pub(crate) struct RateClock {
    rate: PlaybackRate,
    /// Wall time of the last sample; `None` while time is not running.
    previous: Option<Duration>,
    media: Duration,
    /// Hundredths of a nanosecond not yet added to `media` (below 100).
    carry: u128,
}

impl RateClock {
    /// A clock at media zero whose first sample only anchors it.
    pub(crate) fn new(rate: PlaybackRate) -> Self {
        Self {
            rate,
            previous: None,
            media: Duration::ZERO,
            carry: 0,
        }
    }

    /// A clock at media zero at wall zero: at normal speed media equals wall.
    pub(crate) fn from_zero(rate: PlaybackRate) -> Self {
        Self {
            previous: Some(Duration::ZERO),
            ..Self::new(rate)
        }
    }

    pub(crate) fn rate(&self) -> PlaybackRate {
        self.rate
    }

    /// Changes the slope from the last sample on.
    pub(crate) fn set_rate(&mut self, rate: PlaybackRate) {
        self.rate = rate;
    }

    /// Changes the slope at wall time `wall`: a running clock first advances
    /// to `wall` at the old rate, so the position there is kept; a held clock
    /// only takes the new slope and anchors at its next sample as before.
    pub(crate) fn set_rate_at(&mut self, wall: Duration, rate: PlaybackRate) {
        if self.previous.is_some() {
            self.sample(wall);
        }
        self.rate = rate;
    }

    /// The media position, unchanged by this call.
    pub(crate) fn media(&self) -> Duration {
        self.media
    }

    /// Advances by the wall time since the last sample and returns the media
    /// position. Wall time going backwards advances nothing.
    pub(crate) fn sample(&mut self, wall: Duration) -> Duration {
        if let Some(previous) = self.previous {
            let delta = wall.saturating_sub(previous).as_nanos();
            let scaled = delta * u128::from(self.rate.hundredths()) + self.carry;
            self.carry = scaled % 100;
            self.media = self.media.saturating_add(duration_from_nanos(scaled / 100));
        }
        self.previous = Some(self.previous.map_or(wall, |previous| previous.max(wall)));
        self.media
    }

    /// Moves the position to `media` (a position observed elsewhere, such as
    /// hosted sound); later samples continue from it at the same rate.
    pub(crate) fn set_media(&mut self, media: Duration) {
        self.media = media;
        self.carry = 0;
    }

    /// Stops time: the next sample anchors again without advancing.
    pub(crate) fn hold(&mut self) {
        self.previous = None;
    }
}

#[cfg(test)]
#[path = "../tests/playback_rate/clock.rs"]
mod tests;
