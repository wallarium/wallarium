//! When a long-running browser has used up so much of its memory or descriptors that
//! it needs relief, judged by its own growth (decision `web/browser-growth-relieved`);
//! performs no I/O.
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// A page still loads and fills its caches before this.
const WARM_UP: Duration = Duration::from_secs(10 * 60);
const EVERY: Duration = Duration::from_secs(60);
/// The level is the lowest of this many measurements: a passing peak is not growth.
const WINDOW: usize = 10;
/// Between two restarts of the GPU process for growth.
const REST: Duration = Duration::from_secs(60 * 60);
/// Chromium takes every end of its GPU process for a crash and gives hardware drawing up
/// after three of them, forgiving one in five minutes: after this all are forgiven, and
/// a restart cannot be the last straw.
const FORGIVEN: Duration = Duration::from_secs(3 * 5 * 60);
/// Share of the room above the settled level, in thousandths, that growth may take
/// while the wallpaper is shown, and while nobody sees it.
const SHOWN: u32 = 750;
const HIDDEN: u32 = 500;

/// What a browser holds, in thousandths of its limits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Level {
    pub(crate) memory: u32,
    /// Of the process nearest to its limit of open files.
    pub(crate) files: u32,
}
impl Level {
    fn lowest(self, other: Self) -> Self {
        Self {
            memory: self.memory.min(other.memory),
            files: self.files.min(other.files),
        }
    }
    /// How much of the room above `settled` is gone, in thousandths.
    fn grown_from(self, settled: Self) -> u32 {
        let share = |now: u32, settled: u32| {
            let room = 1000u32.saturating_sub(settled).max(1);
            now.saturating_sub(settled) * 1000 / room
        };
        share(self.memory, settled.memory).max(share(self.files, settled.files))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Relief {
    /// Chromium starts another GPU process; the page goes on.
    RestartGpu,
    /// That did not give the growth back: only a new browser does.
    NewBrowser,
}

#[derive(Debug, Default)]
pub(crate) struct Wear {
    /// Open views the measurements belong to: each has its share of the limits.
    views: usize,
    next: Option<Instant>,
    recent: VecDeque<Level>,
    settled: Option<Level>,
    /// The growth the last GPU restart was to give back, until it is judged.
    treated: Option<u32>,
    rests_until: Option<Instant>,
}
impl Wear {
    /// Whether to measure now, with `views` open views.
    pub(crate) fn due(&mut self, views: usize, now: Instant) -> bool {
        if self.views != views {
            *self = Self {
                views,
                rests_until: self.rests_until,
                ..Self::default()
            };
        }
        let due = now >= *self.next.get_or_insert(now + WARM_UP);
        if due {
            self.next = Some(now + EVERY);
        }
        due
    }

    /// Takes a measurement; `hidden` while nobody sees the wallpaper, `gpu_replaced_at` when
    /// a GPU process last took the place of another. Growth waits until Chromium forgave that end.
    pub(crate) fn observe(
        &mut self,
        level: Level,
        hidden: bool,
        gpu_replaced_at: Option<Instant>,
        now: Instant,
    ) -> Option<Relief> {
        if self.recent.len() == WINDOW {
            self.recent.pop_front();
        }
        self.recent.push_back(level);
        if self.recent.len() < WINDOW {
            return None;
        }
        let level = self.recent.iter().copied().reduce(Level::lowest)?;
        let grown = level.grown_from(*self.settled.get_or_insert(level));
        if self.treated.take().is_some_and(|before| grown > before / 2) {
            return Some(Relief::NewBrowser);
        }
        if grown < if hidden { HIDDEN } else { SHOWN }
            || self.rests_until.is_some_and(|until| now < until)
            || gpu_replaced_at.is_some_and(|ended| now.saturating_duration_since(ended) < FORGIVEN)
        {
            return None;
        }
        self.treated = Some(grown);
        self.recent.clear();
        self.rests_until = Some(now + REST);
        Some(Relief::RestartGpu)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn memory(memory: u32) -> Level {
        Level { memory, files: 10 }
    }

    /// One measurement a minute from the end of the warm-up.
    struct Run {
        wear: Wear,
        gpu_replaced_at: Option<Instant>,
        now: Instant,
    }
    impl Run {
        fn new() -> Self {
            let mut run = Self {
                wear: Wear::default(),
                gpu_replaced_at: None,
                now: Instant::now(),
            };
            assert!(!run.wear.due(1, run.now));
            run.now += WARM_UP - EVERY;
            run
        }
        fn minutes(&mut self, count: usize, level: Level, hidden: bool) -> Vec<Relief> {
            (0..count)
                .filter_map(|_| {
                    self.now += EVERY;
                    assert!(self.wear.due(1, self.now));
                    self.wear
                        .observe(level, hidden, self.gpu_replaced_at, self.now)
                })
                .collect()
        }
    }

    #[test]
    fn heavy_page_that_does_not_grow_is_left_alone() {
        let mut run = Run::new();
        assert_eq!(run.minutes(600, memory(930), true), []);
        assert_eq!(
            run.minutes(9, memory(999), true),
            [],
            "a peak is not growth"
        );
        assert_eq!(run.minutes(600, memory(930), true), []);
    }

    #[test]
    fn growth_restarts_the_gpu_process_sooner_while_nobody_sees_it() {
        for (hidden, below, enough) in [(false, 799, 800), (true, 599, 600)] {
            let mut run = Run::new();
            assert_eq!(run.minutes(10, memory(200), hidden), []);
            assert_eq!(run.minutes(20, memory(below), hidden), []);
            assert_eq!(
                run.minutes(10, memory(enough), hidden),
                [Relief::RestartGpu]
            );
        }
    }

    #[test]
    fn open_files_count_as_memory_does() {
        let mut run = Run::new();
        let files = |files| Level { memory: 200, files };
        assert_eq!(run.minutes(10, files(20), false), []);
        assert_eq!(run.minutes(10, files(760), false), [Relief::RestartGpu]);
    }

    #[test]
    fn restart_that_helps_is_repeated_only_after_new_growth() {
        let mut run = Run::new();
        run.minutes(10, memory(200), false);
        assert_eq!(run.minutes(10, memory(800), false), [Relief::RestartGpu]);
        assert_eq!(run.minutes(20, memory(300), false), []);
        assert_eq!(run.minutes(39, memory(850), false), [], "within the hour");
        assert_eq!(run.minutes(1, memory(850), false), [Relief::RestartGpu]);
    }

    #[test]
    fn restart_that_does_not_help_asks_for_a_new_browser_once() {
        let mut run = Run::new();
        run.minutes(10, memory(200), false);
        assert_eq!(run.minutes(10, memory(800), false), [Relief::RestartGpu]);
        assert_eq!(run.minutes(10, memory(790), false), [Relief::NewBrowser]);
    }

    #[test]
    fn growth_waits_until_chromium_forgave_a_crash_of_the_gpu_process() {
        let mut run = Run::new();
        run.minutes(10, memory(200), true);
        run.gpu_replaced_at = Some(run.now);
        assert_eq!(run.minutes(14, memory(900), true), []);
        assert_eq!(run.minutes(1, memory(900), true), [Relief::RestartGpu]);
    }

    #[test]
    fn another_number_of_views_settles_anew() {
        let mut run = Run::new();
        run.minutes(10, memory(200), false);
        assert!(!run.wear.due(2, run.now), "warms up again");
        assert_eq!(run.wear.settled, None);
    }
}
