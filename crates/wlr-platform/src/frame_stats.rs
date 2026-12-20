//! Measured frame rate of one surface for the manager status (decision
//! `protocol/status-frame-stats`).
//!
//! Frames are counted into one-second buckets; the rate is the mean over the
//! last five closed buckets (fewer during the first five seconds). A report
//! goes out after the first closed second and then only when the rate moved
//! by at least `max(1 fps, 3 %)` (or the source changed), at most once per
//! five seconds: a steady output sends nothing. The meter is advanced on the
//! loop's iterations; [`FrameMeter::next_tick`] is the loop deadline that keeps
//! a report on time while one can still come out, and none once the window is
//! empty and a zero rate would not be reported (the last report was 0 or
//! within the threshold of it), so a paused output is not woken for it.

use std::time::{Duration, Instant};

/// What [`FrameStats`] counts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameSource {
    /// Frames the compositor reported shown (`wp_presentation`).
    Presentation,
    /// Frames committed to the surface; display is not proven.
    Commit,
}

/// Measured frame rate of one surface, in tenths of a frame per second.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameStats {
    /// Frames per second × 10: shown (`Presentation`) or committed (`Commit`).
    pub fps_tenths: u32,
    /// Discarded frames per second × 10; only with `Presentation`.
    pub discarded_tenths: Option<u32>,
    /// What `fps_tenths` counts.
    pub source: FrameSource,
}

const BUCKET: Duration = Duration::from_secs(1);
const BUCKETS: usize = 5;
/// Shortest spacing of two reports.
const REPORT_SPACING: Duration = Duration::from_secs(5);
/// Absolute part of the threshold, in tenths (1 fps).
const THRESHOLD_TENTHS: u32 = 10;
/// Relative part of the threshold, in percent.
const THRESHOLD_PERCENT: u32 = 3;

/// One-second counts of the current surface and the last report.
#[derive(Debug)]
pub(crate) struct FrameMeter {
    source: FrameSource,
    /// Closed buckets, newest last: (frames, discarded).
    closed: [(u32, u32); BUCKETS],
    filled: usize,
    open: (u32, u32),
    open_since: Option<Instant>,
    last: Option<(FrameStats, Instant)>,
}

impl FrameMeter {
    pub(crate) fn new(source: FrameSource) -> Self {
        Self {
            source,
            closed: [(0, 0); BUCKETS],
            filled: 0,
            open: (0, 0),
            open_since: None,
            last: None,
        }
    }

    /// A new surface (or none): counts and the last report are forgotten,
    /// so the next report goes out after its first second.
    pub(crate) fn reset(&mut self, source: FrameSource) {
        *self = Self::new(source);
    }

    /// One frame counted (shown or committed, by the source).
    pub(crate) fn frame(&mut self) {
        self.open.0 = self.open.0.saturating_add(1);
    }

    /// One frame the compositor discarded (`Presentation` only).
    pub(crate) fn discarded(&mut self) {
        self.open.1 = self.open.1.saturating_add(1);
    }

    /// Closes the buckets that ended by `now` and returns a report when one
    /// is due. The first call only starts the clock.
    pub(crate) fn tick(&mut self, now: Instant) -> Option<FrameStats> {
        let Some(since) = self.open_since else {
            self.open_since = Some(now);
            return None;
        };
        let mut closed_any = false;
        let mut since = since;
        while now.saturating_duration_since(since) >= BUCKET {
            self.closed.rotate_left(1);
            self.closed[BUCKETS - 1] = std::mem::take(&mut self.open);
            self.filled = (self.filled + 1).min(BUCKETS);
            since += BUCKET;
            closed_any = true;
            // After a long stall the window is all zeros: skip the rest of
            // the gap without counting every second of it.
            if now.saturating_duration_since(since) >= BUCKET * BUCKETS as u32 {
                self.closed = [(0, 0); BUCKETS];
                self.filled = BUCKETS;
                since = now;
            }
        }
        self.open_since = Some(since);
        if !closed_any {
            return None;
        }
        let stats = self.stats();
        let due = match self.last {
            None => true,
            Some((last, at)) => {
                now.saturating_duration_since(at) >= REPORT_SPACING && moved(last, stats)
            }
        };
        if due {
            self.last = Some((stats, now));
        }
        due.then_some(stats)
    }

    /// When the loop must tick again: the end of the open bucket, or `None`
    /// when nothing can be reported before the next frame (the clock has not
    /// started, or every bucket is empty and a zero rate would not move far
    /// enough from the last report to be reported).
    pub(crate) fn next_tick(&self) -> Option<Instant> {
        let since = self.open_since?;
        let empty = self.open == (0, 0) && self.closed.iter().all(|bucket| *bucket == (0, 0));
        let zero = FrameStats {
            fps_tenths: 0,
            discarded_tenths: (self.source == FrameSource::Presentation).then_some(0),
            source: self.source,
        };
        let settled = self.last.is_some_and(|(last, _)| !moved(last, zero));
        (!(empty && settled)).then_some(since + BUCKET)
    }

    fn stats(&self) -> FrameStats {
        let window = &self.closed[BUCKETS - self.filled..];
        let seconds = u64::try_from(self.filled).expect("at most five buckets");
        let tenths = |sum: u64| {
            // Rounded to the nearest tenth; at most 2^32 frames a bucket.
            u32::try_from((sum * 10 + seconds / 2) / seconds).unwrap_or(u32::MAX)
        };
        let frames: u64 = window.iter().map(|(frames, _)| u64::from(*frames)).sum();
        let discarded: u64 = window
            .iter()
            .map(|(_, discarded)| u64::from(*discarded))
            .sum();
        FrameStats {
            fps_tenths: tenths(frames),
            discarded_tenths: (self.source == FrameSource::Presentation).then(|| tenths(discarded)),
            source: self.source,
        }
    }
}

/// The threshold of decision `protocol/status-frame-stats`.
fn moved(last: FrameStats, now: FrameStats) -> bool {
    let beyond = |last: u32, now: u32| {
        let threshold = THRESHOLD_TENTHS.max(last.saturating_mul(THRESHOLD_PERCENT) / 100);
        last.abs_diff(now) >= threshold
    };
    last.source != now.source
        || beyond(last.fps_tenths, now.fps_tenths)
        || match (last.discarded_tenths, now.discarded_tenths) {
            (Some(last), Some(now)) => beyond(last, now) || ((last == 0) != (now == 0)),
            (last, now) => last.is_some() != now.is_some(),
        }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Feeds `fps` frames per second (and `discarded` discards) for `seconds`
    /// in 10 ms steps, ticking at the start of every step; returns the reports with their
    /// second.
    fn run(
        meter: &mut FrameMeter,
        start: Instant,
        from_ms: u64,
        seconds: u64,
        fps: u64,
        discarded: u64,
    ) -> Vec<(u64, FrameStats)> {
        let mut reports = Vec::new();
        for step in 0..seconds * 100 {
            let ms = from_ms + step * 10;
            // Frames spread evenly: frame k of a second falls at k * 1000 / fps ms.
            let in_second = ms % 1000;
            let due = |rate: u64| {
                (0..rate)
                    .filter(|k| (in_second..in_second + 10).contains(&(k * 1000 / rate)))
                    .count()
            };
            // The loop closes the second before it counts what arrived since.
            if let Some(stats) = meter.tick(start + Duration::from_millis(ms)) {
                reports.push((ms / 1000, stats));
            }
            for _ in 0..due(fps) {
                meter.frame();
            }
            for _ in 0..due(discarded) {
                meter.discarded();
            }
        }
        reports
    }

    fn shown(fps_tenths: u32, discarded_tenths: u32) -> FrameStats {
        FrameStats {
            fps_tenths,
            discarded_tenths: Some(discarded_tenths),
            source: FrameSource::Presentation,
        }
    }

    #[test]
    fn steady_rate_reports_once() {
        let start = Instant::now();
        let mut meter = FrameMeter::new(FrameSource::Presentation);
        let reports = run(&mut meter, start, 0, 30, 60, 0);
        assert_eq!(reports, vec![(1, shown(600, 0))]);
    }

    #[test]
    fn a_change_is_reported_at_most_every_five_seconds() {
        let start = Instant::now();
        let mut meter = FrameMeter::new(FrameSource::Presentation);
        assert_eq!(run(&mut meter, start, 0, 10, 60, 0).len(), 1);
        let reports = run(&mut meter, start, 10_000, 20, 30, 0);
        assert!(!reports.is_empty(), "the drop is reported");
        let mut previous = 1;
        for (second, _) in &reports {
            assert!(second - previous >= 5, "{reports:?}");
            previous = *second;
        }
        assert_eq!(reports.last().map(|(_, stats)| *stats), Some(shown(300, 0)));
    }

    #[test]
    fn small_moves_stay_below_the_threshold() {
        let start = Instant::now();
        let mut meter = FrameMeter::new(FrameSource::Presentation);
        assert_eq!(run(&mut meter, start, 0, 10, 144, 0).len(), 1);
        // 3 % of 144 is 4.3 fps: 141 does not move the report.
        assert!(run(&mut meter, start, 10_000, 20, 141, 0).is_empty());
        // Below 33 fps the 1 fps floor applies: 30 → 29.4 stays quiet.
        let mut low = FrameMeter::new(FrameSource::Commit);
        assert_eq!(run(&mut low, start, 0, 10, 30, 0).len(), 1);
        let mut quiet = Vec::new();
        for second in 10..30 {
            // 29 or 30 frames a second: at most 0.8 fps below.
            let fps = if second % 3 == 0 { 29 } else { 30 };
            quiet.extend(run(&mut low, start, second * 1000, 1, fps, 0));
        }
        assert!(quiet.is_empty(), "{quiet:?}");
    }

    #[test]
    fn discards_appearing_are_reported() {
        let start = Instant::now();
        let mut meter = FrameMeter::new(FrameSource::Presentation);
        run(&mut meter, start, 0, 10, 60, 0);
        let reports = run(&mut meter, start, 10_000, 10, 60, 2);
        assert_eq!(
            reports.last().map(|(_, stats)| *stats),
            Some(shown(600, 20))
        );
    }

    #[test]
    fn commit_source_has_no_discarded_rate() {
        let start = Instant::now();
        let mut meter = FrameMeter::new(FrameSource::Commit);
        let reports = run(&mut meter, start, 0, 3, 30, 0);
        assert_eq!(
            reports,
            vec![(
                1,
                FrameStats {
                    fps_tenths: 300,
                    discarded_tenths: None,
                    source: FrameSource::Commit,
                }
            )]
        );
    }

    #[test]
    fn a_stall_reads_as_zero_and_a_reset_reports_again() {
        let start = Instant::now();
        let mut meter = FrameMeter::new(FrameSource::Presentation);
        run(&mut meter, start, 0, 10, 60, 0);
        // No iteration for a minute (no frames): the next tick sees zero.
        assert_eq!(
            meter.tick(start + Duration::from_secs(70)),
            Some(shown(0, 0))
        );
        meter.reset(FrameSource::Commit);
        let reports = run(&mut meter, start, 80_000, 2, 60, 0);
        assert_eq!(
            reports.len(),
            1,
            "a new surface reports after its first second"
        );
        assert_eq!(reports[0].1.source, FrameSource::Commit);
    }

    #[test]
    fn next_tick_stops_when_a_low_rate_would_not_report_zero() {
        let start = Instant::now();
        let second = |n: u32| start + BUCKET * n;
        let mut meter = FrameMeter::new(FrameSource::Commit);
        meter.tick(start);
        meter.frame();
        meter.frame();
        let mut last = None;
        for n in 1..=4 {
            last = meter.tick(second(n)).or(last);
        }
        // One frame in the fifth second; the window then reports 0.2 fps.
        meter.frame();
        let mut ticks = 0;
        while let Some(at) = meter.next_tick() {
            ticks += 1;
            assert!(ticks <= 12, "the meter settles: last {last:?}");
            last = meter.tick(at).or(last);
        }
        let last = last.expect("a report");
        assert_eq!(
            last.fps_tenths, 2,
            "the last report stays below 1 fps, so zero is never reported: {last:?}"
        );
    }

    #[test]
    fn next_tick_follows_the_decay_and_stops_once_zero_is_reported() {
        let start = Instant::now();
        let mut meter = FrameMeter::new(FrameSource::Presentation);
        assert_eq!(meter.next_tick(), None, "the clock has not started");
        run(&mut meter, start, 0, 3, 60, 0);
        // Frames stop: the loop now wakes only at next_tick.
        let mut ticks = 0;
        let mut last = None;
        while let Some(at) = meter.next_tick() {
            ticks += 1;
            assert!(ticks <= 12, "the decay ends within the window and spacing");
            last = meter.tick(at).or(last);
        }
        assert_eq!(
            last,
            Some(shown(0, 0)),
            "zero is reported before the meter sleeps"
        );
        assert!(ticks >= BUCKETS, "the window decays one second at a time");
        meter.frame();
        assert!(
            meter.next_tick().is_some(),
            "a new frame needs a report again"
        );
    }
}
