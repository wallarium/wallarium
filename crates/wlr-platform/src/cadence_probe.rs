//! Live cadence probe for the Wayland loop (`sim` feature, i.e. `wlr-app --features bench`).
//!
//! `WLR_CADENCE_PROBE=FILE` writes one line per event: the attempt that presented
//! (`present FRAME start US done US`), each frame callback (`callback US`), each
//! `wp_presentation_feedback` (`fb FRAME seq SEQ tv_ns NS refresh_ns NS`), a
//! discarded frame (`discarded FRAME`) and, once a second, the structural
//! counters of [`crate::bench`] (`counters US name=value ...`). Times are µs
//! since the probe base; the `base` line gives that base as CLOCK_MONOTONIC
//! (`Instant` on Linux), the clock of wp_presentation `tv` (clock id 1).
//! `WLR_BENCH_STALL=PERIOD_S:MS` makes every attempt that starts at least
//! PERIOD_S seconds after the previous stall sleep MS milliseconds before the
//! present (a long frame); the probe logs it as `stall US MS`.
//!
//! While the probe is on it asks for `wp_presentation_feedback` on every frame
//! the schedule paces without it (every refresh, an exact cap; see
//! [`crate::frame_requests::feedback_request`]): one request a frame, never a
//! second one beside the schedule's. Those events are only logged.
//!
//! Without the feature every function is an empty inline function. Not a
//! scheduler input: nothing here changes what the loop decides.
#![cfg_attr(not(feature = "sim"), allow(unused_variables))]

use std::time::Instant;

/// Whether the probe is on (`WLR_CADENCE_PROBE` opened its file) and so wants
/// presentation feedback on frames the schedule requests none for. Always
/// false without the feature.
#[inline(always)]
pub(crate) fn wants_feedback() -> bool {
    #[cfg(feature = "sim")]
    {
        imp::enabled()
    }
    #[cfg(not(feature = "sim"))]
    {
        false
    }
}

/// The attempt of `frame` presented: started at `start`, native present returned at `done`.
#[inline(always)]
pub(crate) fn present(frame: u64, start: Instant, done: Instant) {
    #[cfg(feature = "sim")]
    imp::log(format_args!(
        "present {frame} start {} done {}",
        imp::us(start),
        imp::us(done)
    ));
}

/// A frame callback of the current surface arrived.
#[inline(always)]
pub(crate) fn callback(at: Instant) {
    #[cfg(feature = "sim")]
    imp::log(format_args!("callback {}", imp::us(at)));
}

/// `wp_presentation_feedback.presented` of `frame`.
#[inline(always)]
pub(crate) fn presented(frame: u64, seq: u64, tv_ns: u64, refresh_ns: u32) {
    #[cfg(feature = "sim")]
    imp::log(format_args!(
        "fb {frame} seq {seq} tv_ns {tv_ns} refresh_ns {refresh_ns} recv {}",
        imp::us(Instant::now())
    ));
}

/// `wp_presentation_feedback.discarded` of `frame`.
#[inline(always)]
pub(crate) fn discarded(frame: u64) {
    #[cfg(feature = "sim")]
    imp::log(format_args!("discarded {frame}"));
}

/// One loop iteration: once a second, logs the bench counters and flushes.
#[inline(always)]
pub(crate) fn tick(now: Instant) {
    #[cfg(feature = "sim")]
    imp::tick(now);
}

/// Before a native present: sleeps when `WLR_BENCH_STALL` says a stall is due.
#[inline(always)]
pub(crate) fn stall(now: Instant) {
    #[cfg(feature = "sim")]
    imp::stall(now);
}

/// The loop ended: final counters and flush.
#[inline(always)]
pub(crate) fn finish() {
    #[cfg(feature = "sim")]
    imp::counters(Instant::now());
}

#[cfg(feature = "sim")]
mod imp {
    use std::{
        io::{BufWriter, Write as _},
        sync::{Mutex, OnceLock},
        time::{Duration, Instant},
    };

    struct Sink {
        file: BufWriter<std::fs::File>,
        last_counters: Option<Instant>,
        last_stall: Option<Instant>,
    }

    fn sink() -> Option<&'static Mutex<Sink>> {
        static SINK: OnceLock<Option<Mutex<Sink>>> = OnceLock::new();
        SINK.get_or_init(|| {
            let path = std::env::var_os("WLR_CADENCE_PROBE")?;
            let file = std::fs::File::create(path).ok()?;
            Some(Mutex::new(Sink {
                file: BufWriter::new(file),
                last_counters: None,
                last_stall: None,
            }))
        })
        .as_ref()
    }

    fn base() -> Instant {
        static BASE: OnceLock<Instant> = OnceLock::new();
        *BASE.get_or_init(|| {
            let base = Instant::now();
            if let Some(sink) = sink() {
                let mut sink = sink.lock().expect("cadence probe sink is never poisoned");
                let _ = writeln!(sink.file, "base {base:?}");
            }
            base
        })
    }

    pub(super) fn enabled() -> bool {
        sink().is_some()
    }

    pub(super) fn us(at: Instant) -> u128 {
        at.saturating_duration_since(base()).as_micros()
    }

    pub(super) fn log(args: std::fmt::Arguments<'_>) {
        if let Some(sink) = sink() {
            base();
            let mut sink = sink.lock().expect("cadence probe sink is never poisoned");
            let _ = writeln!(sink.file, "{args}");
        }
    }

    pub(super) fn counters(now: Instant) {
        let Some(sink) = sink() else { return };
        let at = us(now);
        let values = crate::bench::snapshot();
        let mut sink = sink.lock().expect("cadence probe sink is never poisoned");
        sink.last_counters = Some(now);
        let _ = write!(sink.file, "counters {at}");
        for (counter, value) in crate::bench::Counter::ALL.iter().zip(values) {
            let _ = write!(sink.file, " {}={value}", counter.name());
        }
        let _ = writeln!(sink.file);
        let _ = sink.file.flush();
    }

    pub(super) fn tick(now: Instant) {
        let Some(sink) = sink() else { return };
        let due = sink
            .lock()
            .expect("cadence probe sink is never poisoned")
            .last_counters
            .is_none_or(|last| now.saturating_duration_since(last) >= Duration::from_secs(1));
        if due {
            counters(now);
        }
    }

    fn stall_spec() -> Option<(Duration, Duration)> {
        static SPEC: OnceLock<Option<(Duration, Duration)>> = OnceLock::new();
        *SPEC.get_or_init(|| {
            let value = std::env::var("WLR_BENCH_STALL").ok()?;
            let (period, ms) = value.split_once(':')?;
            Some((
                Duration::from_secs_f64(period.parse().ok()?),
                Duration::from_millis(ms.parse().ok()?),
            ))
        })
    }

    pub(super) fn stall(now: Instant) {
        let Some((period, length)) = stall_spec() else {
            return;
        };
        let Some(sink) = sink() else { return };
        {
            let mut sink = sink.lock().expect("cadence probe sink is never poisoned");
            let last = *sink.last_stall.get_or_insert(now);
            if now.saturating_duration_since(last) < period {
                return;
            }
            sink.last_stall = Some(now);
        }
        log(format_args!("stall {} {}", us(now), length.as_millis()));
        std::thread::sleep(length);
    }
}
