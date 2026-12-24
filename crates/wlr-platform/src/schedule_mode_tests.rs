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
        schedule.set_pacing(pacing(fps, FpsMode::Cap, refresh_mhz, None));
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
        let backend = if case.feedback {
            Backend::Feedback
        } else {
            Backend::Callbacks
        };
        let mut schedule = Schedule::new(now, 120, backend);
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

/// An exact cap asks for no feedback, so a period reported before it, late or
/// wrong, would hold its frames until the next change of the output mode.
#[test]
fn an_exact_cap_keeps_its_rate_whatever_period_the_divisor_was_told() {
    // Feedback of a frame of the old mode comes after the change to the new one.
    for (old_mhz, new_mhz, cap) in [
        (60_000, 144_000, 30),
        (60_000, 165_000, 30),
        (120_000, 144_000, 60),
    ] {
        let start = Instant::now();
        let old = refresh_period(Some(old_mhz));
        let mut schedule = Schedule::new(start, cap, Backend::Feedback);
        schedule.set_period(old);
        schedule.set_pacing(pacing(cap, FpsMode::Cap, Some(old_mhz), None));
        assert!(schedule.completed(start, start, PresentOutcome::Presented));
        schedule.set_period(refresh_period(Some(new_mhz)));
        schedule.set_pacing(pacing(cap, FpsMode::Cap, Some(new_mhz), None));
        schedule.presented_feedback(old, None, None, start + old.unwrap());
        assert_rate(&mut schedule, cap, &format!("{old_mhz} -> {new_mhz} mHz"));
    }

    // The compositor reports a period that is not the mode's.
    let start = Instant::now();
    let mode = Some(REFRESH_MHZ);
    let mut schedule = Schedule::new(start, 60, Backend::Feedback);
    schedule.set_period(refresh_period(mode));
    schedule.set_pacing(pacing(60, FpsMode::Cap, mode, None));
    assert!(schedule.completed(start, start, PresentOutcome::Presented));
    schedule.presented_feedback(
        refresh_period(Some(60_000)),
        None,
        None,
        start + Duration::from_millis(17),
    );
    schedule.set_pacing(pacing(50, FpsMode::Cap, mode, None));
    assert_rate(&mut schedule, 50, "60 Hz reported on 120 Hz");
}

/// Presents at every deadline and expects `cap` frames a second.
fn assert_rate(schedule: &mut Schedule, cap: u32, label: &str) {
    const FRAMES: u32 = 600;
    let first = schedule.next_frame;
    for _ in 0..FRAMES {
        let at = schedule.next_frame;
        assert!(schedule.completed(at, at, PresentOutcome::Presented));
    }
    let rate = f64::from(FRAMES) / (schedule.next_frame - first).as_secs_f64();
    assert!(
        (rate - f64::from(cap)).abs() < f64::from(cap) * 0.01,
        "{label}: {rate:.2} fps at cap {cap}"
    );
}

/// A divisor entered from another mode knows neither the commits nor the clock
/// from before, whatever the mode between was.
#[test]
fn a_divisor_entered_from_another_mode_starts_with_a_clean_clock() {
    let start = Instant::now();
    let period = refresh_period(Some(REFRESH_MHZ)).unwrap();
    let set = |schedule: &mut Schedule, cap| {
        schedule.set_period(Some(period));
        schedule.set_pacing(pacing(cap, FpsMode::Cap, Some(REFRESH_MHZ), None));
    };
    // Under a cap of 50 the grid holds as many refreshes as the divisor, under 90 fewer.
    for between in [50, 90, 120] {
        let mut schedule = Schedule::new(start, 60, Backend::Feedback);
        set(&mut schedule, 60);
        assert!(schedule.completed(start, start, PresentOutcome::Presented));
        let slow = refresh_period(Some(60_000));
        schedule.presented_feedback(slow, None, None, start + period * 2);
        set(&mut schedule, between);
        let frame = schedule.frame_id();
        let commit = start + Duration::from_millis(100);
        assert!(schedule.completed(commit, commit, PresentOutcome::Presented));

        set(&mut schedule, 60);
        let due = schedule.next_frame;
        assert!(due >= commit + period * 2 - period / 2, "cap {between}");
        assert!(due <= commit + period * 2, "cap {between}: the old clock");
        // Late feedback of the frame committed in the mode between.
        let vblank = commit + LATCH;
        let shown = Shown {
            frame,
            vblank,
            seq: 20,
        };
        schedule.presented_feedback(Some(period), None, Some(shown), vblank);
        assert_eq!(schedule.next_frame, due, "cap {between}: the old commit");
    }
}
