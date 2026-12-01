//! Source publication demand, independent of service and compositor permission.
use std::time::{Duration, Instant};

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
    Web {
        source: Option<[u64; 5]>,
        viewport: u64,
        sequence: u64,
    },
    /// A static scene changed in response to audio.
    Scene,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Invalidation {
    Initial,
    Geometry,
    Surface,
    Activation,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Counters {
    pub attempts: u64,
    pub submissions: u64,
    pub new_publications: u64,
    pub repeated: u64,
    pub fixed_repeats: u64,
    pub geometry_repeats: u64,
    pub surface_repeats: u64,
    pub activation_repeats: u64,
}
/// Linear snapshot: acknowledge only after queue.present has actually returned.
pub(crate) struct Submission {
    revision: u64,
    invalidation: u64,
    content: Content,
    counters: Counters,
}

pub(crate) struct Demand {
    mode: Mode,
    revision: u64,
    content: Option<Content>,
    submitted_revision: Option<u64>,
    submitted_content: Option<Content>,
    invalidation: u64,
    requested_invalidation: Option<u64>,
    forced: Option<Invalidation>,
    counters: Counters,
    fault: Option<&'static str>,
}
impl Default for Demand {
    fn default() -> Self {
        Self {
            mode: Mode::Source,
            revision: 0,
            content: None,
            submitted_revision: None,
            submitted_content: None,
            invalidation: 0,
            requested_invalidation: None,
            forced: Some(Invalidation::Initial),
            counters: Counters::default(),
            fault: None,
        }
    }
}
impl Demand {
    pub(crate) fn set_mode(&mut self, mode: Mode) {
        self.mode = mode;
    }
    pub(crate) fn mode(&self) -> Mode {
        self.mode
    }
    pub(crate) fn pending(&self, new_frame: bool, pixels: bool) -> bool {
        pixels
            && (self.mode == Mode::Fixed
                || new_frame
                || self.forced.is_some()
                || self.fault.is_some()
                || self.submitted_revision != Some(self.revision))
    }
    pub(crate) fn take_repaint_request(&mut self) -> bool {
        if self.forced.is_none() || self.requested_invalidation == Some(self.invalidation) {
            return false;
        }
        self.requested_invalidation = Some(self.invalidation);
        true
    }

    pub(crate) fn invalidate(&mut self, reason: Invalidation) -> Result<(), &'static str> {
        let Some(next) = self.invalidation.checked_add(1) else {
            self.fault = Some("presentation invalidation overflow");
            return Err("presentation invalidation overflow");
        };
        self.invalidation = next;
        self.forced = Some(reason);
        Ok(())
    }
    pub(crate) fn publication(&mut self, content: Content) -> Result<(), &'static str> {
        self.revision = self
            .revision
            .checked_add(1)
            .ok_or("presentation publication overflow")?;
        self.content = Some(content);
        Ok(())
    }
    pub(crate) fn attempt(&mut self) -> Result<(), &'static str> {
        self.counters.attempts = self
            .counters
            .attempts
            .checked_add(1)
            .ok_or("presentation attempt overflow")?;
        Ok(())
    }
    pub(crate) fn submission(&self) -> Result<Submission, &'static str> {
        if let Some(fault) = self.fault {
            return Err(fault);
        }
        let mut counters = self.counters;
        counters.submissions = counters
            .submissions
            .checked_add(1)
            .ok_or("presentation submit overflow")?;
        if self.submitted_revision == Some(self.revision) {
            counters.repeated = counters
                .repeated
                .checked_add(1)
                .ok_or("presentation repeat overflow")?;
            let counter = match self.forced {
                Some(Invalidation::Geometry) => &mut counters.geometry_repeats,
                Some(Invalidation::Surface) => &mut counters.surface_repeats,
                Some(Invalidation::Activation) => &mut counters.activation_repeats,
                Some(Invalidation::Initial) | None if self.mode == Mode::Fixed => {
                    &mut counters.fixed_repeats
                }
                _ => return Err("source-driven repeat without invalidation"),
            };
            *counter = counter
                .checked_add(1)
                .ok_or("presentation reason overflow")?;
        } else {
            counters.new_publications = counters
                .new_publications
                .checked_add(1)
                .ok_or("presentation new submit overflow")?;
        }
        Ok(Submission {
            revision: self.revision,
            invalidation: self.invalidation,
            content: self.content.ok_or("presentation has no publication")?,
            counters,
        })
    }
    pub(crate) fn submitted(&mut self, submission: Submission) {
        self.submitted_revision = Some(submission.revision);
        self.submitted_content = Some(submission.content);
        self.counters = submission.counters;
        if self.invalidation == submission.invalidation {
            self.forced = None;
        }
    }
    pub(crate) fn counters(&self) -> Counters {
        self.counters
    }
    pub(crate) fn submitted_content(&self) -> Option<Content> {
        self.submitted_content
    }
    pub(crate) fn submitted_revision(&self) -> Option<u64> {
        self.submitted_revision
    }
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

fn monotonic_ns() -> i128 {
    let stamp = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
    i128::from(stamp.tv_sec) * 1_000_000_000 + i128::from(stamp.tv_nsec)
}

pub(crate) struct Trace {
    origin_ns: i128,
    started: Instant,
    last: Instant,
    cap: u32,
}
impl Trace {
    pub(crate) fn enabled(cap: u32) -> Option<Self> {
        std::env::var_os("WLR_PRESENT_TRACE")
            .filter(|v| v == "1")
            .map(|_| {
                let now = Instant::now();
                Self {
                    origin_ns: monotonic_ns(),
                    started: now,
                    last: now,
                    cap,
                }
            })
    }
    pub(crate) fn emit(&mut self, demand: &Demand, final_record: bool) {
        let now = Instant::now();
        if !final_record && now.duration_since(self.last) < Duration::from_secs(1) {
            return;
        }
        self.last = now;
        let mono_ns = monotonic_ns();
        let c = demand.counters();
        use std::io::Write;
        let _ = writeln!(
            std::io::stderr().lock(),
            "presentation-trace pid={} stream_origin_ns={} monotonic_ns={mono_ns} elapsed_ns={} final={final_record} mode={} cap={} attempts={} submitted={} new_publications={} repeated={} fixed_repeats={} geometry_repeats={} surface_repeats={} activation_repeats={} submitted_generation={:?} submitted_content={:?} scanout=NOT_MEASURED pixels_unique=NOT_MEASURED",
            std::process::id(),
            self.origin_ns,
            now.duration_since(self.started).as_nanos(),
            demand.mode().name(),
            self.cap,
            c.attempts,
            c.submissions,
            c.new_publications,
            c.repeated,
            c.fixed_repeats,
            c.geometry_repeats,
            c.surface_repeats,
            c.activation_repeats,
            demand.submitted_revision(),
            demand.submitted_content()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn web(viewport: u64, sequence: u64) -> Content {
        Content::Web {
            source: None,
            viewport,
            sequence,
        }
    }
    #[test]
    fn static_source_submits_once_until_geometry_or_activation() {
        let mut d = Demand::default();
        assert!(!d.pending(false, false));
        d.publication(web(1, 1)).unwrap();
        assert!(d.pending(false, true));
        d.submitted(d.submission().unwrap());
        assert!(!d.pending(false, true));
        for reason in [
            Invalidation::Geometry,
            Invalidation::Activation,
            Invalidation::Surface,
        ] {
            d.invalidate(reason).unwrap();
            assert!(d.pending(false, true));
            d.submitted(d.submission().unwrap());
            assert!(!d.pending(false, true));
        }
        assert_eq!(d.counters().submissions, 4);
        assert_eq!(d.counters().repeated, 3);
        assert_eq!(d.counters().new_publications, 1);
    }
    #[test]
    fn skipped_acquisition_and_newer_publication_retain_latest_demand() {
        let mut d = Demand::default();
        d.publication(web(1, 1)).unwrap();
        d.attempt().unwrap(); // No successful submission: nothing acknowledged.
        d.publication(web(1, 2)).unwrap();
        let old = d.submission().unwrap();
        d.publication(web(1, 3)).unwrap();
        d.invalidate(Invalidation::Geometry).unwrap();
        d.submitted(old);
        assert!(
            d.pending(false, true),
            "newer publication/invalidation survives old ACK"
        );
        d.submitted(d.submission().unwrap());
        assert_eq!(d.submitted_content(), Some(web(1, 3)));
        assert!(!d.pending(false, true));
    }
    #[test]
    fn fixed_mode_repeats_but_source_mode_requires_a_publication() {
        let mut d = Demand::default();
        d.set_mode(Mode::Fixed);
        d.publication(web(1, 1)).unwrap();
        d.submitted(d.submission().unwrap());
        for _ in 0..3 {
            assert!(d.pending(false, true));
            d.submitted(d.submission().unwrap());
        }
        assert_eq!(d.counters().fixed_repeats, 3);
        d.set_mode(Mode::Source);
        assert!(!d.pending(false, true));
        assert!(
            d.submission().is_err(),
            "clean repeat is forbidden even after acquisition"
        );
        d.publication(web(2, 1)).unwrap();
        d.submitted(d.submission().unwrap());
        assert_eq!(
            d.counters().new_publications,
            2,
            "the same sequence in a new viewport is a new publication"
        );
    }
    #[test]
    fn repaint_permission_is_one_shot_and_does_not_ack_content_or_newer_force() {
        let mut d = Demand::default();
        assert!(d.take_repaint_request());
        assert!(!d.take_repaint_request());
        d.publication(web(1, 1)).unwrap();
        d.submitted(d.submission().unwrap());
        assert!(!d.take_repaint_request());
        d.invalidate(Invalidation::Geometry).unwrap();
        assert!(d.take_repaint_request());
        let older = d.submission().unwrap();
        d.invalidate(Invalidation::Surface).unwrap();
        d.submitted(older);
        assert!(d.take_repaint_request(), "new force survives older success");
        assert!(!d.take_repaint_request());
        assert!(d.pending(false, true), "permission is never a content ACK");
        d.submitted(d.submission().unwrap());
        assert!(!d.pending(false, true));
    }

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
