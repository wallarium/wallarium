//! Presentation mode, the publication a source service reports and the video
//! service cadence.
use std::time::Duration;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Mode {
    #[default]
    Source,
    Fixed,
}
impl Mode {
    pub(crate) fn parse(value: &str) -> Result<Self, &'static str> {
        match value {
            "source" => Ok(Self::Source),
            "fixed" => Ok(Self::Fixed),
            _ => Err("presentation mode must be source or fixed"),
        }
    }
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Source => "source",
            Self::Fixed => "fixed",
        }
    }
}

/// A publication identity, not proof of unique pixels or physical display.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Content {
    /// A static scene changed in response to audio.
    Scene,
}

/// Readiness polling remains bounded when a due decoder frame has not arrived.
/// `elapsed` and `due` are media time; the returned sleep is wall time, the
/// media wait divided by `rate`, so a 4x video wakes four times sooner and a
/// 0.25x video does not wake early for nothing.
pub(crate) fn video_service_interval(
    elapsed: Duration,
    due: Option<Duration>,
    audio_master: bool,
    rate: wlr_control::protocol::PlaybackRate,
) -> Duration {
    const READINESS: Duration = Duration::from_millis(2);
    let bound = if audio_master {
        Duration::from_millis(10)
    } else {
        Duration::from_millis(100)
    };
    due.map_or(READINESS, |due| {
        crate::playback_rate::wall_span(rate, due.saturating_sub(elapsed))
            .max(READINESS)
            .min(bound)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn video_due_readiness_is_independent_of_cap_and_never_zero() {
        let now = Duration::from_secs(1);
        let normal = wlr_control::protocol::PlaybackRate::NORMAL;
        assert_eq!(
            video_service_interval(now, Some(now + Duration::from_millis(6)), false, normal),
            Duration::from_millis(6)
        );
        assert_eq!(
            video_service_interval(now, Some(now), false, normal),
            Duration::from_millis(2)
        );
        assert_eq!(
            video_service_interval(now, None, true, normal),
            Duration::from_millis(2)
        );
        assert_eq!(
            video_service_interval(now, Some(now + Duration::from_secs(1)), true, normal),
            Duration::from_millis(10)
        );
    }

    #[test]
    fn video_service_sleeps_the_media_wait_in_wall_time() {
        let rate = |hundredths| {
            wlr_control::protocol::PlaybackRate::from_hundredths(hundredths).expect("on the grid")
        };
        let now = Duration::from_secs(1);
        let due = Some(now + Duration::from_millis(40));
        // 40 ms of media is 10 ms of wall time at 4x and 160 ms (capped) at 0.25x.
        let cases = [(100, 40), (200, 20), (400, 10), (50, 80), (25, 100)];
        for (hundredths, wall) in cases {
            assert_eq!(
                video_service_interval(now, due, false, rate(hundredths)),
                Duration::from_millis(wall),
                "rate {hundredths}"
            );
        }
    }
}
