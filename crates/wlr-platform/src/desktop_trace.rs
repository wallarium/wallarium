//! Opt-in event-loop observations, independent of scheduling and visibility policy.

use std::{
    io::Write as _,
    time::{Duration, Instant},
};

use super::{PresentOutcome, StopReason};

#[derive(Clone, Copy)]
pub(super) enum TraceEnd {
    Running,
    Stopped(StopReason),
    Failed,
}

#[derive(Debug, Default)]
struct Counts {
    generation: u64,
    callbacks: u64,
    updates: u64,
    update_failures: u64,
    update_work: Duration,
    update_max: Duration,
    updates_without_permission: u64,
    update_work_without_permission: Duration,
    attempts: u64,
    presented: u64,
    pending: u64,
    skipped: u64,
    surface_lost: u64,
    present_failures: u64,
    callback_wait: Duration,
    permission_wait: Duration,
    gate_closed: Duration,
}

// Fixed logarithmic duration bins are descriptive, never acceptance thresholds.
const LATENCY_UPPER_NS: [u64; 12] = [
    1_000_000,
    2_000_000,
    4_000_000,
    8_000_000,
    16_000_000,
    32_000_000,
    64_000_000,
    128_000_000,
    256_000_000,
    512_000_000,
    1_024_000_000,
    u64::MAX,
];

#[derive(Debug, Default)]
struct Latency {
    count: u64,
    sum_ns: u64,
    max_ns: u64,
    histogram: [u64; 12],
    lost: bool,
}
impl Latency {
    fn record(&mut self, duration: Duration) {
        let Ok(ns) = u64::try_from(duration.as_nanos()) else {
            self.lost = true;
            return;
        };
        let bin = LATENCY_UPPER_NS.partition_point(|upper| *upper < ns);
        let next = self
            .count
            .checked_add(1)
            .zip(self.sum_ns.checked_add(ns))
            .zip(self.histogram[bin].checked_add(1));
        let Some(((count, sum), bucket)) = next else {
            self.lost = true;
            return;
        };
        self.count = count;
        self.sum_ns = sum;
        self.max_ns = self.max_ns.max(ns);
        self.histogram[bin] = bucket;
    }
}

pub(super) struct DesktopTrace {
    started: Instant,
    scope_started: Instant,
    observed: Instant,
    emitted: Instant,
    counts: Counts,
    callback_pending: bool,
    permission_pending: bool,
    presentation_allowed: bool,
    source_active: bool,
    native_previous: Option<Instant>,
    native_gap: Latency,
    receipt_delay: Latency,
    native_stamp_missing: u64,
    native_stamp_invalid: u64,
    stamp_overflow: bool,
}

impl DesktopTrace {
    pub(super) fn new(started: Instant, now: Instant) -> Self {
        Self {
            started,
            scope_started: now,
            observed: now,
            emitted: now,
            counts: Counts::default(),
            callback_pending: false,
            permission_pending: false,
            presentation_allowed: false,
            source_active: false,
            native_previous: None,
            native_gap: Latency::default(),
            receipt_delay: Latency::default(),
            native_stamp_missing: 0,
            native_stamp_invalid: 0,
            stamp_overflow: false,
        }
    }

    fn account(&mut self, now: Instant) {
        let elapsed = now.saturating_duration_since(self.observed);
        if self.callback_pending {
            self.counts.callback_wait = self.counts.callback_wait.saturating_add(elapsed);
        }
        if self.source_active {
            if self.permission_pending {
                self.counts.permission_wait = self.counts.permission_wait.saturating_add(elapsed);
            }
            if !self.presentation_allowed {
                self.counts.gate_closed = self.counts.gate_closed.saturating_add(elapsed);
            }
        }
        self.observed = now;
    }

    pub(super) fn target_created(&mut self, now: Instant) {
        self.target_retired(now);
        self.counts.generation = self.counts.generation.saturating_add(1);
    }

    pub(super) fn target_retired(&mut self, now: Instant) {
        self.account(now);
        self.native_previous = None;
        self.callback_pending = false;
        self.permission_pending = false;
        self.presentation_allowed = false;
        self.source_active = false;
    }

    pub(super) fn callback_requested(&mut self, now: Instant) {
        self.account(now);
        self.callback_pending = true;
    }

    /// Called only after the platform's current-surface identity check.
    pub(super) fn callback(&mut self, now: Instant) {
        self.account(now);
        self.counts.callbacks = self.counts.callbacks.saturating_add(1);
        self.callback_pending = false;
    }

    /// Permission/gate durations are sampled observations, not visibility signals.
    pub(super) fn observe(
        &mut self,
        now: Instant,
        permission: bool,
        presentation_allowed: bool,
        source_active: bool,
    ) {
        self.account(now);
        self.permission_pending = !permission;
        self.presentation_allowed = presentation_allowed;
        self.source_active = source_active;
    }

    pub(super) fn update(&mut self, work: Duration, failed: bool, permission: bool) {
        self.counts.updates = self.counts.updates.saturating_add(1);
        self.counts.update_failures = self
            .counts
            .update_failures
            .saturating_add(u64::from(failed));
        self.counts.update_work = self.counts.update_work.saturating_add(work);
        self.counts.update_max = self.counts.update_max.max(work);
        if !permission {
            self.counts.updates_without_permission =
                self.counts.updates_without_permission.saturating_add(1);
            self.counts.update_work_without_permission = self
                .counts
                .update_work_without_permission
                .saturating_add(work);
        }
    }

    pub(super) fn present(&mut self, outcome: Option<PresentOutcome>) {
        self.counts.attempts = self.counts.attempts.saturating_add(1);
        let count = match outcome {
            Some(PresentOutcome::Presented) => &mut self.counts.presented,
            Some(PresentOutcome::Pending) => &mut self.counts.pending,
            Some(PresentOutcome::Skipped) => &mut self.counts.skipped,
            Some(PresentOutcome::SurfaceLost) => &mut self.counts.surface_lost,
            None => &mut self.counts.present_failures,
        };
        *count = count.saturating_add(1);
    }

    pub(super) fn native_completion(&mut self, native: Option<Instant>, observed: Instant) {
        let Some(native) = native else {
            if let Some(next) = self.native_stamp_missing.checked_add(1) {
                self.native_stamp_missing = next;
            } else {
                self.stamp_overflow = true;
            }
            self.native_previous = None;
            return;
        };
        let Some(delay) = observed.checked_duration_since(native) else {
            if let Some(next) = self.native_stamp_invalid.checked_add(1) {
                self.native_stamp_invalid = next;
            } else {
                self.stamp_overflow = true;
            }
            self.native_previous = None;
            return;
        };
        self.receipt_delay.record(delay);
        if let Some(previous) = self.native_previous {
            if let Some(gap) = native.checked_duration_since(previous) {
                self.native_gap.record(gap);
            } else if let Some(next) = self.native_stamp_invalid.checked_add(1) {
                self.native_stamp_invalid = next;
            } else {
                self.stamp_overflow = true;
            }
        }
        self.native_previous = Some(native);
    }

    /// The run-end record precedes shutdown; cleanup has its own later record.
    pub(super) fn emit(&mut self, now: Instant, end: TraceEnd) {
        if matches!(end, TraceEnd::Running)
            && now.saturating_duration_since(self.emitted) < Duration::from_secs(5)
        {
            return;
        }
        self.account(now);
        self.emitted = now;
        let reason = match end {
            TraceEnd::Running => "running",
            TraceEnd::Failed => "error",
            TraceEnd::Stopped(StopReason::Deadline) => "deadline",
            TraceEnd::Stopped(StopReason::Requested) => "requested",
            TraceEnd::Stopped(StopReason::Closed) => "closed",
        };
        // A closed diagnostic sink must not bypass the existing fallible shutdown.
        let _ = writeln!(
            std::io::stderr().lock(),
            "desktop-trace scope=event_loop setup_excluded=true run_elapsed_ms={} scope_start_ms={} final={} stop_reason={} cleanup=pending surface_generation={} callback_events={} callback_pending={} callback_wait_us={} permission_pending={} sampled_permission_wait_us={} presentation_allowed={} source_active={} sampled_gate_closed_us={} update_calls={} update_failures={} update_work_us={} update_work_max_us={} update_calls_without_permission={} update_work_without_permission_us={} present_attempts={} presented={} pending={} skipped={} surface_lost={} present_failures={}",
            now.saturating_duration_since(self.started).as_millis(),
            self.scope_started
                .saturating_duration_since(self.started)
                .as_millis(),
            !matches!(end, TraceEnd::Running),
            reason,
            self.counts.generation,
            self.counts.callbacks,
            self.callback_pending,
            self.counts.callback_wait.as_micros(),
            self.permission_pending,
            self.counts.permission_wait.as_micros(),
            self.presentation_allowed,
            self.source_active,
            self.counts.gate_closed.as_micros(),
            self.counts.updates,
            self.counts.update_failures,
            self.counts.update_work.as_micros(),
            self.counts.update_max.as_micros(),
            self.counts.updates_without_permission,
            self.counts.update_work_without_permission.as_micros(),
            self.counts.attempts,
            self.counts.presented,
            self.counts.pending,
            self.counts.skipped,
            self.counts.surface_lost,
            self.counts.present_failures,
        );
        let _ = writeln!(
            std::io::stderr().lock(),
            "{{\"event\":\"desktop-latency-trace\",\"status\":\"{}\",\"final\":{},\"run_elapsed_ms\":{},\"surface_generation\":{},\"native_present_not_scanout\":true,\"histogram_upper_ns_inclusive\":{:?},\"native_gap\":{{\"count\":{},\"sum_ns\":{},\"max_ns\":{},\"histogram\":{:?}}},\"receipt_delay\":{{\"count\":{},\"sum_ns\":{},\"max_ns\":{},\"histogram\":{:?}}},\"missing_native_stamps\":{},\"invalid_native_stamps\":{},\"overflow\":{}}}",
            if self.stamp_overflow
                || self.native_gap.lost
                || self.receipt_delay.lost
                || self.native_stamp_missing != 0
                || self.native_stamp_invalid != 0
            {
                "UNKNOWN"
            } else {
                "LIFETIME_DIAGNOSTIC_ONLY"
            },
            !matches!(end, TraceEnd::Running),
            now.saturating_duration_since(self.started).as_millis(),
            self.counts.generation,
            LATENCY_UPPER_NS,
            self.native_gap.count,
            self.native_gap.sum_ns,
            self.native_gap.max_ns,
            self.native_gap.histogram,
            self.receipt_delay.count,
            self.receipt_delay.sum_ns,
            self.receipt_delay.max_ns,
            self.receipt_delay.histogram,
            self.native_stamp_missing,
            self.native_stamp_invalid,
            self.stamp_overflow || self.native_gap.lost || self.receipt_delay.lost
        );
    }

    pub(super) fn cleanup(&self, now: Instant, run_failed: bool, cleanup_failed: bool) {
        let _ = writeln!(
            std::io::stderr().lock(),
            "desktop-trace-cleanup scope=event_loop final=true run_elapsed_ms={} run_failed={} cleanup_failed={}",
            now.saturating_duration_since(self.started).as_millis(),
            run_failed,
            cleanup_failed,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagnostic_native_gaps_use_native_time_not_delayed_receipt_or_callback_time() {
        let start = Instant::now();
        let mut trace = DesktopTrace::new(start, start);
        trace.target_created(start);
        trace.native_completion(Some(start), start + Duration::from_millis(4));
        trace.native_completion(
            Some(start + Duration::from_millis(16)),
            start + Duration::from_millis(25),
        );
        assert_eq!(trace.native_gap.count, 1);
        assert_eq!(trace.native_gap.sum_ns, 16_000_000);
        assert_eq!(trace.receipt_delay.count, 2);
        assert_eq!(trace.receipt_delay.sum_ns, 13_000_000);
        assert_eq!(trace.receipt_delay.max_ns, 9_000_000);
        assert_eq!(
            trace.counts.presented, 0,
            "observer never reports presentation or permission"
        );
        trace.target_retired(start + Duration::from_millis(30));
        trace.native_completion(
            Some(start + Duration::from_secs(1)),
            start + Duration::from_secs(1),
        );
        assert_eq!(
            trace.native_gap.count, 1,
            "retirement breaks the gap sequence"
        );
        trace.native_completion(None, start + Duration::from_secs(2));
        trace.native_completion(
            Some(start + Duration::from_secs(3)),
            start + Duration::from_secs(2),
        );
        assert_eq!(trace.native_stamp_missing, 1);
        assert_eq!(trace.native_stamp_invalid, 1);
    }

    #[test]
    fn diagnostic_latency_overflow_is_explicit_without_partial_histogram_update() {
        let mut latency = Latency {
            sum_ns: u64::MAX,
            ..Latency::default()
        };
        latency.record(Duration::from_nanos(1));
        assert!(latency.lost);
        assert_eq!(latency.count, 0);
        assert_eq!(latency.histogram, [0; 12]);
    }

    #[test]
    fn callback_event_and_scheduler_permission_have_independent_wait_intervals() {
        let now = Instant::now();
        let mut trace = DesktopTrace::new(now, now);
        trace.target_created(now);
        trace.present(Some(PresentOutcome::Presented));
        trace.callback_requested(now);
        trace.observe(now, false, true, true);
        trace.callback(now + Duration::from_millis(20));
        trace.observe(now + Duration::from_millis(30), true, true, true);
        trace.observe(now + Duration::from_millis(40), true, false, true);
        trace.account(now + Duration::from_millis(60));
        assert_eq!(trace.counts.callback_wait, Duration::from_millis(20));
        assert_eq!(trace.counts.permission_wait, Duration::from_millis(30));
        assert_eq!(trace.counts.gate_closed, Duration::from_millis(20));
        assert_eq!(trace.counts.callbacks, 1);
        assert_eq!(trace.counts.presented, 1);
        assert!(!trace.callback_pending);
    }

    #[test]
    fn acquisition_outcomes_and_update_failure_do_not_manufacture_callbacks() {
        let now = Instant::now();
        let mut trace = DesktopTrace::new(now, now);
        for outcome in [
            Some(PresentOutcome::Presented),
            Some(PresentOutcome::Pending),
            Some(PresentOutcome::Skipped),
            Some(PresentOutcome::SurfaceLost),
            None,
        ] {
            trace.present(outcome);
        }
        trace.update(Duration::from_millis(2), false, false);
        trace.update(Duration::from_millis(3), true, true);
        assert_eq!(trace.counts.attempts, 5);
        assert_eq!(trace.counts.presented, 1);
        assert_eq!(trace.counts.pending, 1);
        assert_eq!(trace.counts.skipped, 1);
        assert_eq!(trace.counts.surface_lost, 1);
        assert_eq!(trace.counts.present_failures, 1);
        assert_eq!(trace.counts.callbacks, 0);
        assert_eq!(trace.counts.updates, 2);
        assert_eq!(trace.counts.update_failures, 1);
        assert_eq!(trace.counts.update_work, Duration::from_millis(5));
        assert_eq!(trace.counts.update_max, Duration::from_millis(3));
        assert_eq!(trace.counts.updates_without_permission, 1);
        assert_eq!(
            trace.counts.update_work_without_permission,
            Duration::from_millis(2)
        );
    }

    #[test]
    fn retirement_cuts_pending_intervals_without_erasing_cumulative_counts() {
        let now = Instant::now();
        let mut trace = DesktopTrace::new(now, now);
        trace.target_created(now);
        trace.callback_requested(now);
        trace.observe(now, false, false, true);
        trace.target_retired(now + Duration::from_millis(10));
        trace.account(now + Duration::from_secs(5));
        trace.target_created(now + Duration::from_secs(6));
        assert_eq!(trace.counts.generation, 2);
        assert_eq!(trace.counts.callback_wait, Duration::from_millis(10));
        assert_eq!(trace.counts.permission_wait, Duration::from_millis(10));
        assert_eq!(trace.counts.gate_closed, Duration::from_millis(10));
        assert!(!trace.callback_pending);
        assert!(!trace.source_active);
    }
}
