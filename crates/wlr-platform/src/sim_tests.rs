//! Structural counters of the synthetic loop, without a GPU.
//!
//! The synchronous fake presenter acquires, draws and presents inline on the
//! loop thread, like a single-output Shared host. Its counts
//! are the expectations a Shared presenter must meet. Timing uses the real
//! clock, so the bounds carry small tolerances.
use super::*;
use crate::{PresentOutcome, StopToken};
use std::sync::mpsc;
use std::task::Waker;

#[derive(Debug, thiserror::Error)]
#[error("fake presenter")]
struct FakeError;

struct Inline(Arc<SimDisplay>);
impl Presenter for Inline {
    type Error = FakeError;
    fn resize(&mut self, _: SurfaceSize) -> Result<(), FakeError> {
        Ok(())
    }
    fn present(&mut self, _: Duration) -> Result<PresentOutcome, FakeError> {
        let Some(image) = self.0.acquire() else {
            return Ok(PresentOutcome::Skipped);
        };
        self.0.present(image, Some(Instant::now()));
        Ok(PresentOutcome::Presented)
    }
}

/// Asynchronous fake with the current Shared lane shape: the loop requests a
/// frame, another thread acquires/presents and returns a receipt plus a wake.
struct Lane {
    requests: mpsc::SyncSender<()>,
    receipts: mpsc::Receiver<Instant>,
    wake: Option<crate::PresentationWakeSource>,
    in_flight: bool,
    last: Option<Instant>,
    worker: Option<std::thread::JoinHandle<()>>,
}
impl Lane {
    fn new(display: Arc<SimDisplay>) -> Self {
        let (requests, wanted) = mpsc::sync_channel::<()>(1);
        let (sent, receipts) = mpsc::sync_channel(1);
        let (waker, wake): (Waker, _) = crate::presentation_wake().expect("wake");
        let worker = std::thread::spawn(move || {
            while wanted.recv().is_ok() {
                let image = display.acquire().expect("free image");
                display.present(image, Some(Instant::now()));
                if sent.send(Instant::now()).is_err() {
                    return;
                }
                waker.wake_by_ref();
            }
        });
        Self {
            requests,
            receipts,
            wake: Some(wake),
            in_flight: false,
            last: None,
            worker: Some(worker),
        }
    }
}
impl Presenter for Lane {
    type Error = FakeError;
    fn resize(&mut self, _: SurfaceSize) -> Result<(), FakeError> {
        Ok(())
    }
    fn take_wake_source(&mut self) -> Option<crate::PresentationWakeSource> {
        self.wake.take()
    }
    fn native_receipt_wake_registered(&mut self) -> bool {
        true
    }
    fn present(&mut self, _: Duration) -> Result<PresentOutcome, FakeError> {
        if let Ok(completed) = self.receipts.try_recv() {
            self.in_flight = false;
            self.last = Some(completed);
            return Ok(PresentOutcome::Presented);
        }
        if !self.in_flight {
            self.in_flight = true;
            self.requests.send(()).map_err(|_| FakeError)?;
        }
        Ok(PresentOutcome::Pending)
    }
    fn submission_receipt_ready(&self) -> bool {
        true
    }
    fn last_submission_time(&self) -> Option<Instant> {
        self.last
    }
    fn shutdown(&mut self) -> Result<(), FakeError> {
        let (closed, _) = mpsc::sync_channel(1);
        drop(std::mem::replace(&mut self.requests, closed));
        // Unblock a lane waiting to deliver its last receipt.
        while self.receipts.try_recv().is_ok() {}
        if let Some(worker) = self.worker.take() {
            worker.join().map_err(|_| FakeError)?;
        }
        Ok(())
    }
}

fn display(refresh_hz: f64) -> Arc<SimDisplay> {
    SimDisplay::new(SimConfig {
        refresh_hz,
        jitter: Duration::ZERO,
        acquire_delay: Duration::ZERO,
        idle_callback: None,
        callback_jitter: Duration::ZERO,
        size: PhysicalSize {
            width: 64,
            height: 64,
        },
    })
}

fn options(max_fps: u32, seconds: f64) -> RunOptions {
    options_in(max_fps, crate::FpsMode::Cap, seconds)
}

fn options_in(max_fps: u32, fps_mode: crate::FpsMode, seconds: f64) -> RunOptions {
    RunOptions {
        pointer_policy: crate::PointerPolicy::Passthrough,
        mode: OutputMode::Background {
            output: "sim-0".into(),
        },
        duration: Some(Duration::from_secs_f64(seconds)),
        max_fps,
        fps_mode,
        stop: StopToken::default(),
        hold: crate::SurfaceHold::default(),
    }
}

/// Runs a warmup and returns per-present loop iterations over the window.
fn measure<R: Presenter<Error = FakeError>>(
    max_fps: u32,
    refresh: f64,
    make: impl FnOnce(Arc<SimDisplay>) -> R,
) -> (SimStats, f64) {
    measure_in(max_fps, crate::FpsMode::Cap, refresh, make)
}

fn measure_in<R: Presenter<Error = FakeError>>(
    max_fps: u32,
    fps_mode: crate::FpsMode,
    refresh: f64,
    make: impl FnOnce(Arc<SimDisplay>) -> R,
) -> (SimStats, f64) {
    measure_on(display(refresh), max_fps, fps_mode, make)
}

fn measure_on<R: Presenter<Error = FakeError>>(
    display: Arc<SimDisplay>,
    max_fps: u32,
    fps_mode: crate::FpsMode,
    make: impl FnOnce(Arc<SimDisplay>) -> R,
) -> (SimStats, f64) {
    let observed = Arc::clone(&display);
    let window = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        let first = observed.stats();
        std::thread::sleep(Duration::from_millis(800));
        observed.stats().since(&first)
    });
    let report = run(
        options_in(max_fps, fps_mode, 1.1),
        Arc::clone(&display),
        // Never held: the factory runs once.
        {
            let mut make = Some(make);
            move |target, _| {
                let make = make.take().expect("one factory call");
                Ok::<_, FactoryError<FakeError>>(make(target.0))
            }
        },
    )
    .expect("sim run");
    assert_eq!(report.reason, StopReason::Deadline);
    let stats = window.join().expect("window");
    let per_frame = stats.loop_iterations as f64 / stats.presents as f64;
    (stats, per_frame)
}

#[test]
fn inline_presenter_uses_one_iteration_per_frame_when_cap_exceeds_refresh() {
    let (stats, per_frame) = measure(180, 120.0, Inline);
    let fps = stats.presents as f64 / 0.8;
    // 96 refreshes in the 0.8 s window, plus one frame at its edge.
    assert!((112.0..=121.25).contains(&fps), "fps {fps}");
    assert!(per_frame <= 1.1, "iterations per frame {per_frame}");
    assert!(stats.idle_timeout_dispatches * 20 <= stats.presents);
}

#[test]
fn inline_presenter_cap_below_refresh_adds_timer_iterations() {
    // Cap 60 on 120 Hz (n = 2): a callback is requested with the previous
    // present, then grants permission before the next timer target.
    let (stats, per_frame) = measure(60, 120.0, Inline);
    let fps = stats.presents as f64 / 0.8;
    assert!((56.0..=61.0).contains(&fps), "fps {fps}");
    assert!(
        (1.8..=3.1).contains(&per_frame),
        "iterations per frame {per_frame}"
    );
    assert!(
        stats.non_frame_iterations <= 1,
        "frame timers and callbacks do frame work: {stats:?}"
    );
    assert!(
        stats.callback_dispatches.abs_diff(stats.presents) <= 2,
        "one callback dispatch per present, allowing window edges: {stats:?}"
    );
}

#[test]
fn inline_presenter_cap60_counts_callback_and_present_phases() {
    for refresh in [120.0, 144.0] {
        let display = SimDisplay::new(SimConfig {
            // The idle callback can arrive before the divisor timer target or
            // the exact cap's present floor, leaving one more wake for present.
            acquire_delay: Duration::from_millis(4),
            idle_callback: Some(Duration::from_millis(1)),
            ..display(refresh).config()
        });
        let (stats, _) = measure_on(display, 60, crate::FpsMode::Cap, Inline);
        let frame_iterations = stats.loop_iterations - stats.non_frame_iterations;
        // Either edge can split a present from its iteration accounting.
        // A trailing frame can also request and receive its callback before
        // the window closes, so the three-phase upper bound has extra slack.
        let edge_slack = 2;
        let label = format!("{refresh} Hz cap60: {stats:?}");
        assert!(stats.presents >= 30, "too few sampled frames: {label}");
        assert!(
            stats.attempts.abs_diff(stats.presents) <= edge_slack,
            "one inline attempt per present: {label}"
        );
        assert!(
            stats.callbacks.abs_diff(stats.presents) <= edge_slack,
            "one callback receipt per present: {label}"
        );
        if refresh == 120.0 {
            assert!(
                frame_iterations <= 2 * stats.presents + edge_slack,
                "the divisor requests with present, at most two iterations per frame: {label}"
            );
        } else {
            assert!(
                frame_iterations > 2 * stats.presents + edge_slack,
                "the exact cap can request, receive and present separately: {label}"
            );
            assert!(
                frame_iterations <= 3 * stats.presents + edge_slack + 1,
                "at most three frame iterations per present: {label}"
            );
        }
    }
}

#[test]
fn sim_counts_update_only_iterations_after_start() {
    struct Idle;

    impl Presenter for Idle {
        type Error = FakeError;

        fn resize(&mut self, _: SurfaceSize) -> Result<(), FakeError> {
            Ok(())
        }

        fn frame_pending(&self) -> bool {
            false
        }

        fn update_interval(&self) -> Option<Duration> {
            Some(Duration::from_millis(1))
        }

        fn present(&mut self, _: Duration) -> Result<PresentOutcome, FakeError> {
            panic!("an idle presenter has no frame to submit")
        }
    }

    let display = display(120.0);
    run(options(60, 0.1), Arc::clone(&display), |_, _| {
        Ok::<_, FactoryError<FakeError>>(Idle)
    })
    .expect("sim run");
    let stats = display.stats();
    assert!(stats.non_frame_iterations > 0, "{stats:?}");
    assert_eq!(stats.non_frame_iterations + 1, stats.loop_iterations);
    assert_eq!(stats.non_frame_iterations, stats.idle_timeout_dispatches);
}

/// Shown intervals (vblanks between latched images) as whole periods.
fn shown_refreshes(stats: &SimStats, refresh: f64) -> Vec<(u64, u64)> {
    let period_buckets = 1.0 / refresh / BUCKET.as_secs_f64();
    let mut shown = std::collections::BTreeMap::new();
    for (bucket, count) in stats.scanout_interval.buckets.iter().enumerate() {
        if *count != 0 {
            *shown
                .entry((bucket as f64 / period_buckets).round() as u64)
                .or_insert(0) += count;
        }
    }
    shown.into_iter().collect()
}

#[test]
fn refresh_divisor_shows_every_nth_refresh_without_alternation() {
    // The callback grants permission at the vblank that latches the
    // previous frame. The absolute timer keeps the attempt near the same
    // vblank phase each frame.
    for divisor in [2, 3] {
        let mode = crate::FpsMode::RefreshDivisor(crate::RefreshDivisor::new(divisor).unwrap());
        let (stats, _) = measure_in(60, mode, 120.0, Inline);
        let shown = shown_refreshes(&stats, 120.0);
        let label = format!("divisor {divisor}: shown (refreshes, count) {shown:?}");
        let n = u64::from(divisor);
        assert!(
            shown.iter().all(|(refreshes, _)| *refreshes >= n - 1),
            "{label}"
        );
        let total: u64 = shown.iter().map(|(_, count)| count).sum();
        let at_n: u64 = shown.iter().filter(|(r, _)| *r == n).map(|(_, c)| c).sum();
        assert!(at_n * 10 >= total * 9, "{label}");
    }
}

#[test]
fn cap60_at_120_hz_without_feedback_keeps_its_rate_and_phase() {
    const REFRESH_MHZ: u32 = 120_000;
    const CAP: u32 = 60;
    const FRAMES: u32 = 1_000;
    let period = crate::schedule::refresh_period(Some(REFRESH_MHZ)).unwrap();
    let base = Instant::now();
    let first = base + Duration::from_millis(1);
    let mut schedule = Schedule::new(first, CAP).without_presentation_feedback();
    apply_rate(&mut schedule, &options(CAP, 1.0), Some(REFRESH_MHZ), None);
    let mut first_shown = None;
    let mut last_shown = 0;
    for frame in 0..FRAMES {
        // Request the callback with the commit and receive it at the next
        // simulated vblank, using synthetic instants.
        let callback = schedule.callback_due().map_or(first, |due| {
            let seq = (due - base).as_nanos() / period.as_nanos() + 1;
            base + period * u32::try_from(seq).unwrap()
        });
        schedule.permission = true;
        let start = schedule.next_frame.max(callback) + Duration::from_micros(200);
        assert!(schedule.ready(start), "frame {frame} at {start:?}");
        let commit = start + Duration::from_micros(1_500 + u64::from(frame % 5) * 200);
        assert!(schedule.completed(start, commit, PresentOutcome::Presented));
        assert_eq!(schedule.callback_due(), Some(commit));
        last_shown = (commit - base).as_nanos() / period.as_nanos() + 1;
        let first_shown = *first_shown.get_or_insert(last_shown);
        assert_eq!(
            last_shown - first_shown,
            2 * u128::from(frame),
            "scanout phase drift at frame {frame}"
        );
    }
    let elapsed = (last_shown - first_shown.unwrap()) as f64 * period.as_secs_f64();
    let rate = f64::from(FRAMES - 1) / elapsed;
    assert!(rate >= 0.97 * f64::from(CAP), "scanout rate {rate:.2} FPS");

    let target = schedule.next_frame;
    let start = target + period * 10 + period / 2;
    schedule.permission = true;
    assert!(schedule.ready(start), "frame after a stalled callback");
    let commit = start + Duration::from_millis(2);
    assert!(schedule.completed(start, commit, PresentOutcome::Presented));
    assert_eq!(
        schedule.next_frame,
        target + period * 13,
        "realign to the first refresh boundary after the next full divisor interval"
    );
}

/// Inline presenter whose work before the native present takes a
/// deterministic pseudo-random 0..3 ms.
struct Delayed(Arc<SimDisplay>, u32);
impl Presenter for Delayed {
    type Error = FakeError;
    fn resize(&mut self, _: SurfaceSize) -> Result<(), FakeError> {
        Ok(())
    }
    fn present(&mut self, _: Duration) -> Result<PresentOutcome, FakeError> {
        self.1 = self.1.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        std::thread::sleep(Duration::from_micros(u64::from(self.1 >> 8) % 3000));
        Inline(Arc::clone(&self.0)).present(Duration::ZERO)
    }
}

/// The cap limits the average with callback jitter and variable work. On a
/// timer-only divisor, a change in commit phase can shift the scanout by one
/// refresh in either direction. Exact caps retain their integral hold floor.
fn cap_is_an_upper_bound(refresh: f64, cases: &[(u32, crate::FpsMode)]) {
    let mut failures = Vec::new();
    for &(max_fps, mode) in cases {
        let mhz = (refresh * 1000.0).round() as u32;
        let pacing = crate::schedule::pacing(max_fps, mode, Some(mhz), None);
        let exact = matches!(pacing, crate::schedule::Pacing::Grid { .. });
        let rate = 1.0 / pacing.nominal().as_secs_f64();
        let ratio = refresh / rate;
        let low = if exact {
            ratio.floor()
        } else {
            ratio.round() - 1.0
        } as u64;
        let display = SimDisplay::new(SimConfig {
            callback_jitter: Duration::from_secs_f64(0.4 / refresh),
            idle_callback: Some(Duration::from_micros(1600)),
            ..display(refresh).config()
        });
        let (stats, per_frame) = measure_on(display, max_fps, mode, |display| Delayed(display, 7));
        let shown = shown_refreshes(&stats, refresh);
        let label = format!(
            "{refresh} Hz {mode:?} cap {max_fps}: shown {shown:?}, presents {}, \
             iterations per frame {per_frame:.2}",
            stats.presents
        );
        eprintln!("{label}");
        // Allow one extra frame at the 0.8 s window edge and one when two
        // consecutive frames land on opposite sides of their timer targets.
        let limit = (rate * 0.8).floor() as u64 + 2;
        let least = if exact {
            (rate * 0.8 * 0.98).floor() as u64 - 1
        } else {
            0
        };
        if shown.iter().any(|(refreshes, _)| *refreshes < low)
            || stats.presents > limit
            || stats.presents < least
        {
            failures.push(format!("{label} (limit {least}..={limit}, holds >= {low})"));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

fn divisor(n: u32) -> crate::FpsMode {
    crate::FpsMode::RefreshDivisor(crate::RefreshDivisor::new(n).unwrap())
}

#[test]
fn cap_is_an_upper_bound_at_120_hz() {
    cap_is_an_upper_bound(
        120.0,
        &[
            (60, divisor(2)),
            (60, divisor(3)),
            (40, crate::FpsMode::Cap),
            (60, crate::FpsMode::Cap),
            (50, crate::FpsMode::Cap),
            (100, crate::FpsMode::Cap),
            (90, crate::FpsMode::Cap),
        ],
    );
}

#[test]
fn cap_is_an_upper_bound_at_144_hz() {
    cap_is_an_upper_bound(
        144.0,
        &[
            (60, divisor(2)),
            (60, divisor(3)),
            (72, crate::FpsMode::Cap),
            (100, crate::FpsMode::Cap),
            (60, crate::FpsMode::Cap),
        ],
    );
}

/// The Shared lane shape (request, another thread presents, receipt and
/// wake) keeps the exact cap with the same schedule: 100 on 144 Hz.
#[test]
fn lane_presenter_keeps_the_exact_cap() {
    let (stats, per_frame) = measure(100, 144.0, Lane::new);
    let shown = shown_refreshes(&stats, 144.0);
    let label = format!(
        "presents {}, shown {shown:?}, iterations per frame {per_frame:.2}",
        stats.presents
    );
    assert!((77..=81).contains(&stats.presents), "{label}");
    assert!(
        shown.iter().all(|(refreshes, _)| *refreshes >= 1),
        "{label}"
    );
}

#[test]
fn lane_presenter_needs_extra_iterations_for_request_and_receipt() {
    let (stats, per_frame) = measure(180, 120.0, Lane::new);
    let fps = stats.presents as f64 / 0.8;
    // 96 refreshes in the 0.8 s window, plus one frame at its edge.
    assert!((100.0..=121.25).contains(&fps), "fps {fps}");
    assert!(per_frame >= 1.8, "iterations per frame {per_frame}");
    assert!(
        stats.wake_dispatches * 10 >= stats.presents * 8,
        "{stats:?}"
    );
}

#[test]
fn delayed_acquire_limits_only_its_own_output() {
    let slow = SimDisplay::new(SimConfig {
        acquire_delay: Duration::from_millis(50),
        ..display(120.0).config()
    });
    let report = run(options(180, 0.5), Arc::clone(&slow), |target, _| {
        Ok::<_, FactoryError<FakeError>>(Inline(target.0))
    })
    .expect("slow run");
    assert!((8..=11).contains(&report.frames_presented), "{report:?}");
}

#[test]
fn ring_releases_images_only_on_vblank_and_callbacks_follow_latch() {
    let display = display(100.0);
    let first = display.acquire().expect("first");
    let second = display.acquire().expect("second");
    let third = display.acquire().expect("third");
    assert_ne!(first, second);
    display.present(first, None);
    display.present(second, None);
    display.release(third);
    let now = Instant::now();
    let callback = display.callback_time(now);
    // Second image latches one vblank after the first.
    assert!(callback - now > Duration::from_millis(10));
    assert!(callback - now <= Duration::from_millis(20) + Duration::from_millis(1));
    let stats = display.stats();
    assert_eq!((stats.presents, stats.released), (2, 1));
    assert_eq!(stats.present_interval.count, 1);
}

#[test]
fn histogram_quantiles_and_window_difference() {
    let mut histogram = Histogram::default();
    let earlier = histogram.clone();
    for millis in [1, 2, 3, 4, 100] {
        histogram.record(Duration::from_millis(millis));
    }
    let window = histogram.since(&earlier);
    assert_eq!(window.count, 5);
    assert!((window.quantile_ms(0.5).unwrap() - 3.1).abs() < 1e-9);
    assert!((window.quantile_ms(0.99).unwrap() - 100.1).abs() < 1e-9);
    assert_eq!(window.mean_ms(), Some(22.0));
}

/// The scanout interval is what the display shows: images presented back to
/// back still latch one vblank apart, and a vblank without a new image
/// lengthens the shown interval whatever the present-call timing was.
#[test]
fn scanout_interval_counts_vblanks_between_latched_images() {
    let display = display(100.0);
    let first = display.acquire().expect("first");
    let second = display.acquire().expect("second");
    display.present(first, None);
    display.present(second, None);
    std::thread::sleep(Duration::from_millis(25));
    display.callback_time(Instant::now());
    let stats = display.stats();
    assert_eq!(stats.scanout_interval.count, 1, "two latches, one interval");
    assert_eq!(
        stats.scanout_interval.max_ns, 10_000_000,
        "one vblank apart"
    );
    assert!(
        stats.present_interval.max_ns < 5_000_000,
        "presented back to back"
    );
    // Two vblanks pass with nothing new queued: the next image is shown
    // after a longer interval.
    let third = display.acquire().expect("third");
    std::thread::sleep(Duration::from_millis(20));
    display.present(third, None);
    std::thread::sleep(Duration::from_millis(15));
    display.callback_time(Instant::now());
    let stats = display.stats();
    assert_eq!(stats.scanout_interval.count, 2);
    assert!(stats.scanout_interval.max_ns >= 30_000_000, "{stats:?}");
}

/// Records the frame-rate reports of the loop (decision
/// `protocol/status-frame-stats`) around the inline presenter.
struct Reporting(
    Inline,
    Arc<std::sync::Mutex<Vec<(Instant, crate::FrameStats)>>>,
);
impl Presenter for Reporting {
    type Error = FakeError;
    fn resize(&mut self, size: SurfaceSize) -> Result<(), FakeError> {
        self.0.resize(size)
    }
    fn present(&mut self, elapsed: Duration) -> Result<PresentOutcome, FakeError> {
        self.0.present(elapsed)
    }
    fn frame_stats_changed(&mut self, stats: crate::FrameStats) {
        self.1
            .lock()
            .expect("report list poisoned by a failed test")
            .push((Instant::now(), stats));
    }
}

/// The loop measures the committed frames of the synthetic display and
/// reports once after the first second; a steady rate is not reported again.
#[test]
fn loop_reports_the_committed_frame_rate_once_while_steady() {
    let reports = Arc::new(std::sync::Mutex::new(Vec::new()));
    let started = Instant::now();
    let shared = Arc::clone(&reports);
    let report = run(options(20, 3.5), display(60.0), move |target, _| {
        Ok::<_, FactoryError<FakeError>>(Reporting(Inline(target.0), Arc::clone(&shared)))
    })
    .expect("sim run");
    assert!(report.frames_presented >= 60, "{report:?}");
    let reports = reports.lock().expect("report list").clone();
    assert_eq!(reports.len(), 1, "{reports:?}");
    let (at, stats) = reports[0];
    assert_eq!(stats.source, crate::FrameSource::Commit);
    assert_eq!(stats.discarded_tenths, None);
    // 20 fps cap over the first second; the first frame comes at once.
    assert!((170..=220).contains(&stats.fps_tenths), "{stats:?}");
    let after = at.saturating_duration_since(started);
    assert!(
        (Duration::from_millis(900)..Duration::from_millis(1500)).contains(&after),
        "{after:?}"
    );
}

/// A presenter with nothing to show and no source deadline sets no wait: the
/// loop sleeps until an event, and `stop()` from another thread is that event
/// even though the presenter registered no wake source of its own.
#[test]
fn idle_presenter_without_deadline_sleeps_until_stop() {
    struct Idle;

    impl Presenter for Idle {
        type Error = FakeError;

        fn resize(&mut self, _: SurfaceSize) -> Result<(), FakeError> {
            Ok(())
        }

        fn frame_pending(&self) -> bool {
            false
        }

        fn present(&mut self, _: Duration) -> Result<PresentOutcome, FakeError> {
            panic!("an idle presenter has no frame to submit")
        }
    }

    // Shorter than the first frame-rate report (one second), so nothing else is due.
    const STOP_AFTER: Duration = Duration::from_millis(500);
    let display = display(120.0);
    let run_options = options(60, 30.0);
    let stop = run_options.stop.clone();
    let stopper = std::thread::spawn(move || {
        std::thread::sleep(STOP_AFTER);
        stop.stop();
        Instant::now()
    });
    let report = run(run_options, Arc::clone(&display), |_, _| {
        Ok::<_, FactoryError<FakeError>>(Idle)
    })
    .expect("sim run");
    let returned = Instant::now();
    let stopped = stopper.join().expect("stopper");
    assert_eq!(report.reason, StopReason::Requested, "{report:?}");
    assert!(
        returned.saturating_duration_since(stopped) < Duration::from_secs(1),
        "stop wakes the sleeping loop"
    );
    let stats = display.stats();
    let counts = (stats.loop_iterations, stats.timeout_dispatches);
    assert!(
        stats.timeout_dispatches <= 1,
        "no wake without a deadline: (iterations, timeout dispatches) {counts:?}"
    );
    assert!(stats.loop_iterations <= 2, "{counts:?}");
}

/// Counts the presenters the factory installed and the ones retired.
struct Counted(Inline, Arc<std::sync::atomic::AtomicUsize>);
impl Presenter for Counted {
    type Error = FakeError;
    fn resize(&mut self, size: SurfaceSize) -> Result<(), FakeError> {
        self.0.resize(size)
    }
    fn present(&mut self, elapsed: Duration) -> Result<PresentOutcome, FakeError> {
        self.0.present(elapsed)
    }
    fn shutdown(&mut self) -> Result<(), FakeError> {
        self.1.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        Ok(())
    }
}

/// Sends one message per wake: the receipt a parking owner waits for.
struct Receipts(std::sync::Mutex<mpsc::Sender<()>>);
impl std::task::Wake for Receipts {
    fn wake(self: Arc<Self>) {
        let _ = self.0.lock().expect("receipt sender").send(());
    }
}

fn wait_until(what: &str, mut ready: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(3);
    while !ready() {
        assert!(Instant::now() < until, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A hold retires the presenter and is confirmed; while held nothing is
/// presented and the loop does not wake; release runs the factory again
/// (the sim's new configure) and frames resume.
#[test]
fn surface_hold_retires_sleeps_and_release_recreates() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let display = display(120.0);
    let run_options = options(60, 30.0);
    let (stop, hold) = (run_options.stop.clone(), run_options.hold.clone());
    let (installed, retired) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let runner = {
        let (display, installed, retired) = (
            Arc::clone(&display),
            Arc::clone(&installed),
            Arc::clone(&retired),
        );
        std::thread::spawn(move || {
            run(run_options, display, |target, _| {
                installed.fetch_add(1, Ordering::AcqRel);
                Ok::<_, FactoryError<FakeError>>(Counted(Inline(target.0), Arc::clone(&retired)))
            })
        })
    };
    wait_until("first frames", || display.stats().presents >= 5);

    let (sender, receipts) = mpsc::channel();
    hold.hold(Waker::from(Arc::new(Receipts(std::sync::Mutex::new(
        sender,
    )))));
    receipts
        .recv_timeout(Duration::from_secs(1))
        .expect("hold receipt");
    assert_eq!(hold.receipt(), Some(crate::HoldReceipt::Withdrawn));
    assert_eq!(
        retired.load(Ordering::Acquire),
        1,
        "presenter retired before the receipt"
    );
    // The iteration that confirmed may still be finishing its own bookkeeping.
    std::thread::sleep(Duration::from_millis(50));
    let before = display.stats();
    std::thread::sleep(Duration::from_millis(400));
    let held = display.stats().since(&before);
    assert_eq!(
        (held.presents, held.attempts, held.loop_iterations),
        (0, 0, 0),
        "held: no presents and no wakeups"
    );

    hold.release();
    assert_eq!(hold.receipt(), None);
    wait_until("frames after release", || {
        display.stats().since(&before).presents >= 5
    });
    assert_eq!(
        installed.load(Ordering::Acquire),
        2,
        "release reruns the factory once"
    );
    stop.stop();
    let report = runner.join().expect("runner").expect("sim run");
    assert_eq!(report.reason, StopReason::Requested, "{report:?}");
    assert_eq!(retired.load(Ordering::Acquire), 2);
}

/// Held before the run starts: no surface is ever made, the hold is confirmed
/// at once and the loop sleeps until stop.
#[test]
fn surface_held_from_start_never_runs_the_factory() {
    let display = display(60.0);
    let run_options = options(60, 30.0);
    let (stop, hold) = (run_options.stop.clone(), run_options.hold.clone());
    let (sender, receipts) = mpsc::channel();
    hold.hold(Waker::from(Arc::new(Receipts(std::sync::Mutex::new(
        sender,
    )))));
    let runner = {
        let display = Arc::clone(&display);
        std::thread::spawn(move || {
            run(run_options, display, |_, _| -> Result<Inline, _> {
                Err(FactoryError::Fatal(FakeError))
            })
        })
    };
    receipts
        .recv_timeout(Duration::from_secs(1))
        .expect("hold receipt");
    std::thread::sleep(Duration::from_millis(300));
    stop.stop();
    let report = runner.join().expect("runner").expect("sim run");
    assert_eq!(
        (report.reason, report.frames_presented),
        (StopReason::Requested, 0)
    );
    assert!(
        display.stats().loop_iterations <= 2,
        "{:?}",
        display.stats()
    );
}
