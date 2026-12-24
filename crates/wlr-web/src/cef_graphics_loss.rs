//! Whether a page lost its WebGL context to the end of the GPU process (decision
//! `web/lost-webgl-recreates-browser`); performs no I/O.
use std::time::{Duration, Instant};

/// How much time awake may separate the end of the GPU process from the page's report:
/// they come on different pipes, in either order. A context lost without such an end was
/// dropped by the page itself.
const APART: Duration = Duration::from_secs(30);

/// What one page said of its WebGL context, and its last pause: a frozen page reports
/// only after it wakes, however long that takes.
#[derive(Debug, Default)]
pub(crate) struct PageGraphics {
    lost: Option<Instant>,
    slept: Option<(Instant, Option<Instant>)>,
}
impl PageGraphics {
    /// The page confirmed that it is paused, or that it runs.
    pub(crate) fn activity(&mut self, paused: bool, now: Instant) {
        match (&mut self.slept, paused) {
            (Some((_, None)), true) => {}
            (slept, true) => *slept = Some((now, None)),
            (Some((_, woke @ None)), false) => *woke = Some(now),
            (_, false) => {}
        }
    }

    pub(crate) fn lost(&mut self, now: Instant) {
        self.lost = Some(now);
    }

    /// The page does not draw any more since the GPU process ended at `gpu_replaced_at`.
    pub(crate) fn broken_by(&self, gpu_replaced_at: Instant) -> bool {
        self.lost.is_some_and(|lost| {
            let (from, to) = (gpu_replaced_at.min(lost), gpu_replaced_at.max(lost));
            let asleep = self.slept.map_or(Duration::ZERO, |(slept, woke)| {
                woke.unwrap_or(to)
                    .min(to)
                    .saturating_duration_since(slept.max(from))
            });
            (to - from).saturating_sub(asleep) <= APART
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loss_belongs_to_a_gpu_end_near_it_in_either_order() {
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let mut page = PageGraphics::default();
        assert!(!page.broken_by(at(100)), "nothing reported");
        page.lost(at(100));
        assert!(page.broken_by(at(70)));
        assert!(page.broken_by(at(101)), "the pipes keep no order");
        assert!(!page.broken_by(at(69)), "dropped by the page itself");
        assert!(!page.broken_by(at(131)));
    }

    #[test]
    fn page_that_slept_through_the_gpu_end_reports_after_it_wakes() {
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        for ended in [95, 110] {
            let mut page = PageGraphics::default();
            page.activity(true, at(100));
            page.activity(true, at(200));
            page.lost(at(4000));
            assert!(
                page.broken_by(at(ended)),
                "the report came before the reply"
            );
            page.activity(false, at(4001));
            page.activity(false, at(4002));
            assert!(page.broken_by(at(ended)));
        }
    }

    #[test]
    fn pause_does_not_excuse_time_awake() {
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let mut page = PageGraphics::default();
        page.activity(true, at(100));
        page.activity(false, at(200));
        page.lost(at(231));
        assert!(!page.broken_by(at(150)), "awake for 31 s before the report");
        assert!(!page.broken_by(at(60)), "awake for 40 s before the pause");
    }
}
