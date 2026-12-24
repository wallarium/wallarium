//! Changes between pacing modes. The first frame committed in a new mode starts
//! that mode's cadence: nothing of the modes before it reaches the frames after.

use super::*;

const REFRESH_MHZ: u32 = 120_000;
/// How long before a vblank the simulated compositor latches a commit.
const LATCH: Duration = Duration::from_millis(2);
const TAIL: usize = 24;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    /// The refresh is unknown.
    Plain,
    EveryRefresh,
    Divisor(u32),
    /// An exact cap below half the refresh: its grid has a present floor.
    SlowGrid,
    /// An exact cap that some refreshes in a row can meet.
    FastGrid,
}

const MODES: [Mode; 6] = [
    Mode::Plain,
    Mode::EveryRefresh,
    Mode::Divisor(2),
    Mode::Divisor(3),
    Mode::SlowGrid,
    Mode::FastGrid,
];

impl Mode {
    fn apply(self, schedule: &mut Schedule) {
        let (refresh_mhz, fps) = match self {
            Self::Plain => (None, 60),
            Self::EveryRefresh => (Some(REFRESH_MHZ), 120),
            Self::Divisor(n) => (Some(REFRESH_MHZ), 120 / n),
            Self::SlowGrid => (Some(REFRESH_MHZ), 50),
            Self::FastGrid => (Some(REFRESH_MHZ), 90),
        };
        schedule.set_period(refresh_period(refresh_mhz));
        schedule.set_pacing(pacing(fps, FpsMode::Cap, refresh_mhz, None), true);
    }

    fn is_grid(self) -> bool {
        matches!(self, Self::SlowGrid | Self::FastGrid)
    }
}

/// When the output reports a vblank counter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Counter {
    Always,
    /// It disappears in the old mode and is back for the new one.
    LostBeforeTheChange,
    /// It disappears in the old mode for good.
    Lost,
}

#[derive(Clone, Copy, Debug)]
struct Case {
    feedback: bool,
    held: bool,
    counter: Counter,
    /// The last attempt before each change of mode is skipped.
    retry: bool,
}

fn cases() -> Vec<Case> {
    let mut cases = Vec::new();
    for retry in [false, true] {
        cases.push(Case {
            feedback: false,
            held: false,
            counter: Counter::Lost,
            retry,
        });
        for held in [false, true] {
            for counter in [Counter::Always, Counter::LostBeforeTheChange, Counter::Lost] {
                cases.push(Case {
                    feedback: true,
                    held,
                    counter,
                    retry,
                });
            }
        }
    }
    cases
}

/// A schedule on an output whose vblanks are whole periods after `base`.
struct Output {
    schedule: Schedule,
    base: Instant,
    now: Instant,
    has_counter: bool,
}

impl Output {
    fn new(base: Instant, now: Instant, case: Case) -> Self {
        let mut schedule = Schedule::new(now, 120);
        if !case.feedback {
            schedule = schedule.without_presentation_feedback();
        }
        schedule.held_commit = case.held;
        Self {
            schedule,
            base,
            now,
            has_counter: true,
        }
    }

    fn present(&mut self, at: Instant, case: Case) {
        let frame = self.schedule.frame_id();
        let feedback = case.feedback && self.schedule.wants_feedback();
        assert!(self.schedule.completed(at, at, PresentOutcome::Presented));
        self.now = at;
        if feedback {
            let period = refresh_period(Some(REFRESH_MHZ)).unwrap();
            let latched = (at + LATCH - self.base).as_nanos();
            let seq = u64::try_from(latched.div_ceil(period.as_nanos())).unwrap();
            let vblank = self.base + period * u32::try_from(seq).unwrap();
            self.now = vblank + Duration::from_micros(100);
            let shown = Shown { frame, vblank, seq };
            self.schedule.presented_feedback(
                Some(period),
                None,
                self.has_counter.then_some(shown),
                self.now,
            );
        }
        self.schedule.permission = true;
    }

    /// The next attempt is due at the pacing deadline and not before.
    fn due(&self) -> Instant {
        self.now.max(self.schedule.next_frame)
    }

    fn run(&mut self, frames: usize, case: Case) -> Vec<Instant> {
        (0..frames)
            .map(|_| {
                let at = self.due();
                self.present(at, case);
                at
            })
            .collect()
    }

    fn skip(&mut self) {
        let at = self.due();
        assert!(!self.schedule.completed(at, at, PresentOutcome::Skipped));
        self.now = at;
    }
}

/// Runs `modes` one after another and compares the last with a schedule that
/// knew no other mode.
fn assert_no_trace(modes: &[Mode], case: Case) {
    let label = format!("{modes:?}, {case:?}");
    let base = Instant::now();
    let (&last, before) = modes.split_last().unwrap();
    let mut output = Output::new(base, base + LATCH, case);
    let mut last_commit = base;
    for mode in before {
        mode.apply(&mut output.schedule);
        last_commit = *output.run(9, case).last().unwrap();
        if case.counter != Counter::Always {
            output.has_counter = false;
            #[cfg(target_os = "linux")]
            output.schedule.vblank_counter_lost();
        }
        if case.retry {
            output.skip();
        }
    }
    let skipped = output.now;
    last.apply(&mut output.schedule);
    assert_eq!(
        output.schedule.wants_feedback(),
        matches!(last, Mode::Divisor(_)),
        "{label}"
    );
    assert_eq!(
        output.schedule.commit_deadline().is_some(),
        case.feedback && matches!(last, Mode::Divisor(_)),
        "{label}"
    );
    if case.retry {
        assert!(
            output.schedule.next_frame >= skipped + MIN_RETRY_BACKOFF,
            "{label}: the change lost the backoff"
        );
    }
    if case.feedback
        && let Mode::Divisor(n) = last
    {
        let period = refresh_period(Some(REFRESH_MHZ)).unwrap();
        assert!(
            output.schedule.next_frame >= last_commit + period * n - period / 2,
            "{label}: the change lost the commit guard"
        );
    }
    if case.counter == Counter::LostBeforeTheChange {
        output.has_counter = true;
    }

    let first = output.due();
    let mut fresh = Output::new(base, last_commit, case);
    fresh.has_counter = output.has_counter;
    last.apply(&mut fresh.schedule);
    if case.retry && last.is_grid() {
        // A retry anchors a new grid at the last commit.
        fresh.present(last_commit, case);
        fresh.now = skipped;
        fresh.skip();
    }
    output.present(first, case);
    fresh.present(first, case);
    assert_eq!(output.run(TAIL, case), fresh.run(TAIL, case), "{label}");
}

#[test]
fn a_change_of_mode_leaves_no_trace_of_the_old_one() {
    for case in cases() {
        for from in MODES {
            for to in MODES {
                if from != to {
                    assert_no_trace(&[from, to], case);
                }
            }
        }
    }
}

#[test]
fn a_return_to_a_mode_starts_it_anew() {
    for case in cases() {
        for mode in MODES {
            for between in MODES {
                if mode != between {
                    assert_no_trace(&[mode, between, mode], case);
                }
            }
        }
    }
}
