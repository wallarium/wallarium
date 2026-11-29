//! Opt-in cumulative measurements of the unchanged full-frame path.
#[cfg(not(target_os = "linux"))]
use std::io::Write as _;
use std::time::{Duration, Instant};

pub(crate) fn enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("WLR_WEB_TRACE").is_some_and(|value| value != "0"))
}
fn nanos(duration: Duration) -> u64 {
    duration.as_nanos().min(u128::from(u64::MAX)) as u64
}

// UI-owner-only wall aggregates. No samples, allocations or clocks when disabled.
#[derive(Clone, Copy, Debug, Default)]
struct WallTotal {
    count: u64,
    sum_ns: u64,
    max_ns: u64,
}
impl WallTotal {
    fn record(&mut self, ns: u64) {
        self.count = self.count.saturating_add(1);
        self.sum_ns = self.sum_ns.saturating_add(ns);
        self.max_ns = self.max_ns.max(ns);
    }
}
#[derive(Clone, Copy, Debug)]
pub(crate) enum UiPhase {
    Report,
    Asset,
    Pump,
    Control,
    Audio,
    Publication,
    Sleep,
}
#[derive(Debug)]
pub(crate) struct UiPhases {
    epoch: Option<Instant>,
    epoch_ns: u64,
    epoch_span_ns: u64,
    helper_offset_ns: u64,
    phases: [WallTotal; 7],
    turns: WallTotal,
    requested_sleep_ns: u64,
}
impl UiPhases {
    pub(crate) fn new(enabled: bool, helper_started: Instant) -> Self {
        let (epoch, epoch_ns, epoch_span_ns) = if enabled {
            let before = crate::audio::monotonic_nanos();
            let epoch = Instant::now();
            let after = crate::audio::monotonic_nanos();
            (Some(epoch), before, after.saturating_sub(before))
        } else {
            (None, 0, 0)
        };
        Self {
            epoch,
            // CLOCK_MONOTONIC bracket around the Instant sample; span includes
            // any scheduling delay. It is not an exact cross-process timestamp.
            epoch_ns,
            epoch_span_ns,
            helper_offset_ns: epoch.map_or(0, |now| nanos(now.duration_since(helper_started))),
            phases: [WallTotal::default(); 7],
            turns: WallTotal::default(),
            requested_sleep_ns: 0,
        }
    }
    pub(crate) fn start(&self) -> Option<Instant> {
        self.start_with(Instant::now)
    }
    fn start_with(&self, now: impl FnOnce() -> Instant) -> Option<Instant> {
        self.epoch.map(|_| now())
    }
    pub(crate) fn finish(&mut self, phase: UiPhase, cursor: &mut Option<Instant>) {
        self.finish_with(phase, cursor, Instant::now);
    }
    fn finish_with(
        &mut self,
        phase: UiPhase,
        cursor: &mut Option<Instant>,
        now: impl FnOnce() -> Instant,
    ) {
        if let Some(previous) = cursor {
            let now = now();
            self.phases[phase as usize].record(nanos(now.duration_since(*previous)));
            *previous = now;
            if matches!(phase, UiPhase::Sleep) {
                self.requested_sleep_ns = self.requested_sleep_ns.saturating_add(1_000_000);
            }
        }
    }
    pub(crate) fn turn(&mut self, start: Option<Instant>, end: Option<Instant>) {
        if let (Some(start), Some(end)) = (start, end) {
            self.turns.record(nanos(end.duration_since(start)));
        }
    }
    pub(crate) fn report(&self, now: Instant, mut emit: impl FnMut(std::fmt::Arguments<'_>)) {
        let Some(epoch) = self.epoch else {
            return;
        };
        let p = &self.phases;
        let elapsed = nanos(now.duration_since(epoch));
        emit(format_args!(
            "CEF-transfer side=UI-work epoch_ns={} epoch_span_ns={} helper_offset_ns={} elapsed_ns={} report_n={} report_ns={} report_max_ns={} asset_n={} asset_ns={} asset_max_ns={} pump_n={} pump_ns={} pump_max_ns={} control_n={} control_ns={} control_max_ns={} audio_n={} audio_ns={} audio_max_ns={} publication_n={} publication_ns={} publication_max_ns={}",
            self.epoch_ns,
            self.epoch_span_ns,
            self.helper_offset_ns,
            elapsed,
            p[0].count,
            p[0].sum_ns,
            p[0].max_ns,
            p[1].count,
            p[1].sum_ns,
            p[1].max_ns,
            p[2].count,
            p[2].sum_ns,
            p[2].max_ns,
            p[3].count,
            p[3].sum_ns,
            p[3].max_ns,
            p[4].count,
            p[4].sum_ns,
            p[4].max_ns,
            p[5].count,
            p[5].sum_ns,
            p[5].max_ns,
        ));
        emit(format_args!(
            "CEF-transfer side=UI-sleep epoch_ns={} epoch_span_ns={} helper_offset_ns={} elapsed_ns={} sleep_n={} sleep_ns={} sleep_max_ns={} requested_sleep_ns={} turn_n={} turn_ns={} turn_max_ns={}",
            self.epoch_ns,
            self.epoch_span_ns,
            self.helper_offset_ns,
            elapsed,
            p[6].count,
            p[6].sum_ns,
            p[6].max_ns,
            self.requested_sleep_ns,
            self.turns.count,
            self.turns.sum_ns,
            self.turns.max_ns,
        ));
    }
}
#[derive(Clone, Copy, Debug)]
pub(crate) enum WriterStop {
    Idle,
    Credit,
    Bytes,
    Time,
    SendBlocked,
    Interrupted,
    Progress,
}

#[derive(Debug)]
pub(crate) struct IoMetrics {
    enabled: bool,
    side: &'static str,
    reported: Instant,
    started: Instant,
    previous: Option<Instant>,
    services: u64,
    work_services: u64,
    last_work_service: u64,
    calls: u64,
    bytes: u64,
    io_ns: u64,
    gap_max_ns: u64,
    frames: u64,
    full_frames: u64,
    delta_frames: u64,
    host_summary: RawSummary,
    writer_stops: [u64; 7],
}
impl IoMetrics {
    pub(crate) fn new(side: &'static str, enabled: bool) -> Self {
        Self {
            enabled,
            side,
            reported: Instant::now(),
            started: Instant::now(),
            previous: None,
            services: 0,
            work_services: 0,
            last_work_service: 0,
            calls: 0,
            bytes: 0,
            io_ns: 0,
            gap_max_ns: 0,
            frames: 0,
            full_frames: 0,
            delta_frames: 0,
            host_summary: RawSummary::default(),
            writer_stops: [0; 7],
        }
    }
    pub(crate) fn service(&mut self) {
        if !self.enabled {
            return;
        }
        let now = Instant::now();
        if let Some(previous) = self.previous.replace(now) {
            self.gap_max_ns = self.gap_max_ns.max(nanos(now.duration_since(previous)));
        }
        self.services = self.services.saturating_add(1);
        if now.duration_since(self.reported) >= Duration::from_secs(5) {
            let line = format!(
                "CEF-transfer side={} elapsed_ns={} service_calls={} work_calls={} io_calls={} bytes={} io_ns={} service_gap_max_ns={} frames={} full_frames={} delta_frames={} stop_idle={} stop_credit={} stop_bytes={} stop_time={} stop_send_blocked={} stop_interrupted={} stop_progress={}",
                self.side,
                nanos(now.duration_since(self.started)),
                self.services,
                self.work_services,
                self.calls,
                self.bytes,
                self.io_ns,
                self.gap_max_ns,
                self.frames,
                self.full_frames,
                self.delta_frames,
                self.writer_stops[0],
                self.writer_stops[1],
                self.writer_stops[2],
                self.writer_stops[3],
                self.writer_stops[4],
                self.writer_stops[5],
                self.writer_stops[6]
            );
            if self.side == "pread" {
                // Host service must never wait for the engine's diagnostic destination.
                self.host_summary.record(&line);
            } else {
                #[cfg(target_os = "linux")]
                crate::cef::diagnostic::record(format_args!("{line}"));
                #[cfg(not(target_os = "linux"))]
                let _ = writeln!(std::io::stderr().lock(), "{line}");
            }
            self.reported = now;
        }
    }
    pub(crate) fn writer_stop(&mut self, reason: WriterStop) {
        if self.enabled {
            let count = &mut self.writer_stops[reason as usize];
            *count = count.saturating_add(1);
        }
    }
    pub(crate) fn append_host_snapshot(&self, output: &mut String) {
        self.host_summary.append("host", "pread", output);
    }
    #[cfg(test)]
    pub(crate) fn force_host_report(&mut self) {
        assert_eq!(self.side, "pread");
        self.enabled = true;
        self.reported = Instant::now() - Duration::from_secs(6);
    }
    pub(crate) fn start_io(&self) -> Option<Instant> {
        self.enabled.then(Instant::now)
    }
    pub(crate) fn io(&mut self, started: Option<Instant>, bytes: usize) {
        if let Some(started) = started {
            self.calls = self.calls.saturating_add(1);
            self.bytes = self.bytes.saturating_add(bytes as u64);
            self.io_ns = self.io_ns.saturating_add(nanos(started.elapsed()));
            if bytes != 0 && self.last_work_service != self.services {
                self.work_services = self.work_services.saturating_add(1);
                self.last_work_service = self.services;
            }
        }
    }
    pub(crate) fn frame(&mut self, full: bool) {
        if self.enabled {
            self.frames = self.frames.saturating_add(1);
            if full {
                self.full_frames = self.full_frames.saturating_add(1);
            } else {
                self.delta_frames = self.delta_frames.saturating_add(1);
            }
        }
    }
}

// Raw diagnostic summaries are untrusted observations, never protocol authority.
// Presence/counts do NOT validate fields, counter monotonicity or a measurement window.
// 4 fixed helper sides * (first + latest) * 1024B + 1024B partial, independent of session tail.
const SUMMARY_MAX: usize = 1024;
#[derive(Debug, Default)]
struct RawSummary {
    first: Option<String>,
    latest: Option<String>,
    received: u64,
}
impl RawSummary {
    fn record(&mut self, line: &str) {
        debug_assert!(line.len() <= SUMMARY_MAX);
        self.received = self.received.saturating_add(1);
        if self.first.is_none() {
            self.first = Some(line.to_owned());
        }
        self.latest = Some(line.to_owned());
    }
    fn append(&self, source: &str, side: &str, output: &mut String) {
        use std::fmt::Write as _;
        let _ = writeln!(
            output,
            "CEF-trace-snapshot source={source} side={side} received={} overwritten={} missing={} raw_only=true",
            self.received,
            self.received.saturating_sub(2),
            self.received == 0
        );
        if let Some(first) = &self.first {
            let _ = writeln!(
                output,
                "CEF-trace-first source={source} side={side}\n{first}"
            );
        }
        if self.received > 1
            && let Some(latest) = &self.latest
        {
            let _ = writeln!(
                output,
                "CEF-trace-latest source={source} side={side}\n{latest}"
            );
        }
    }
}
#[derive(Debug, Default)]
pub(crate) struct HelperSnapshots {
    partial: Vec<u8>,
    discarding: bool,
    long_lines: u64,
    invalid_utf8: u64,
    on_paint: RawSummary,
    pwrite: RawSummary,
    ui_work: RawSummary,
    ui_sleep: RawSummary,
}
impl HelperSnapshots {
    pub(crate) fn feed(&mut self, bytes: &[u8]) {
        for byte in bytes {
            if *byte == b'\n' {
                if !self.discarding {
                    match std::str::from_utf8(&self.partial) {
                        Ok(line) => {
                            if line.starts_with("CEF-transfer side=OnPaint ") {
                                self.on_paint.record(line);
                            } else if line.starts_with("CEF-transfer side=pwrite ") {
                                self.pwrite.record(line);
                            } else if line.starts_with("CEF-transfer side=UI-work ") {
                                self.ui_work.record(line);
                            } else if line.starts_with("CEF-transfer side=UI-sleep ") {
                                self.ui_sleep.record(line);
                            }
                        }
                        Err(_) => self.invalid_utf8 = self.invalid_utf8.saturating_add(1),
                    }
                }
                self.partial.clear();
                self.discarding = false;
            } else if !self.discarding {
                if self.partial.len() == SUMMARY_MAX {
                    self.partial.clear();
                    self.discarding = true;
                    self.long_lines = self.long_lines.saturating_add(1);
                } else {
                    self.partial.push(*byte);
                }
            }
        }
    }
    pub(crate) fn append(&self, output: &mut String) {
        use std::fmt::Write as _;
        let _ = writeln!(
            output,
            "CEF-trace-helper partial_bytes={} discarding={} overlong_lines={} invalid_utf8_lines={} unverified=true",
            self.partial.len(),
            self.discarding,
            self.long_lines,
            self.invalid_utf8
        );
        self.on_paint.append("helper", "OnPaint", output);
        self.pwrite.append("helper", "pwrite", output);
        self.ui_work.append("helper", "UI-work", output);
        self.ui_sleep.append("helper", "UI-sleep", output);
    }
}

/// Sum includes overlaps. Bounding box covers the union conservatively; neither
/// field claims to be the exact union area of overlapping rectangles.
pub(crate) fn damage_areas(
    rects: impl IntoIterator<Item = [i32; 4]>,
    width: u32,
    height: u32,
) -> Option<(u64, u64)> {
    let (mut sum, mut left, mut top, mut right, mut bottom) = (0u64, width, height, 0, 0);
    let mut count = 0;
    for [x, y, w, h] in rects {
        count += 1;
        if count > 256 || x < 0 || y < 0 || w <= 0 || h <= 0 {
            return None;
        }
        let x = x as u32;
        let y = y as u32;
        let end_x = x.checked_add(w as u32)?;
        let end_y = y.checked_add(h as u32)?;
        if end_x > width || end_y > height {
            return None;
        }
        sum = sum.saturating_add(u64::from(w as u32) * u64::from(h as u32));
        left = left.min(x);
        top = top.min(y);
        right = right.max(end_x);
        bottom = bottom.max(end_y);
    }
    if count == 0 {
        return None;
    }
    Some((sum, u64::from(right - left) * u64::from(bottom - top)))
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct PaintMetrics {
    pub(crate) snapshots: u64,
    pub(crate) pending_replacements: u64,
    pub(crate) forced_full: u64,
    pub(crate) rect_area_sum: u64,
    pub(crate) bbox_area: u64,
    pub(crate) canvas_area: u64,
    pub(crate) invalid_damage: u64,
    pub(crate) copy_bytes: u64,
    pub(crate) copy_ns: u64,
}
impl PaintMetrics {
    pub(crate) fn record(&mut self, area: Option<(u64, u64)>, bytes: usize, elapsed: Duration) {
        self.snapshots = self.snapshots.saturating_add(1);
        self.canvas_area = self.canvas_area.saturating_add(bytes as u64 / 4);
        match area {
            Some((sum, bbox)) => {
                self.rect_area_sum = self.rect_area_sum.saturating_add(sum);
                self.bbox_area = self.bbox_area.saturating_add(bbox);
            }
            None => self.invalid_damage = self.invalid_damage.saturating_add(1),
        }
        self.copy_bytes = self.copy_bytes.saturating_add(bytes as u64);
        self.copy_ns = self.copy_ns.saturating_add(nanos(elapsed));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn damage_reports_overlap_sum_and_conservative_bbox_separately() {
        assert_eq!(
            damage_areas([[0, 0, 2, 2], [1, 1, 2, 2]], 4, 4),
            Some((8, 9))
        );
        assert_eq!(
            damage_areas([[0, 0, 1, 1], [3, 3, 1, 1]], 4, 4),
            Some((2, 16))
        );
        assert_eq!(damage_areas([[3, 3, 1, 1]], 4, 4), Some((1, 1)));
    }
    #[test]
    fn invalid_damage_does_not_fabricate_small_area() {
        for rect in [
            [-1, 0, 1, 1],
            [0, 0, 0, 1],
            [0, 0, 5, 1],
            [i32::MAX, 0, i32::MAX, 1],
        ] {
            assert!(damage_areas([rect], 4, 4).is_none());
        }
        assert!(damage_areas([], 4, 4).is_none());
        assert!(damage_areas(std::iter::repeat_n([0, 0, 1, 1], 257), 4, 4).is_none());
        let mut stats = PaintMetrics::default();
        stats.record(None, 64, Duration::from_nanos(7));
        assert_eq!(
            (
                stats.invalid_damage,
                stats.bbox_area,
                stats.copy_bytes,
                stats.copy_ns
            ),
            (1, 0, 64, 7)
        );
    }
    #[test]
    fn ui_saturates_and_disabled_path_never_samples_clock() {
        let mut total = WallTotal {
            count: u64::MAX,
            sum_ns: u64::MAX - 1,
            max_ns: 3,
        };
        total.record(7);
        assert_eq!(
            (total.count, total.sum_ns, total.max_ns),
            (u64::MAX, u64::MAX, 7)
        );
        let mut disabled = UiPhases::new(false, Instant::now());
        assert!(
            disabled
                .start_with(|| panic!("disabled trace sampled clock"))
                .is_none()
        );
        let mut cursor = None;
        disabled.finish_with(UiPhase::Pump, &mut cursor, || {
            panic!("disabled phase sampled clock")
        });
        disabled.turn(None, None);
        assert_eq!(disabled.turns.count, 0);
        assert!(disabled.phases.iter().all(|phase| phase.count == 0));
        let mut io = IoMetrics::new("test", false);
        io.writer_stop(WriterStop::Credit);
        assert_eq!(io.writer_stops, [0; 7]);
        io.enabled = true;
        io.writer_stops[WriterStop::Credit as usize] = u64::MAX;
        io.writer_stop(WriterStop::Credit);
        io.writer_stop(WriterStop::Bytes);
        assert_eq!(io.writer_stops[WriterStop::Credit as usize], u64::MAX);
        assert_eq!(io.writer_stops[WriterStop::Bytes as usize], 1);
    }

    #[test]
    fn ui_actual_phase_accounting_is_disjoint_and_turn_is_inclusive() {
        let start = Instant::now();
        let mut phases = UiPhases::new(false, start);
        phases.epoch = Some(start);
        let mut cursor = phases.start_with(|| start);
        for (index, phase) in [
            UiPhase::Report,
            UiPhase::Asset,
            UiPhase::Pump,
            UiPhase::Control,
            UiPhase::Audio,
            UiPhase::Publication,
            UiPhase::Sleep,
        ]
        .into_iter()
        .enumerate()
        {
            phases.finish_with(phase, &mut cursor, || {
                start + Duration::from_nanos(index as u64 + 1)
            });
        }
        phases.turn(Some(start), cursor);
        assert!(
            phases
                .phases
                .iter()
                .all(|p| (p.count, p.sum_ns, p.max_ns) == (1, 1, 1))
        );
        assert_eq!((phases.turns.count, phases.turns.sum_ns), (1, 7));
        assert_eq!(phases.requested_sleep_ns, 1_000_000);
        assert_eq!(
            phases.phases.iter().map(|p| p.sum_ns).sum::<u64>(),
            phases.turns.sum_ns
        );
    }

    #[test]
    fn ui_max_width_records_survive_fragmented_bounded_host_route() {
        let now = Instant::now();
        let mut phases = UiPhases::new(false, now);
        phases.epoch = Some(now);
        phases.epoch_ns = u64::MAX;
        phases.epoch_span_ns = u64::MAX;
        phases.helper_offset_ns = u64::MAX;
        phases.requested_sleep_ns = u64::MAX;
        phases.phases.fill(WallTotal {
            count: u64::MAX,
            sum_ns: u64::MAX,
            max_ns: u64::MAX,
        });
        phases.turns = phases.phases[0];
        let mut lines = Vec::new();
        let as_of = now
            .checked_add(Duration::from_nanos(u64::MAX))
            .expect("64-bit Linux monotonic Instant supports u64 nanoseconds");
        phases.report(as_of, |line| lines.push(line.to_string()));
        assert_eq!(lines.len(), 2);
        let mut retained = HelperSnapshots::default();
        for _ in 0..3 {
            for line in &lines {
                assert!(line.len() <= SUMMARY_MAX);
                for byte in line.bytes().chain(std::iter::once(b'\n')) {
                    retained.feed(&[byte]);
                }
            }
        }
        assert_eq!(retained.ui_work.received, 3);
        assert_eq!(retained.ui_sleep.received, 3);
        assert_eq!((retained.long_lines, retained.invalid_utf8), (0, 0));
        let mut output = String::new();
        retained.append(&mut output);
        assert!(output.contains("side=UI-work received=3 overwritten=1 missing=false"));
        assert!(output.contains("side=UI-sleep received=3 overwritten=1 missing=false"));
        for line in lines {
            assert!(output.contains(&line));
        }
    }

    #[test]
    fn io_counts_work_services_not_chunks_or_idle_calls() {
        let mut stats = IoMetrics::new("test", true);
        stats.service();
        stats.io(stats.start_io(), 4);
        stats.io(stats.start_io(), 8);
        stats.service();
        stats.io(stats.start_io(), 0);
        stats.service();
        stats.io(stats.start_io(), 2);
        assert_eq!(
            (
                stats.services,
                stats.work_services,
                stats.calls,
                stats.bytes
            ),
            (3, 2, 4, 14)
        );
        let mut disabled = IoMetrics::new("test", false);
        disabled.service();
        disabled.io(disabled.start_io(), 99);
        disabled.frame(true);
        assert_eq!(
            (
                disabled.services,
                disabled.calls,
                disabled.bytes,
                disabled.frames
            ),
            (0, 0, 0, 0)
        );
    }
}
