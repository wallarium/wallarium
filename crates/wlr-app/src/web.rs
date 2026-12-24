use crate::{manager::ResourceLimit, web_gpu_frames::WebGpuFrames};
use anyhow::{Context, Result, bail};
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use wlr_audio::{MonitorCapture, SpectrumSnapshot, SpectrumState};
use wlr_content::{AlphaMode, ColorSpace, CpuFrameView, PixelFormat};
use wlr_web::{
    AudioState, CEF_FIRST_PAINT_BUDGET, CefInstance, CefLifetime, CefPoll, CefRecovery,
    CefRecoveryPoll, CefView, CefViewId, CefViewMut, CefViewport, OwnedPaint, Viewport, WebError,
};
pub(crate) use wlr_web::{CefConfig, WebAssets};

#[path = "web_page_status.rs"]
mod page_status;
#[path = "web_pages.rs"]
mod web_pages;
pub(crate) use web_pages::{ClosePageError, WebPageId};
use web_pages::{PageNumber, PageSet};

/// The open CEF view `view` of `session`; a closed view is a stopped browser.
fn cef_view(session: &CefInstance, view: CefViewId) -> Result<CefView<'_>, WebError> {
    session.view(view).ok_or(WebError::Stopped)
}

/// [`cef_view`] for actions.
fn cef_view_mut(session: &mut CefInstance, view: CefViewId) -> Result<CefViewMut<'_>, WebError> {
    session.view_mut(view).ok_or(WebError::Stopped)
}

pub fn validate_request(
    command: &str,
    time: f64,
    duration: f64,
    forever: bool,
    helper: Option<&Path>,
    runtime: Option<&Path>,
    monitor: Option<&str>,
) -> Result<()> {
    if forever && command != "background" {
        bail!("--forever is available only for background")
    }
    if command == "background" && monitor.is_none_or(|name| name.is_empty()) {
        bail!("background requires --monitor OUTPUT")
    }
    if command == "capture" {
        capture_settle(time)?;
    } else if time != 0. {
        bail!("web --time applies only to capture")
    }
    if command == "preview" && (!duration.is_finite() || !(0.1..=20.).contains(&duration)) {
        bail!("web preview duration must be finite in .1..20 seconds");
    }
    if command == "background"
        && !forever
        && (!duration.is_finite() || !(0.1..=3600.).contains(&duration))
    {
        bail!("web background duration must be finite in .1..3600 seconds")
    }
    if helper.is_none() || runtime.is_none() {
        bail!("web presentation requires explicit --web-helper PATH and --web-runtime DIR")
    }
    Ok(())
}

pub fn run_options(
    command: &str,
    size: [u32; 2],
    duration: f64,
    forever: bool,
    output: Option<String>,
    fps: u32,
) -> Result<wlr_platform::RunOptions> {
    let mode = if command == "background" {
        wlr_platform::OutputMode::Background {
            output: output.context("background requires --monitor OUTPUT")?,
        }
    } else {
        anyhow::ensure!(
            command == "preview" && !forever,
            "only background supports a continuous presentation"
        );
        wlr_platform::OutputMode::Preview {
            width: size[0],
            height: size[1],
        }
    };
    Ok(wlr_platform::RunOptions {
        mode,
        duration: if forever {
            None
        } else {
            Some(
                Duration::try_from_secs_f64(duration)
                    .context("invalid web presentation duration")?,
            )
        },
        max_fps: fps,
        fps_mode: wlr_platform::FpsMode::Cap,
        pointer_policy: wlr_platform::PointerPolicy::Passthrough,
        stop: wlr_platform::StopToken::default(),
        hold: wlr_platform::SurfaceHold::default(),
    })
}

/// Hardware WebGL when discovery finds a qualifying GPU, otherwise the software
/// renderer with the same page semantics; the choice and its reason are printed.
/// A malformed GPU setting is an error, never silently ignored.
pub fn hardware_or_software(config: wlr_web::CefConfig) -> Result<wlr_web::CefConfig> {
    let selection = wlr_web::GpuSelection::from_env()?;
    let policy = crate::gpu_policy::process()?;
    let selection = match policy.render_node() {
        Some(node) => selection.prefer_render_node(node.to_owned()),
        None => selection,
    };
    match config.clone().with_system_hardware_webgl(&selection) {
        Ok(hardware) => {
            let hardware = match policy.render_node() {
                Some(node) => hardware.with_frame_modifiers(node, policy.web_frame_modifiers())?,
                None => hardware,
            };
            if let Some(chosen) = hardware.hardware_webgl() {
                eprintln!("web hardware renderer: {chosen}");
                if !hardware.dmabuf_frames_supported() {
                    eprintln!(
                        "web: the browser and the renderer share no DMA-BUF layout; frames use shared memory"
                    );
                }
            }
            Ok(hardware)
        }
        Err(error) => {
            eprintln!("web hardware renderer unavailable, using software: {error}");
            Ok(config)
        }
    }
}

/// Longest wall-clock settle a Web capture may wait after the first authored paint.
pub const MAX_CAPTURE_SETTLE: Duration = Duration::from_secs(120);
// Leave time for a pending supervisor outcome after CEF's first-paint deadline.
const CAPTURE_FIRST_PAINT_WAIT: Duration =
    CEF_FIRST_PAINT_BUDGET.saturating_add(Duration::from_secs(3));
/// Budget to retire and relaunch a failed browser before starting a fresh capture.
const CAPTURE_RECREATION_BUDGET: Duration = Duration::from_secs(10);

/// Web capture time is wall-clock settle after the first complete authored paint,
/// not an exact page clock: the page owns its timers, so `t` is "at least t seconds
/// of live page time", and t=0 is the first authored paint itself.
pub fn capture_settle(time: f64) -> Result<Duration> {
    if !time.is_finite() || time < 0. || time > MAX_CAPTURE_SETTLE.as_secs_f64() {
        bail!(
            "web capture --time must be finite in 0..={} seconds (wall-clock settle after the first authored paint)",
            MAX_CAPTURE_SETTLE.as_secs()
        )
    }
    Ok(Duration::from_secs_f64(time))
}

/// A background, on one output or several, keeps its browser for the whole run;
/// bounded commands allow enough time for startup and the requested settle interval.
pub fn lifetime(command: &str, settle: Duration) -> CefLifetime {
    if matches!(command, "background" | "mirror-background") {
        CefLifetime::Continuous
    } else {
        CefLifetime::Bounded(CAPTURE_FIRST_PAINT_WAIT + settle)
    }
}
pub fn surface_viewport(size: wlr_platform::SurfaceSize) -> Result<CefViewport> {
    Ok(CefViewport::new(size.css_size, size.scale120)?)
}
pub fn report_scaled_viewport(size: wlr_platform::SurfaceSize, viewport: CefViewport) {
    println!(
        "web CSS {}x{} @scale120={} → CEF source {}x{}, native surface {}x{}",
        size.css_size[0],
        size.css_size[1],
        size.scale120,
        viewport.physical_size()[0],
        viewport.physical_size()[1],
        size.physical.width,
        size.physical.height
    );
}

/// The page zone without an explicit one: the host zone, or UTC with the reason
/// printed when it cannot be determined or is not installed (decision `platform/local-timezone-adapter`).
pub fn default_timezone() -> String {
    match wlr_host_env::timezone::local() {
        Ok(zone) => match wlr_web::validate_timezone(&zone.name) {
            Ok(()) => return zone.name,
            Err(error) => eprintln!(
                "web timezone: host zone from {:?} rejected ({error}); pages use UTC, \
                 set --web-timezone or web.timezone to override",
                zone.source
            ),
        },
        Err(error) => eprintln!(
            "web timezone: host zone undetermined ({error}); pages use UTC, \
             set --web-timezone or web.timezone to override"
        ),
    }
    "UTC".to_owned()
}

pub fn viewport(size: [u32; 2]) -> Result<Viewport> {
    if size.contains(&0)
        || size.iter().any(|side| *side > 8192)
        || u64::from(size[0]) * u64::from(size[1]) > 32_000_000
    {
        bail!("web output extent exceeds the shared renderer profile");
    }
    Ok(wlr_web::fit_cef_viewport(size)?)
}

pub fn report_viewport(output: [u32; 2], viewport: Viewport) {
    if output != [viewport.width(), viewport.height()] {
        println!(
            "web output {}x{} uses effective CSS viewport {}x{}; backend limits change page layout and may crop fixed-width content",
            output[0],
            output[1],
            viewport.width(),
            viewport.height()
        );
    }
}

/// Shared CLI policy: startup mute disables authored playback, never MONITOR analysis.
pub struct WebAudioPolicy<'a> {
    volume: u8,
    sink: Option<&'a str>,
    source: Option<&'a str>,
}
impl<'a> WebAudioPolicy<'a> {
    pub fn new(
        options: &'a crate::audio::AudioOptions,
        command: &str,
        effective_volume: u8,
    ) -> Self {
        Self {
            volume: effective_volume.min(options.effective_volume(command)),
            sink: options.sink.as_deref(),
            source: options.analysis_source(command),
        }
    }
    pub fn configure(&self, config: CefConfig) -> CefConfig {
        if self.volume > 0 {
            config.with_local_audio()
        } else {
            config
        }
    }
    pub fn attach(&self, playback: &mut WebPlayback) -> Result<()> {
        if self.volume > 0 {
            playback.attach_playback(wlr_audio::PlaybackOptions {
                sink: self.sink.map(str::to_owned),
                volume: f32::from(self.volume) / 100.,
                muted: false,
            });
        }
        if let Some(source) = self.source {
            playback.attach_monitor(source)?;
        }
        Ok(())
    }
}

// Opt-in cumulative evidence: presenter repeats are never provider delivery.
#[derive(Debug, Default)]
struct TimingBins {
    // Upper bounds1,2,4,8,16,25,34,50,100ms; final bin is>100ms.
    counts: [u64; 10],
    total_us: u128,
    max_us: u128,
}
impl TimingBins {
    fn observe(&mut self, duration: Duration) {
        let micros = duration.as_micros();
        let index = [1000, 2000, 4000, 8000, 16000, 25000, 34000, 50000, 100000]
            .partition_point(|upper| micros > *upper);
        self.counts[index] = self.counts[index].saturating_add(1);
        self.total_us = self.total_us.saturating_add(micros);
        self.max_us = self.max_us.max(micros);
    }
}
const WEB_SAMPLE_BYTES: usize = 65536;
const WEB_TRACE_BYTES: usize = 16384;
const WEB_WARNING_BYTES: usize = 2048;
const WEB_PACKET_TEXT_BYTES: usize = 512 * 1024;
const WEB_PACKET_JSON_BYTES: usize = 4 * 1024 * 1024;
#[derive(Debug)]
struct DiagnosticText {
    text: String,
    truncated: usize,
}
impl DiagnosticText {
    fn new(mut text: String, limit: usize) -> Self {
        let original = text.len();
        let mut end = original.min(limit);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        if original > end {
            text.shrink_to_fit();
        }
        Self {
            text,
            truncated: original - end,
        }
    }
}
/// One explicit in-memory observation, not a promise of complete metric endpoints.
#[derive(Debug)]
pub struct WebDiagnosticSample {
    elapsed: Duration,
    identity: Option<wlr_web::CefFrameIdentity>,
    provider: Option<DiagnosticText>,
    trace: Option<DiagnosticText>,
}
#[derive(Debug, Default)]
struct WebDiagnostics {
    started: Option<Instant>,
    start_requests: u64,
    start: Option<WebDiagnosticSample>,
    initial_provider: Option<WebDiagnosticSample>,
    warnings: u64,
    warning_truncated: u64,
    first_warning: Option<DiagnosticText>,
    latest_warning: Option<DiagnosticText>,
    retirement_count: u64,
    retirement_loss: u64,
    retirement_truncated: u64,
    retirement_tail_discarded: u64,
    first_cef: Option<wlr_web::CefRetirementDiagnostics>,
    latest_cef: Option<wlr_web::CefRetirementDiagnostics>,
}
impl WebDiagnostics {
    fn warning(&mut self, text: String) {
        let text = DiagnosticText::new(text, WEB_WARNING_BYTES);
        self.warnings = self.warnings.saturating_add(1);
        self.warning_truncated = self.warning_truncated.saturating_add(text.truncated as u64);
        if self.first_warning.is_none() {
            self.first_warning = Some(text);
        } else {
            self.latest_warning = Some(text);
        }
    }
    fn collect_retired(&mut self, recovery: &mut CefRecovery) {
        self.retirement_loss = self
            .retirement_loss
            .saturating_add(recovery.take_retired_diagnostic_loss());
        while let Some(record) = recovery.take_retired_diagnostics() {
            self.retirement_count = self.retirement_count.saturating_add(1);
            self.retirement_truncated = self
                .retirement_truncated
                .saturating_add(record.truncated_bytes() as u64);
            self.retirement_tail_discarded = self
                .retirement_tail_discarded
                .saturating_add(record.tail_discarded_bytes());
            if self.first_cef.is_none() {
                self.first_cef = Some(record);
            } else {
                if self.latest_cef.is_some() {
                    self.retirement_loss = self.retirement_loss.saturating_add(1);
                }
                self.latest_cef = Some(record);
            }
        }
    }
}
/// Immutable bounded completion data. App must additionally gate export on full
/// presenter/native retirement, bind external source/ELFs/PID/starttime, and write
/// only after the presentation run returns. This packet itself performs no I/O.
#[derive(Debug)]
pub struct WebRetiredPacket {
    data: WebDiagnostics,
    final_sample: WebDiagnosticSample,
    first_trace: Option<DiagnosticText>,
    latest_trace: Option<DiagnosticText>,
    trace_samples: u64,
    trace_truncated: u64,
}
fn identity_json(identity: wlr_web::CefFrameIdentity) -> serde_json::Value {
    serde_json::json!({"instance":identity.instance().get(), "epoch":identity.transport_epoch(),
        "viewport_generation":identity.viewport_generation(), "document_revision":identity.document_revision().get(),
        "property_revision":identity.property_revision().get()})
}
fn diagnostic_json(text: DiagnosticText) -> serde_json::Value {
    let mut value =
        serde_json::json!({"retained_bytes":text.text.len(),"truncated_bytes":text.truncated});
    value["text"] = serde_json::Value::String(text.text);
    value
}
impl WebDiagnosticSample {
    fn text_bytes(&self) -> usize {
        self.provider.as_ref().map_or(0, |t| t.text.len())
            + self.trace.as_ref().map_or(0, |t| t.text.len())
    }
    fn into_json(self) -> serde_json::Value {
        let mut value = serde_json::json!({"elapsed_ns":self.elapsed.as_nanos().min(u128::from(u64::MAX)) as u64});
        value["observed_document_identity"] =
            self.identity.map_or(serde_json::Value::Null, identity_json);
        value["provider"] = self
            .provider
            .map_or(serde_json::Value::Null, diagnostic_json);
        value["trace"] = self.trace.map_or(serde_json::Value::Null, diagnostic_json);
        value
    }
}

impl WebRetiredPacket {
    /// Structured data only. Escaping is bounded by6x retained text plus fixed
    /// metadata: <=512KiB raw / <=4MiB JSON. Missing/partial samples stay UNKNOWN.
    pub fn into_json(self) -> serde_json::Value {
        let cef_bytes = |record: &wlr_web::CefRetirementDiagnostics| {
            record.diagnostics().len()
                + record.stop_error().map_or(0, str::len)
                + record.drain_error().map_or(0, str::len)
        };
        let text_bytes = self
            .data
            .start
            .as_ref()
            .map_or(0, WebDiagnosticSample::text_bytes)
            + self
                .data
                .initial_provider
                .as_ref()
                .map_or(0, WebDiagnosticSample::text_bytes)
            + self.final_sample.text_bytes()
            + self.first_trace.as_ref().map_or(0, |t| t.text.len())
            + self.latest_trace.as_ref().map_or(0, |t| t.text.len())
            + self.data.first_warning.as_ref().map_or(0, |t| t.text.len())
            + self
                .data
                .latest_warning
                .as_ref()
                .map_or(0, |t| t.text.len())
            + self.data.first_cef.as_ref().map_or(0, cef_bytes)
            + self.data.latest_cef.as_ref().map_or(0, cef_bytes);
        if text_bytes > WEB_PACKET_TEXT_BYTES {
            return serde_json::json!({"schema":1,"status":"UNKNOWN_PACKET_BOUND","retained_text_bytes":text_bytes});
        }
        let mut value = serde_json::json!({"schema":1,"status":"WEB_RETIRED_UNVERIFIED_DIAGNOSTICS","web_stop_succeeded":true,
            "binding_required":"external source/ELF/runtime/PID/starttime receipt; no UI-loop hashes",
            "measurement":"UNKNOWN unless independent complete start/end fields/elapsed/loss are validated",
            "retained_text_bytes":text_bytes,"raw_text_cap":WEB_PACKET_TEXT_BYTES,"export_json_cap":WEB_PACKET_JSON_BYTES,
            "start_requests":self.data.start_requests,"trace_samples":self.trace_samples,
            "trace_overwritten":self.trace_samples.saturating_sub(2),"trace_truncated_bytes":self.trace_truncated,
            "warning_count":self.data.warnings,"warning_truncated_bytes":self.data.warning_truncated,"warnings_overwritten":self.data.warnings.saturating_sub(2),
            "cef_retirement_records_received":self.data.retirement_count,"cef_truncated_bytes":self.data.retirement_truncated,
            "cef_tail_discarded_bytes":self.data.retirement_tail_discarded,"cef_retirement_loss":self.data.retirement_loss});
        value["start"] = self
            .data
            .start
            .map_or(serde_json::Value::Null, WebDiagnosticSample::into_json);
        value["initial_provider_automatic_not_start"] = self
            .data
            .initial_provider
            .map_or(serde_json::Value::Null, WebDiagnosticSample::into_json);
        value["final"] = self.final_sample.into_json();
        value["first_trace"] = self
            .first_trace
            .map_or(serde_json::Value::Null, diagnostic_json);
        value["latest_trace"] = self
            .latest_trace
            .map_or(serde_json::Value::Null, diagnostic_json);
        value["first_warning"] = self
            .data
            .first_warning
            .map_or(serde_json::Value::Null, diagnostic_json);
        value["latest_warning"] = self
            .data
            .latest_warning
            .map_or(serde_json::Value::Null, diagnostic_json);
        value["first_cef"] = self.data.first_cef.map_or(
            serde_json::Value::Null,
            wlr_web::CefRetirementDiagnostics::into_json,
        );
        value["latest_cef"] = self.data.latest_cef.map_or(
            serde_json::Value::Null,
            wlr_web::CefRetirementDiagnostics::into_json,
        );
        value
    }
}

struct WebTrace {
    first: Option<DiagnosticText>,
    latest: Option<DiagnosticText>,
    samples: u64,
    truncated: u64,
    started: Instant,
    emitted: Instant,
    dispatch: Option<Instant>,
    paint: Option<Instant>,
    identity: Option<(u64, u64, u64)>,
    paints: u64,
    skipped_sequences: u64,
    replacements: u64,
    uploads: u64,
    /// Source pixel bytes written to the GPU texture, and uploads of the whole paint.
    upload_bytes: u64,
    full_uploads: u64,
    latest_gap: Duration,
    max_paint_gap: Duration,
    max_dispatch_gap: Duration,
    updates: u64,
    work_total: Duration,
    work_max: Duration,
    epoch: u64,
    recoveries: u64,
    retries: u64,
    resizes: u64,
    finalized: bool,
    provider_reported: bool,
    source: Option<(u64, u64, Duration)>,
    uploaded: Option<(u64, u64, Duration, Instant)>,
    arrival_gaps: TimingBins,
    source_gaps: TimingBins,
    upload_gaps: TimingBins,
    upload_source_gaps: TimingBins,
    staged_age: TimingBins,
    upload_work: TimingBins,
}
impl WebTrace {
    fn new(now: Instant) -> Self {
        Self {
            first: None,
            latest: None,
            samples: 0,
            truncated: 0,
            started: now,
            emitted: now,
            dispatch: None,
            paint: None,
            identity: None,
            paints: 0,
            skipped_sequences: 0,
            replacements: 0,
            uploads: 0,
            upload_bytes: 0,
            full_uploads: 0,
            latest_gap: Duration::ZERO,
            max_paint_gap: Duration::ZERO,
            max_dispatch_gap: Duration::ZERO,
            updates: 0,
            work_total: Duration::ZERO,
            work_max: Duration::ZERO,
            epoch: 0,
            recoveries: 0,
            retries: 0,
            resizes: 0,
            finalized: false,
            provider_reported: false,
            source: None,
            uploaded: None,
            arrival_gaps: TimingBins::default(),
            source_gaps: TimingBins::default(),
            upload_gaps: TimingBins::default(),
            upload_source_gaps: TimingBins::default(),
            staged_age: TimingBins::default(),
            upload_work: TimingBins::default(),
        }
    }
    fn accepted(&mut self, frame: &OwnedPaint, unread: bool, now: Instant) {
        let identity = (self.epoch, frame.generation, frame.sequence);
        if self.identity == Some(identity) {
            return;
        }
        if let Some((epoch, generation, sequence)) = self.identity
            && (epoch, generation) == (self.epoch, frame.generation)
        {
            self.skipped_sequences = self
                .skipped_sequences
                .saturating_add(frame.sequence.saturating_sub(sequence).saturating_sub(1));
        }
        self.identity = Some(identity);
        self.paints = self.paints.saturating_add(1);
        self.replacements = self.replacements.saturating_add(u64::from(unread));
        if let Some((epoch, generation, pts)) = self.source
            && (epoch, generation) == (self.epoch, frame.generation)
            && let Some(gap) = frame.timestamp.checked_sub(pts)
        {
            self.source_gaps.observe(gap);
        }
        self.source = Some((self.epoch, frame.generation, frame.timestamp));
        if let Some(previous) = self.paint {
            self.latest_gap = now.duration_since(previous);
            self.arrival_gaps.observe(self.latest_gap);
            self.max_paint_gap = self.max_paint_gap.max(self.latest_gap);
        }
        self.paint = Some(now);
    }
    fn uploaded(&mut self, frame: &OwnedPaint, bytes: u64, work: Duration, now: Instant) {
        self.uploads = self.uploads.saturating_add(1);
        self.upload_bytes = self.upload_bytes.saturating_add(bytes);
        if bytes == frame.width as u64 * frame.height as u64 * 4 {
            self.full_uploads = self.full_uploads.saturating_add(1);
        }
        self.upload_work.observe(work);
        if let Some((epoch, generation, pts, previous)) = self.uploaded {
            self.upload_gaps.observe(now.duration_since(previous));
            if (epoch, generation) == (self.epoch, frame.generation)
                && let Some(gap) = frame.timestamp.checked_sub(pts)
            {
                self.upload_source_gaps.observe(gap);
            }
        }
        if self.identity == Some((self.epoch, frame.generation, frame.sequence))
            && let Some(accepted) = self.paint
        {
            self.staged_age.observe(now.duration_since(accepted));
        }
        self.uploaded = Some((self.epoch, frame.generation, frame.timestamp, now));
    }
    fn emit(&mut self, viewport: CefViewport, generation: Option<u64>, final_snapshot: bool) {
        let now = Instant::now();
        if self.finalized
            || (!final_snapshot && now.duration_since(self.emitted) < Duration::from_secs(5))
        {
            return;
        }
        self.emitted = now;
        self.finalized = final_snapshot;
        let text = DiagnosticText::new(
            self.render(viewport, generation, final_snapshot, now),
            WEB_TRACE_BYTES,
        );
        self.samples = self.samples.saturating_add(1);
        self.truncated = self.truncated.saturating_add(text.truncated as u64);
        if self.first.is_none() {
            self.first = Some(text);
        } else {
            self.latest = Some(text);
        }
    }
    fn render(
        &self,
        viewport: CefViewport,
        generation: Option<u64>,
        final_snapshot: bool,
        now: Instant,
    ) -> String {
        let summary = format!(
            "web-trace final={} elapsed_ms={} paints={} last_paint_identity={:?} skipped_sequences={} staged_replacements={} uploads={} upload_bytes={} full_uploads={} latest_paint_gap_ms={} max_paint_gap_ms={} paint_age_ms={:?} max_dispatch_gap_ms={} update_count={} update_work_total_us={} update_work_max_us={} css={:?} scale120={} physical={:?} epoch={} viewport_generation={} recoveries={} retries={} resizes={}",
            final_snapshot,
            now.duration_since(self.started).as_millis(),
            self.paints,
            self.identity,
            self.skipped_sequences,
            self.replacements,
            self.uploads,
            self.upload_bytes,
            self.full_uploads,
            self.latest_gap.as_millis(),
            self.max_paint_gap.as_millis(),
            self.paint.map(|at| now.duration_since(at).as_millis()),
            self.max_dispatch_gap.as_millis(),
            self.updates,
            self.work_total.as_micros(),
            self.work_max.as_micros(),
            viewport.css_size(),
            viewport.scale120(),
            viewport.physical_size(),
            self.epoch,
            // No view while the browser recovers.
            generation.map_or_else(|| "none".to_owned(), |generation| generation.to_string()),
            self.recoveries,
            self.retries,
            self.resizes
        );
        let timing = format!(
            "web-timing elapsed_ms={} upper_ms=[1,2,4,8,16,25,34,50,100] last_bin=gt100_short_gap_excluded_possible_authored_quiet arrival={:?} source_pts={:?} upload={:?} upload_source_pts={:?} accepted_to_upload={:?} upload_work={:?}",
            now.duration_since(self.started).as_millis(),
            self.arrival_gaps,
            self.source_gaps,
            self.upload_gaps,
            self.upload_source_gaps,
            self.staged_age,
            self.upload_work
        );
        format!("{summary}\n{timing}")
    }
}

/// How often the browser paints at most: as often as the fastest output shows a
/// frame, so none is painted for nobody (decision `web/paint-rate-follows-outputs`).
#[derive(Default)]
struct PaintRate {
    wanted: Option<u32>,
    /// What the running browser was told; a relaunched one starts untold.
    sent: Option<u32>,
}
impl PaintRate {
    /// The whole rate nearest to one frame every `interval`, within the rates a
    /// browser accepts.
    fn of(interval: Duration) -> u32 {
        let range = wlr_control::protocol::FPS_RANGE;
        let nearest = (Duration::from_secs(1).as_nanos() + interval.as_nanos() / 2)
            .checked_div(interval.as_nanos())
            .and_then(|rate| u32::try_from(rate).ok())
            .unwrap_or(u32::MAX);
        nearest.clamp(*range.start(), *range.end())
    }
    /// The rate the browser still has to be told.
    fn unsent(&self) -> Option<u32> {
        self.wanted.filter(|rate| self.sent != Some(*rate))
    }
}

/// The desired activity of the whole instance, separate from applied CEF ACKs;
/// each page records the request it submitted ([`WebPage::activity`]).
#[derive(Default)]
struct DesktopActivity {
    paused: bool,
    engaged: bool,
}
impl DesktopActivity {
    fn set(&mut self, paused: bool) {
        self.paused = paused;
        self.engaged = true;
    }
    /// The request a page that last submitted `sent` still owes its view.
    fn request(
        &self,
        sent: Option<(u64, bool)>,
        generation: u64,
    ) -> Option<wlr_web::CefBrowserActivity> {
        (self.engaged && sent != Some((generation, self.paused))).then_some(if self.paused {
            wlr_web::CefBrowserActivity::Paused
        } else {
            wlr_web::CefBrowserActivity::Active
        })
    }
    /// Whether a page that submitted `sent` may present at `generation`.
    fn active(
        &self,
        sent: Option<(u64, bool)>,
        generation: u64,
        status: wlr_web::CefBrowserActivityStatus,
    ) -> bool {
        !self.engaged
            || (!self.paused
                && sent == Some((generation, false))
                && status == wlr_web::CefBrowserActivityStatus::Active)
    }
}

/// The state of a page's view on the current instance: made fresh for each
/// view, so a recreated view starts with no paint, damage base, pointer or
/// activity of the one before.
struct WebPage {
    view: CefViewId,
    generation: u64,
    staged: Option<OwnedPaint>,
    /// Source identity and sequence of the paint held by the renderer texture, set
    /// only by a successful upload and taken by the next upload decision.
    uploaded: Option<(wlr_web::CefFrameIdentity, u64)>,
    pointer: crate::pointer_input::Interaction,
    pointer_target: Option<wlr_web::CefPointerTarget>,
    /// The browser activity last requested from the view: generation and pause.
    activity: Option<(u64, bool)>,
}

impl WebPage {
    fn new(view: CefViewId, generation: u64) -> Self {
        Self {
            view,
            generation,
            staged: None,
            uploaded: None,
            pointer: crate::pointer_input::Interaction::default(),
            pointer_target: None,
            activity: None,
        }
    }
}

/// When the browser recreated inside this process may start again: the one
/// restart policy of manager outputs and groups (decision
/// `groups/unified-restart-backoff-policy`). A crash and a failed relaunch are
/// both failures; even the first recreation waits; once the limit is exhausted
/// the error is fatal and the manager decides.
#[derive(Debug, Default)]
struct CefRestarts {
    budget: crate::restart_policy::RestartBudget,
    due: Option<Instant>,
}

impl CefRestarts {
    /// Records a browser failure at `now` and schedules the next start.
    fn failed(&mut self, now: Instant) -> Result<()> {
        let Some(delay) = self.budget.fail(now) else {
            bail!(
                "web browser restart limit exhausted: {} failures in a row (limit {}), {} within an hour (limit {})",
                self.budget.failures,
                crate::restart_policy::MAX_FAILURES,
                self.budget.recent.len(),
                crate::restart_policy::MAX_WINDOW_FAILURES
            );
        };
        self.due = Some(now + delay);
        Ok(())
    }
    /// A failure is recorded and its start has not been taken yet.
    fn scheduled(&self) -> bool {
        self.due.is_some()
    }
    /// True once the scheduled start is due; the start is then taken.
    fn take_due(&mut self, now: Instant) -> bool {
        if self.due.is_some_and(|at| now < at) {
            return false;
        }
        self.due = None;
        true
    }
    /// A browser running for the stable run resets the failures in a row.
    fn running(&mut self, running: bool, now: Instant) {
        self.budget.observe_running(running, now);
    }
}

/// Whether a hardware Web session starts on the DMA-BUF frame path
/// (decision `web/cef-dmabuf-frame-path`); the CPU path is its fallback.
const ACCELERATED_FRAMES_BY_DEFAULT: bool = true;

/// Remembers a CPU fallback across presenter lifetimes in the same worker.
#[derive(Debug)]
pub(crate) struct WebFramePath {
    cpu_only: Arc<AtomicBool>,
}

impl Default for WebFramePath {
    fn default() -> Self {
        Self::starting(ACCELERATED_FRAMES_BY_DEFAULT)
    }
}

impl WebFramePath {
    fn starting(accelerated: bool) -> Self {
        Self {
            cpu_only: Arc::new(AtomicBool::new(!accelerated)),
        }
    }
}

struct AcceleratedWebFrames {
    slots: Arc<WebGpuFrames>,
    cpu_only: Arc<AtomicBool>,
}

pub struct WebPlayback {
    desktop: DesktopActivity,
    paint_rate: PaintRate,
    diagnostics: Box<WebDiagnostics>,
    retired_packet: Option<Box<WebRetiredPacket>>,
    diagnostics_finalized: bool,
    pages: PageSet,
    trace: Option<WebTrace>,
    session: Option<CefInstance>,
    gpu_frames: Option<AcceleratedWebFrames>,
    capture_waits_for_ready: bool,
    recovery: Option<CefRecovery>,
    recovery_requested: bool,
    restarts: CefRestarts,
    cleanup_failure: Option<String>,
    spectrum: SpectrumForwarding,
    monitor: Option<MonitorCapture>,
    monitor_health: crate::audio::MonitorHealth,
    /// Sends the analysis state of `monitor` to the manager (decision `audio/analysis-enabled-by-default`).
    analysis: crate::audio::AnalysisReporter,
    page_report: page_status::PageReport,
    pcm: Option<crate::web_pcm::WebPcmPlayback>,
    group: Option<crate::audio::GroupClient>,
    management: Option<ManagedPlayback>,
}

struct ManagedPlayback {
    control: crate::manager::WorkerControl,
    media: WebMedia,
}

/// Samples manager media on the managed Web update path. The renderer compares
/// complete snapshots, so replacing an unsent update cannot lose a part change.
#[derive(Default)]
pub(crate) struct WebMedia {
    seen: u64,
    delivery: crate::media::Delivery,
    cover: Option<u64>,
    snapshot: wlr_web::CefMediaSnapshot,
}

impl WebMedia {
    pub(crate) fn sample(
        &mut self,
        control: &crate::manager::WorkerControl,
        now: std::time::Instant,
    ) -> Option<wlr_web::CefMediaSnapshot> {
        use crate::media::{Event, Playback};
        use wlr_web::{CefMediaPlayback, CefMediaProperties, CefMediaThumbnail};

        let received = control.web_media_since(self.seen);
        let changed = received.is_some();
        if let Some(received) = received {
            self.seen = received.update.revision;
            let state = &received.update.snapshot;
            self.snapshot.enabled = true;
            self.snapshot.playback = match state.playback {
                Playback::Stopped => CefMediaPlayback::Stopped,
                Playback::Playing => CefMediaPlayback::Playing,
                Playback::Paused => CefMediaPlayback::Paused,
            };
            let p = &state.properties;
            self.snapshot.properties = CefMediaProperties {
                title: p.title.clone(),
                artist: p.artist.clone(),
                sub_title: p.sub_title.clone(),
                album_title: p.album_title.clone(),
                album_artist: p.album_artist.clone(),
                genres: p.genres.clone(),
                content_type: p.content_type.clone(),
            };
            let cover = received.thumbnail.as_ref().zip(received.update.thumbnail);
            let id = cover.map(|(image, _)| image.id);
            if self.cover != id {
                self.cover = id;
                self.snapshot.thumbnail = cover
                    .map_or_else(CefMediaThumbnail::default, |(image, palette)| {
                        CefMediaThumbnail::from_png(&image.png, palette.colors)
                    });
            }
            if state.timeline.is_none() {
                self.snapshot.position = 0.0;
                self.snapshot.duration = 0.0;
            }
            self.delivery.receive(received);
        }
        // Delivery extrapolates from the worker's anchor at each send sample,
        // including one-second playback ticks and immediate seek/state changes.
        let pending = self.delivery.pending(now);
        let timeline = pending.events().iter().find_map(|event| match event {
            Event::Timeline { position, duration } => Some((*position, *duration)),
            _ => None,
        });
        let timeline_changed = timeline.is_some_and(|(position, duration)| {
            (position, duration) != (self.snapshot.position, self.snapshot.duration)
        });
        if let Some((position, duration)) = timeline {
            self.snapshot.position = position;
            self.snapshot.duration = duration;
        }
        pending.commit();
        (changed || timeline_changed).then(|| self.snapshot.clone())
    }
}

#[derive(Clone, Copy)]
enum PaintAdmission {
    Ordinary,
    Managed {
        submitted: Option<wlr_web::CefActivationReceipt>,
    },
}

/// What becomes of a fresh paint: staged for upload, or back to its view.
enum PaintDisposition {
    Stage,
    Return,
}

#[derive(Clone, Copy)]
enum RelaunchPolicy {
    SingleAttempt,
    RetryWithBackoff,
}

fn retain_activation_paint<I: PartialEq, R: PartialEq>(
    staged: Option<(I, u64, R)>,
    current: Option<(I, u64, R)>,
    submitted: Option<R>,
) -> bool {
    match (staged, current) {
        (Some((identity, sequence, receipt)), Some((expected, expected_sequence, current))) => {
            identity == expected
                && sequence == expected_sequence
                && receipt == current
                && submitted != Some(receipt)
        }
        _ => false,
    }
}

impl WebPlayback {
    /// Launches the browser with one page, returned with the playback.
    #[cfg(test)]
    pub fn launch(
        config: &CefConfig,
        assets: WebAssets,
        viewport: Viewport,
    ) -> Result<(Self, WebPageId)> {
        let viewport = CefViewport::new([viewport.width(), viewport.height()], 120)?;
        let session = CefInstance::launch_project_scaled(config, assets, viewport)?;
        Self::from_session(session, viewport, None)
    }
    /// Launches the browser of a presented playback with one page at
    /// `viewport`, returned with the playback.
    pub(crate) fn launch_presented(
        config: &CefConfig,
        frame_path: &WebFramePath,
        assets: WebAssets,
        viewport: CefViewport,
    ) -> Result<(Self, WebPageId)> {
        Self::launch_presented_with(
            frame_path,
            config.dmabuf_frames_supported(),
            viewport,
            |slots| match slots {
                Some(slots) => CefInstance::launch_project_scaled(
                    &config.clone().with_gpu_frames(slots),
                    assets,
                    viewport,
                ),
                None => CefInstance::launch_project_scaled(config, assets, viewport),
            },
        )
    }

    fn launch_presented_with(
        frame_path: &WebFramePath,
        dmabuf_frames: bool,
        viewport: CefViewport,
        launch: impl FnOnce(Option<Arc<WebGpuFrames>>) -> Result<CefInstance, wlr_web::WebError>,
    ) -> Result<(Self, WebPageId)> {
        let gpu_frames =
            (dmabuf_frames && !frame_path.cpu_only.load(Ordering::Relaxed)).then(|| {
                AcceleratedWebFrames {
                    slots: Arc::new(WebGpuFrames::default()),
                    cpu_only: Arc::clone(&frame_path.cpu_only),
                }
            });
        let session = launch(gpu_frames.as_ref().map(|frames| Arc::clone(&frames.slots)))?;
        Self::from_session(session, viewport, gpu_frames)
    }

    fn from_session(
        session: CefInstance,
        viewport: CefViewport,
        gpu_frames: Option<AcceleratedWebFrames>,
    ) -> Result<(Self, WebPageId)> {
        // The instance launched with one view: the first page.
        let generation = cef_view(&session, CefViewId::FIRST)?.generation();
        let (pages, first) =
            PageSet::launched(viewport, WebPage::new(CefViewId::FIRST, generation));
        let capture_waits_for_ready = gpu_frames.is_some();
        let mut playback = Self {
            desktop: DesktopActivity::default(),
            paint_rate: PaintRate::default(),
            diagnostics: Box::new(WebDiagnostics {
                started: Some(Instant::now()),
                ..WebDiagnostics::default()
            }),
            retired_packet: None,
            diagnostics_finalized: false,
            pages,
            trace: std::env::var_os("WLR_WEB_TRACE")
                .filter(|value| value != "0")
                .map(|_| WebTrace::new(Instant::now())),
            session: Some(session),
            gpu_frames,
            capture_waits_for_ready,
            recovery: None,
            recovery_requested: false,
            restarts: CefRestarts::default(),
            cleanup_failure: None,
            spectrum: SpectrumForwarding::default(),
            monitor: None,
            monitor_health: crate::audio::MonitorHealth::default(),
            analysis: crate::audio::AnalysisReporter::new(None),
            page_report: page_status::PageReport::default(),
            pcm: None,
            management: None,
            group: None,
        };
        playback.sync_gpu_frame_path();
        Ok((playback, first))
    }

    pub(crate) fn bind_gpu(&self, gpu: &Arc<wlr_render::Gpu>) {
        if let Some(frames) = &self.gpu_frames {
            frames.slots.bind(gpu);
        }
    }
}

impl WebPlayback {
    /// The pages open now, in number order.
    #[cfg(test)]
    pub(crate) fn page_ids(&self) -> impl Iterator<Item = &WebPageId> {
        self.pages.iter().map(web_pages::Page::id)
    }

    /// Opens another page at `viewport` on a view of its own and returns its
    /// number. While the browser recovers, the page waits for the recreated
    /// instance; a browser that stopped meanwhile goes into recovery and the
    /// page opens on the recreated one.
    ///
    /// Raising the browser scope's limits for the view writes them through
    /// `systemctl` on the systemd path: the call can take up to its bound
    /// (2.5 s), like stopping the scope. A page opens when an output needs a
    /// new viewport, not per frame, so that wait is accepted on the caller's
    /// thread.
    ///
    /// # Errors
    /// No page opens: a failed cleanup, a stopped playback, `Limit` (every
    /// view place taken, a viewport beyond the paint budget), a failed write
    /// of the scope's limits, or a stopped browser that cannot recover.
    pub(crate) fn open_page(&mut self, viewport: CefViewport) -> Result<WebPageId> {
        if let Some(failure) = &self.cleanup_failure {
            bail!("CEF cleanup: {failure}");
        }
        if self.recovery_requested {
            return Ok(self.pages.open(viewport));
        }
        let session = self.session.as_mut().context("web playback is stopped")?;
        match session.create_view(viewport) {
            Ok(view) => {
                let generation = session
                    .view(view)
                    .expect("a view just created is open")
                    .generation();
                let page = self.pages.open(viewport);
                self.pages
                    .bound(page.number(), WebPage::new(view, generation))?;
                Ok(page)
            }
            Err(error) if can_recover_session(Some(session)) => {
                self.request_recovery(error)?;
                Ok(self.pages.open(viewport))
            }
            Err(error) => {
                self.record_resource_exhaustion(&error);
                Err(anyhow::Error::new(error)
                    .context(format!("opening a web page at {viewport:?}")))
            }
        }
    }

    /// Closes `page`: returns its staged paint, cancels its pointer and closes
    /// its view; the browser frees the view's GPU slots once the view is gone,
    /// and a heard view hands the sound on (decision
    /// `web/sound-moves-between-views`). While the browser recovers, the page
    /// is only no longer brought back.
    ///
    /// # Errors
    /// The page stays open and comes back in the error: the last page (it
    /// closes with the playback), a paint of the page the caller still holds,
    /// a failed cleanup, or a failure of a browser that cannot recover.
    pub(crate) fn close_page(&mut self, page: WebPageId) -> Result<(), ClosePageError> {
        let closed = self
            .pages
            .may_close(&page)
            .and_then(|()| self.close_view(page.number()));
        match closed {
            Ok(()) => self.pages.close(page),
            Err(error) => Err(ClosePageError { page, error }),
        }
    }

    /// The browser side of [`Self::close_page`].
    fn close_view(&mut self, page: PageNumber) -> Result<()> {
        if let Some(failure) = &self.cleanup_failure {
            bail!("CEF cleanup: {failure}");
        }
        self.discard_staged(page)?;
        self.cancel_pointer(page)?;
        // A recovering browser recreates only the pages still open.
        if self.recovery_requested {
            return Ok(());
        }
        let view = self.pages.get(page)?.bound_view()?.view;
        let session = self.session.as_mut().context("live CEF session")?;
        match session.close_view(view) {
            Ok(()) => Ok(()),
            Err(WebError::Limit(reason)) => bail!("closing its view: {reason}"),
            Err(error) => self.request_recovery(error),
        }
    }
}

impl WebPlayback {
    /// The texture of a GPU slot of `page`'s view; `None` for a slot of
    /// another view or a page without a view.
    pub(crate) fn gpu_slot_texture(
        &self,
        page: &WebPageId,
        slot: wlr_web::GpuSlot,
    ) -> Option<(wgpu::Texture, [u32; 2])> {
        if self.pages.get(page.number()).ok()?.view.as_ref()?.view != slot.view {
            return None;
        }
        self.gpu_frames.as_ref()?.slots.slot_texture(slot)
    }

    fn sync_gpu_frame_path(&mut self) {
        let (Some(session), Some(frames)) = (&self.session, &self.gpu_frames) else {
            return;
        };
        if session.cpu_frames_on_next_launch() {
            frames.cpu_only.store(true, Ordering::Relaxed);
        }
        if !session.gpu_frames_active()
            && let Some(frames) = self.gpu_frames.take()
        {
            for view in self.pages.iter_mut().filter_map(|page| page.view.as_mut()) {
                if view
                    .staged
                    .as_ref()
                    .is_some_and(|paint| paint.gpu_slot().is_some())
                {
                    view.staged = None;
                }
            }
            frames.slots.retire();
        }
    }

    /// Pointer input of `page`'s surface. App has already validated the
    /// captured native surface identity and ordinal.
    pub(crate) fn surface_pointer(
        &mut self,
        page: &WebPageId,
        event: wlr_platform::SurfacePointerEvent,
    ) -> Result<()> {
        use crate::pointer_input::{Command, Dispatch};
        let number = page.number();
        let entry = self.pages.get_mut(number)?;
        let viewport = entry.viewport;
        // A page without a view waits for the recreated browser: its pointer
        // starts afresh there.
        let Some(entry) = entry.view.as_mut() else {
            return Ok(());
        };
        if self.recovery_requested || self.cleanup_failure.is_some() {
            entry.pointer.unavailable(event.left_pressed);
            return Ok(());
        }
        if event.geometry.size.css_size != viewport.css_size()
            || event.geometry.size.scale120 != viewport.scale120()
        {
            entry.pointer.unavailable(event.left_pressed);
            return self.cancel_pointer(number);
        }
        let view = entry.view;
        let target = self
            .session
            .as_ref()
            .and_then(|session| cef_view(session, view).ok()?.pointer_target());
        if entry.pointer_target != target {
            entry.pointer.invalidate();
            if entry.pointer_target.is_some()
                && let Some(session) = &mut self.session
                && let Err(error) =
                    cef_view_mut(session, view).and_then(|mut view| view.cancel_pointer())
            {
                entry.pointer_target = None;
                return self.request_recovery(error);
            }
            entry.pointer_target = target;
        }
        let (Some(target), Some(session)) = (target, self.session.as_mut()) else {
            entry.pointer.unavailable(event.left_pressed);
            return Ok(());
        };
        let intent =
            entry
                .pointer
                .receive(event.kind, event.left_pressed, event.geometry.size.css_size);
        let result =
            crate::pointer_input::deliver(&mut entry.pointer, intent, |command| match command {
                Command::Cancel => cef_view_mut(session, view)
                    .and_then(|mut view| view.cancel_pointer())
                    .map(|_| Dispatch::Cancelled),
                Command::Event(event) => cef_view_mut(session, view)
                    .and_then(|mut view| view.inject_pointer(target, event))
                    .map(|admission| match admission {
                        wlr_web::CefPointerAdmission::Queued { .. } => Dispatch::Queued,
                        wlr_web::CefPointerAdmission::Backpressured => Dispatch::Backpressured,
                        wlr_web::CefPointerAdmission::Cancelled { .. } => Dispatch::Cancelled,
                    }),
            });
        match result {
            Ok(()) => Ok(()),
            Err(error) => self.request_recovery(error),
        }
    }

    /// Cancels the held pointer interaction of `page`.
    pub(crate) fn cancel_surface_pointer(&mut self, page: &WebPageId) -> Result<()> {
        self.cancel_pointer(page.number())
    }

    /// [`Self::cancel_surface_pointer`] by number.
    fn cancel_pointer(&mut self, page: PageNumber) -> Result<()> {
        let Some(entry) = self.pages.get_mut(page)?.view.as_mut() else {
            return Ok(());
        };
        entry.pointer.invalidate();
        let had_target = entry.pointer_target.take().is_some();
        let view = entry.view;
        if had_target
            && let Some(session) = &mut self.session
            && let Err(error) =
                cef_view_mut(session, view).and_then(|mut view| view.cancel_pointer())
        {
            return self.request_recovery(error);
        }
        Ok(())
    }

    /// [`Self::cancel_surface_pointer`] for every page.
    fn cancel_surface_pointers(&mut self) -> Result<()> {
        let mut result = Ok(());
        for index in 0..self.pages.len() {
            let page = self.pages.number_at(index);
            result = finish(result, self.cancel_pointer(page));
        }
        result
    }

    pub fn attach_playback(&mut self, mut options: wlr_audio::PlaybackOptions) {
        if let Some(managed) = &self.management {
            options.muted = managed.control.playback_muted();
        }
        self.pcm = Some(crate::web_pcm::WebPcmPlayback::new(options));
    }
    pub fn attach_group(&mut self, group: crate::audio::GroupClient) {
        self.group = Some(group);
    }
    /// Connects the managed source to analysis reporting and playback policy.
    pub fn report_analysis(&mut self, control: &crate::manager::WorkerControl) {
        self.analysis = crate::audio::AnalysisReporter::new(Some(control));
        self.management = Some(ManagedPlayback {
            control: control.clone(),
            media: Default::default(),
        });
    }
    pub fn attach_monitor(&mut self, source: &str) -> Result<()> {
        self.monitor = Some(MonitorCapture::new(crate::audio::monitor_target(source))?);
        Ok(())
    }
    pub fn update_interval(&self) -> Duration {
        audio_update_interval(
            self.session
                .as_ref()
                .is_some_and(CefInstance::needs_frame_service),
            self.pcm.is_some(),
            self.monitor.is_some(),
        )
    }
    pub fn deliver_spectrum(&mut self, snapshot: SpectrumSnapshot) -> Result<()> {
        let Some(session) = &mut self.session else {
            return Ok(());
        };
        self.spectrum
            .deliver(snapshot, Instant::now(), |event| match event {
                SpectrumEvent::State(state, generation) => {
                    session.set_spectrum_state(state, generation)?;
                    Ok(true)
                }
                SpectrumEvent::Values(values, generation, captured_at) => {
                    Ok(session.submit_spectrum(values, generation, captured_at)?)
                }
            })
    }

    pub fn update(&mut self) -> Result<()> {
        self.update_with_admission(|_| PaintAdmission::Ordinary)
    }
    /// [`Self::update`] of a managed playback: `submitted` is the activation
    /// capture of a page whose first present the manager accepted.
    pub fn update_managed(
        &mut self,
        submitted: impl Fn(&WebPageId) -> Option<wlr_web::CefActivationReceipt>,
    ) -> Result<()> {
        self.update_with_admission(|page| PaintAdmission::Managed {
            submitted: submitted(page),
        })
    }
    /// Delivers changed user properties to the page (`applyUserProperties`).
    /// The browser also keeps them for a recovered or navigated document.
    pub(crate) fn update_user_properties(
        &mut self,
        snapshot: &wlr_content::PropertySnapshot,
    ) -> Result<()> {
        self.session
            .as_mut()
            .context("browser session is recovering")?
            .update_user_properties(snapshot)
            .inspect_err(|error| self.record_resource_exhaustion(error))
            .context("delivering user properties to the page")?;
        Ok(())
    }

    /// The next [`Self::update`] tells the browser; a pause taken back before
    /// it never reaches the page, whose staged paint may be its only one.
    pub(crate) fn set_desktop_paused(&mut self, paused: bool) {
        self.desktop.set(paused);
    }
    /// The fastest output shows a frame every `interval`; the next update tells
    /// the browser.
    pub(crate) fn set_frame_interval(&mut self, interval: Duration) {
        self.paint_rate.wanted = Some(PaintRate::of(interval));
    }
    /// Whether `page` may present: the browser confirmed its activity after a
    /// resume.
    pub(crate) fn desktop_presentation_allowed(&self, page: &WebPageId) -> Result<bool> {
        let entry = self.pages.get(page.number())?;
        Ok(!self.desktop.engaged
            || entry.view.as_ref().is_some_and(|entry| {
                self.session.as_ref().is_some_and(|session| {
                    cef_view(session, entry.view).is_ok_and(|view| {
                        view.browser_activity().is_ok_and(|status| {
                            self.desktop
                                .active(entry.activity, view.generation(), status)
                        })
                    })
                })
            }))
    }
    fn update_with_admission(
        &mut self,
        admission: impl Fn(&WebPageId) -> PaintAdmission,
    ) -> Result<()> {
        let started = Instant::now();
        if let Some(trace) = &mut self.trace {
            if let Some(previous) = trace.dispatch {
                trace.max_dispatch_gap =
                    trace.max_dispatch_gap.max(started.duration_since(previous));
            }
            trace.dispatch = Some(started);
        }
        let result = match self.update_inner(admission) {
            Ok(()) => Ok(()),
            Err(error) => match error.downcast::<wlr_web::WebError>() {
                Ok(error) => self.request_recovery(error),
                Err(error) => Err(error),
            },
        };
        self.sync_gpu_frame_path();
        self.report_page();
        let (viewport, generation) = self.trace_viewport();
        if let Some(trace) = &mut self.trace {
            let work = started.elapsed();
            trace.updates = trace.updates.saturating_add(1);
            trace.work_total = trace.work_total.saturating_add(work);
            trace.work_max = trace.work_max.max(work);
            trace.emit(viewport, generation, false);
        }
        result
    }
    /// What the trace reports of the instance: the first page's viewport and
    /// the generation of its view, if it has one.
    fn trace_viewport(&self) -> (CefViewport, Option<u64>) {
        let page = self.pages.first();
        (
            page.viewport,
            page.view.as_ref().map(|view| view.generation),
        )
    }
    /// Region of `page` to upload instead of the whole paint: `[x, y, width,
    /// height]` when the renderer texture holds this paint's damage base. Takes
    /// the recorded base, so a failed upload (no [`Self::record_renderer_upload`])
    /// forces a full one next.
    pub fn upload_region(
        &mut self,
        page: &WebPageId,
        frame: &OwnedPaint,
    ) -> Result<Option<[u32; 4]>> {
        let Some(uploaded) = self
            .pages
            .get_mut(page.number())?
            .bound_view_mut()?
            .uploaded
            .take()
        else {
            return Ok(None);
        };
        Ok(match frame.damage() {
            wlr_web::PaintDamage::Region {
                base_sequence,
                x,
                y,
                width,
                height,
            } if frame.source_identity() == Some(uploaded.0) && base_sequence == uploaded.1 => {
                Some([x, y, width, height])
            }
            _ => None,
        })
    }
    /// Called only after a successful actual renderer upload of `page`, never a
    /// repeated present. Marks the paint as the base of the page's next damage
    /// region.
    pub fn record_renderer_upload(
        &mut self,
        page: &WebPageId,
        frame: &mut OwnedPaint,
        bytes: u64,
        work: Duration,
    ) -> Result<()> {
        let entry = self.pages.get_mut(page.number())?.bound_view_mut()?;
        frame.mark_uploaded();
        entry.uploaded = frame
            .source_identity()
            .map(|identity| (identity, frame.sequence));
        if let Some(trace) = &mut self.trace {
            trace.uploaded(frame, bytes, work, Instant::now());
        }
        Ok(())
    }
    fn update_inner(&mut self, admission: impl Fn(&WebPageId) -> PaintAdmission) -> Result<()> {
        if let Some(failure) = &self.cleanup_failure {
            bail!("CEF cleanup: {failure}");
        }
        self.take_page_problems();
        if !self.recovery_requested
            && self
                .session
                .as_ref()
                .is_some_and(CefInstance::page_graphics_lost)
        {
            let reason = "the page lost WebGL with the browser's GPU process";
            self.recreate_browser(reason)?;
        }
        if !self.recovery_requested
            && let Some(session) = &mut self.session
            && session.relieve(self.desktop.paused, Instant::now())?
        {
            let reason = "the browser gathered too much memory over a long run";
            self.recreate_browser(reason)?;
        }
        if self.recovery_requested && self.service_recovery(RelaunchPolicy::RetryWithBackoff)? {
            return Ok(());
        }
        self.restarts
            .running(!self.recovery_requested, Instant::now());
        if let Some(rate) = self.paint_rate.unsent() {
            let session = self.session.as_mut().context("live CEF session")?;
            session.set_paint_rate(rate)?;
            self.paint_rate.sent = Some(rate);
        }
        // Pause belongs to the whole instance: it holds until every page
        // confirmed the requested activity.
        let mut paused = false;
        if self.desktop.engaged {
            let session = self.session.as_mut().context("live CEF session")?;
            for page in self.pages.iter_mut() {
                let page = page.bound_view_mut()?;
                let generation = cef_view(session, page.view)?.generation();
                if let Some(request) = self.desktop.request(page.activity, generation) {
                    cef_view_mut(session, page.view)?.request_browser_activity(request)?;
                    page.activity = Some((generation, self.desktop.paused));
                }
                paused |= !self.desktop.active(
                    page.activity,
                    generation,
                    cef_view(session, page.view)?.browser_activity()?,
                );
            }
        }
        if paused {
            self.discard_staged_pages()?;
        }
        if let Some(managed) = &mut self.management
            && let Some(session) = &mut self.session
            && let Some(snapshot) = managed.media.sample(&managed.control, Instant::now())
        {
            session.update_media_snapshot(snapshot)?;
        }
        if let Some(pcm) = &mut self.pcm {
            if let Some(managed) = &self.management {
                pcm.set_desktop_muted(managed.control.playback_muted());
                if let Err(error) = pcm.set_volume(managed.control.wallpaper_gain()) {
                    eprintln!("web: live volume change failed: {error:#}");
                }
            }
            pcm.set_desktop_paused(paused)?;
            if let Some(group) = &mut self.group {
                pcm.update_grouped(self.session.as_mut().context("live CEF session")?, group)?;
            } else {
                pcm.update(self.session.as_mut().context("live CEF session")?)?;
            }
        }
        if let Some(monitor) = &self.monitor {
            // A paused page reads no spectrum: release the capture meanwhile.
            monitor.set_paused(paused);
            let failure = monitor.failure();
            let snapshot = monitor.snapshot(Instant::now());
            let reading = self.monitor_health.observe(snapshot.state, failure);
            if let Some(failure) = reading.new_failure {
                let warning = format!(
                    "output MONITOR unavailable; web spectrum is zero: {}",
                    failure.reason
                );
                eprintln!("web: {warning}");
                self.diagnostics.warning(warning);
            }
            if let Some(report) = reading.report {
                self.analysis.report(report);
            }
            self.deliver_spectrum(snapshot)?;
        }
        // Until a monitor is attached the bridge explicitly exposes unavailable zeros.
        if self.spectrum.state.is_none() {
            self.deliver_spectrum(SpectrumSnapshot::zero(SpectrumState::Unavailable, 0))?;
        }
        for index in 0..self.pages.len() {
            let page = self.pages.number_at(index);
            let admission = admission(self.pages.get(page)?.id());
            self.update_page(page, admission)?;
            if self.recovery_requested {
                break;
            }
        }
        Ok(())
    }
    /// Replaces a stale staged paint of `page` and takes its next paint.
    fn update_page(&mut self, page: PageNumber, admission: PaintAdmission) -> Result<()> {
        let view = self.pages.get(page)?.bound_view()?.view;
        if self.has_staged(page)?
            && !self.keep_activation_paint(page, admission)?
            && self.session.as_ref().is_some_and(|session| {
                cef_view(session, view).is_ok_and(|view| view.paint_update_waiting())
            })
        {
            self.discard_staged(page)?;
            if let Some(trace) = &mut self.trace {
                trace.replacements = trace.replacements.saturating_add(1);
            }
        }
        // Exactly one provider-bounded2MiB/2ms copy/ACK step per page and dispatch.
        // PCM polling above never hides extra full-frame copies.
        match cef_view_mut(self.session.as_mut().context("live CEF session")?, view)
            .and_then(|mut view| view.poll_frame())
        {
            Err(error) => self.request_recovery(error),
            Ok(CefPoll::Pending) => Ok(()),
            Ok(CefPoll::Stopped) => self.request_recovery(wlr_web::WebError::Stopped),
            Ok(CefPoll::Frame(frame)) => match self.paint_disposition(page, &frame, admission) {
                Ok(PaintDisposition::Stage) => self.stage(page, frame),
                Ok(PaintDisposition::Return) => self.recycle_paint(frame),
                // The paint goes back to its view on every path.
                Err(error) => finish(Err(error), self.recycle_paint(frame)),
            },
        }
    }
    /// What becomes of a fresh paint of `page`.
    fn paint_disposition(
        &self,
        page: PageNumber,
        frame: &OwnedPaint,
        admission: PaintAdmission,
    ) -> Result<PaintDisposition> {
        let viewport = self.pages.get(page)?.viewport;
        let entry = self.pages.get(page)?.bound_view()?;
        // poll_frame may consume the matching Active ACK and its sole
        // fresh static paint together. Decide using the post-poll state.
        let active = if self.desktop.engaged {
            let view = cef_view(
                self.session.as_ref().context("live CEF session")?,
                entry.view,
            )?;
            self.desktop
                .active(entry.activity, view.generation(), view.browser_activity()?)
        } else {
            true
        };
        Ok(
            if active
                && accept_paint(frame, viewport, entry.generation)?
                && !self.keep_activation_paint(page, admission)?
            {
                PaintDisposition::Stage
            } else {
                PaintDisposition::Return
            },
        )
    }
    /// Makes `frame` the staged paint of `page`, returning the one it replaces.
    fn stage(&mut self, page: PageNumber, frame: OwnedPaint) -> Result<()> {
        let entry = match self
            .pages
            .get_mut(page)
            .and_then(web_pages::Page::bound_view_mut)
        {
            Ok(entry) => entry,
            Err(error) => return finish(Err(error), self.recycle_paint(frame)),
        };
        if let Some(trace) = &mut self.trace {
            if !trace.provider_reported {
                self.diagnostics.initial_provider = Some(WebDiagnosticSample {
                    elapsed: self
                        .diagnostics
                        .started
                        .unwrap_or_else(Instant::now)
                        .elapsed(),
                    identity: self
                        .session
                        .as_ref()
                        .and_then(|session| cef_view(session, entry.view).ok())
                        .map(|view| view.document_state().identity()),
                    provider: self
                        .session
                        .as_ref()
                        .map(|s| DiagnosticText::new(s.diagnostics(), WEB_SAMPLE_BYTES)),
                    trace: None,
                });
                trace.provider_reported = true;
            }
            trace.accepted(&frame, entry.staged.is_some(), Instant::now());
        }
        match entry.staged.replace(frame) {
            Some(previous) => self.recycle_paint(previous),
            None => Ok(()),
        }
    }
    fn record_resource_exhaustion(&self, error: &wlr_web::WebError) {
        report_web_exhaustion(
            self.management.as_ref().map(|managed| &managed.control),
            error,
        );
    }

    fn request_recovery(&mut self, error: wlr_web::WebError) -> Result<()> {
        self.record_resource_exhaustion(&error);
        self.sync_gpu_frame_path();
        // Recovery requires a typed cause from the provider.
        // Error text never classifies malformed IPC or resource-limit failures.
        if !can_recover_session(self.session.as_ref()) {
            return Err(error.into());
        }
        self.recreate_browser(&format!("web browser unavailable: {error}"))
    }
    /// Tells the journal what the page has trouble with and keeps what the status shows of
    /// it. The wallpaper goes on.
    fn take_page_problems(&mut self) {
        let problems = self
            .session
            .as_mut()
            .map(CefInstance::take_page_problems)
            .unwrap_or_default();
        for problem in &problems {
            if let Some(line) = problem.journal() {
                eprintln!("web: {line}");
            }
            self.page_report.saw(problem.kind(), problem.place());
        }
    }
    /// Tells the manager of a change in what the status shows of the page. A full control
    /// queue only delays it.
    fn report_page(&mut self) {
        let Some(managed) = &self.management else {
            return;
        };
        let told = self.page_report.tell(self.recovery_requested, |page| {
            managed.control.page_status(page)
        });
        if let Err(error) = told {
            eprintln!("web: page status not sent: {error:#}");
        }
    }
    /// Retires the browser, whether it runs or not, and starts another within the
    /// restart policy; the last picture stays on screen meanwhile.
    fn recreate_browser(&mut self, reason: &str) -> Result<()> {
        for view in self.pages.iter_mut().filter_map(|page| page.view.as_mut()) {
            view.pointer.invalidate();
            view.pointer_target = None;
        }
        if !self.recovery_requested {
            self.restarts
                .failed(Instant::now())
                .with_context(|| reason.to_owned())?;
            if let Some(trace) = &mut self.trace {
                trace.recoveries = trace.recoveries.saturating_add(1);
            }
        }
        self.take_page_problems();
        // The reason may end with all the browser said.
        let line: String = reason
            .lines()
            .next()
            .unwrap_or("")
            .chars()
            .take(300)
            .collect();
        eprintln!("web: {line}; starting the browser again");
        self.diagnostics
            .warning(format!("{reason}; retiring before recreation"));
        self.recovery_requested = true;
        // The instance is gone for the pages: their paints go back to it and
        // they wait without views for the recreated one.
        let discarded = self.discard_staged_pages();
        self.pages.detach_all();
        discarded
    }
    // Return true while retaining the last GPU image and servicing owned retirement.
    fn service_recovery(&mut self, policy: RelaunchPolicy) -> Result<bool> {
        if self.recovery.is_none() {
            if let Some(pcm) = &mut self.pcm {
                let retired = pcm.retire_browser()?;
                if !retired {
                    if let Some(session) = &mut self.session {
                        let result = if let Some(group) = &mut self.group {
                            pcm.update_grouped(session, group)
                        } else {
                            pcm.update(session)
                        };
                        if let Err(error) = result {
                            let web_error = error.downcast_ref::<wlr_web::WebError>();
                            // A disconnected old wire cannot be drained. Keep polling
                            // native retirement, without treating malformed PCM as recoverable.
                            if web_error.is_none() || session.recovery_reason().is_none() {
                                if let Some(web_error) = web_error {
                                    self.record_resource_exhaustion(web_error);
                                }
                                return Err(error);
                            }
                        }
                    }
                    return Ok(true);
                }
            }
            if !self.restarts.take_due(Instant::now()) {
                return Ok(true);
            }
            self.recovery = Some(CefRecovery::recreate(&mut self.session)?);
        }
        let recovery = self.recovery.as_mut().context("retained CEF recovery")?;
        let polled = recovery.poll();
        self.diagnostics.collect_retired(recovery);
        let status = match polled {
            Ok(status) => status,
            Err(error) => {
                self.record_resource_exhaustion(&error);
                if matches!(error, wlr_web::WebError::MemoryExhausted) {
                    self.recovery = None;
                } else {
                    self.cleanup_failure = Some(error.to_string());
                }
                return Err(error.into());
            }
        };
        match status {
            CefRecoveryPoll::Pending => Ok(true),
            CefRecoveryPoll::Ready(session) => {
                if let Some(trace) = &mut self.trace {
                    trace.epoch = trace.epoch.saturating_add(1);
                }
                self.session = Some(*session);
                self.page_report.new_browser();
                self.recovery = None;
                self.sync_gpu_frame_path();
                self.restore_pages()?;
                self.spectrum = SpectrumForwarding::default();
                self.paint_rate.sent = None;
                if let Some(managed) = &mut self.management {
                    managed.media = Default::default();
                }
                if let Some(pcm) = &mut self.pcm {
                    pcm.reset_browser_epoch();
                }
                self.recovery_requested = false;
                Ok(false)
            }
            CefRecoveryPoll::Retryable => {
                if matches!(policy, RelaunchPolicy::SingleAttempt) {
                    bail!(
                        "web browser relaunch failed: {}",
                        recovery.failure().unwrap_or("unknown CEF launch failure")
                    );
                }
                let now = Instant::now();
                if !self.restarts.scheduled() {
                    self.restarts
                        .failed(now)
                        .context("web browser relaunch failed")?;
                }
                if self.restarts.take_due(now) {
                    recovery.retry()?;
                    if let Some(trace) = &mut self.trace {
                        trace.retries = trace.retries.saturating_add(1);
                    }
                }
                Ok(true)
            }
            CefRecoveryPoll::Failed => {
                let failure = recovery
                    .failure()
                    .unwrap_or("unconfirmed CEF retirement")
                    .to_owned();
                self.cleanup_failure = Some(failure.clone());
                bail!("CEF cleanup: {failure}");
            }
            CefRecoveryPoll::Stopped => {
                let reason = recovery
                    .failure()
                    .unwrap_or("CEF recreation stopped unexpectedly");
                bail!("{reason}");
            }
        }
    }
    /// Brings every page back on the recreated instance, which opened its
    /// first view: the first page takes it at its own viewport, the others
    /// get views created in number order. Each view starts afresh
    /// ([`WebPage::new`]). Creating a view may wait for the browser scope's
    /// limits like [`Self::open_page`]; that is once per recovery.
    fn restore_pages(&mut self) -> Result<()> {
        let plan = self.pages.restore_plan();
        let control = self.management.as_ref().map(|managed| &managed.control);
        let session = self.session.as_mut().ok_or(WebError::Stopped)?;
        let (first, viewport) = plan.first;
        let generation = cef_view_mut(session, CefViewId::FIRST)
            .and_then(|mut view| {
                view.resize_viewport(viewport)?;
                Ok(view.view().generation())
            })
            .inspect_err(|error| report_web_exhaustion(control, error))?;
        self.pages
            .bound(first, WebPage::new(CefViewId::FIRST, generation))?;
        for (page, viewport) in plan.created {
            let view = session
                .create_view(viewport)
                .inspect_err(|error| report_web_exhaustion(control, error))?;
            let generation = session
                .view(view)
                .expect("a view just created is open")
                .generation();
            self.pages.bound(page, WebPage::new(view, generation))?;
        }
        Ok(())
    }
    /// Whether `page` has a staged paint.
    pub fn has_frame(&self, page: &WebPageId) -> Result<bool> {
        self.has_staged(page.number())
    }
    fn has_staged(&self, page: PageNumber) -> Result<bool> {
        Ok(self
            .pages
            .get(page)?
            .view
            .as_ref()
            .is_some_and(|view| view.staged.is_some()))
    }
    /// Provenance of the staged paint of `page` (source identity, sequence,
    /// activation capture) without taking it; `None` without a leased staged
    /// paint.
    pub(crate) fn staged_receipt(
        &self,
        page: &WebPageId,
    ) -> Result<
        Option<(
            wlr_web::CefFrameIdentity,
            u64,
            Option<wlr_web::CefActivationReceipt>,
        )>,
    > {
        Ok(self
            .pages
            .get(page.number())?
            .view
            .as_ref()
            .and_then(|view| view.staged.as_ref())
            .and_then(|paint| {
                Some((
                    paint.source_identity()?,
                    paint.sequence,
                    paint.activation_receipt(),
                ))
            }))
    }
    /// The view of `page` while the browser is live: no fabricated identity
    /// during recovery.
    fn live_view(&self, page: PageNumber) -> Result<Option<CefView<'_>>> {
        let view = self.pages.get(page)?.view.as_ref().map(|view| view.view);
        if self.recovery_requested || self.cleanup_failure.is_some() {
            return Ok(None);
        }
        Ok(view
            .zip(self.session.as_ref())
            .and_then(|(view, session)| cef_view(session, view).ok()))
    }
    /// Observed document publication of `page`; `None` during recovery.
    pub fn document_state(&self, page: &WebPageId) -> Result<Option<wlr_web::CefDocumentState>> {
        Ok(self
            .live_view(page.number())?
            .map(|view| view.document_state()))
    }
    /// One-time capture-after-dispatch receipt of `page`; cached, with no
    /// getter I/O.
    pub fn activation_state(
        &self,
        page: &WebPageId,
    ) -> Result<Option<wlr_web::CefActivationState>> {
        Ok(self
            .live_view(page.number())?
            .map(|view| view.activation_state()))
    }
    fn keep_activation_paint(&self, page: PageNumber, admission: PaintAdmission) -> Result<bool> {
        let PaintAdmission::Managed { submitted } = admission else {
            return Ok(false);
        };
        let Some(view) = self.live_view(page)? else {
            return Ok(false);
        };
        let wlr_web::CefDocumentState::Ready { identity, .. } = view.document_state() else {
            return Ok(false);
        };
        let current = match view.activation_state() {
            wlr_web::CefActivationState::Captured(receipt)
                if receipt.frame_identity() == identity =>
            {
                Some((identity, receipt.sequence(), receipt))
            }
            _ => None,
        };
        let staged = self
            .pages
            .get(page)?
            .view
            .as_ref()
            .and_then(|view| view.staged.as_ref())
            .and_then(|paint| {
                Some((
                    paint.source_identity()?,
                    paint.sequence,
                    paint.activation_receipt()?,
                ))
            });
        Ok(retain_activation_paint(staged, current, submitted))
    }
    /// Returns a paint taken from a page to the view that painted it, which
    /// the paint names itself: the lease goes back whatever became of the
    /// page meanwhile.
    pub fn recycle_paint(&mut self, paint: OwnedPaint) -> Result<()> {
        let identity = paint
            .source_identity()
            .context("a web paint without a lease has no view to return to")?;
        cef_view_mut(
            self.session.as_mut().context("live CEF canvas owner")?,
            identity.view(),
        )
        .and_then(|mut view| view.recycle_paint(paint))
        .inspect_err(|error| self.record_resource_exhaustion(error))?;
        Ok(())
    }
    fn discard_staged(&mut self, page: PageNumber) -> Result<()> {
        if let Some(paint) = self
            .pages
            .get_mut(page)?
            .view
            .as_mut()
            .and_then(|view| view.staged.take())
        {
            self.recycle_paint(paint)?;
        }
        Ok(())
    }
    /// [`Self::discard_staged`] for every page.
    fn discard_staged_pages(&mut self) -> Result<()> {
        for index in 0..self.pages.len() {
            self.discard_staged(self.pages.number_at(index))?;
        }
        Ok(())
    }
    /// Takes the staged paint of `page`.
    pub fn take_frame(&mut self, page: &WebPageId) -> Result<Option<OwnedPaint>> {
        self.take_staged(page.number())
    }
    fn take_staged(&mut self, page: PageNumber) -> Result<Option<OwnedPaint>> {
        Ok(self
            .pages
            .get_mut(page)?
            .view
            .as_mut()
            .and_then(|view| view.staged.take()))
    }
    /// Gives `page` `viewport`. Returns whether it changed; a physical-only
    /// change keeps the page's paints.
    pub fn resize_scaled(&mut self, page: &WebPageId, viewport: CefViewport) -> Result<bool> {
        let page = page.number();
        if viewport == self.pages.get(page)?.viewport {
            return Ok(false);
        }
        self.cancel_pointer(page)?;
        if let Some(trace) = &mut self.trace {
            trace.resizes = trace.resizes.saturating_add(1);
        }
        self.pages.get_mut(page)?.viewport = viewport;
        self.discard_staged(page)?;
        if !self.recovery_requested
            && let Some(session) = &mut self.session
            && let Some(entry) = self.pages.get_mut(page)?.view.as_mut()
        {
            let resized = cef_view_mut(session, entry.view).and_then(|mut view| {
                let resized = view.resize_viewport(viewport);
                entry.generation = view.view().generation();
                resized
            });
            if let Err(error) = resized {
                self.request_recovery(error)?;
            }
        }
        Ok(true)
    }
    pub fn first_frame(&mut self) -> Result<OwnedPaint> {
        let page = self.pages.first().number();
        let deadline = Instant::now() + CAPTURE_FIRST_PAINT_WAIT;
        loop {
            let view = self.pages.get(page)?.bound_view()?.view;
            let polled = cef_view_mut(self.session.as_mut().context("live CEF session")?, view)
                .and_then(|mut view| view.poll_frame());
            self.sync_gpu_frame_path();
            match polled.inspect_err(|error| self.record_resource_exhaustion(error))? {
                CefPoll::Pending => {}
                CefPoll::Stopped => {
                    bail!("web session stopped before its first complete authored paint")
                }
                CefPoll::Frame(frame) => {
                    let captured = (|| -> Result<bool> {
                        let entry = self.pages.get(page)?;
                        let generation = entry.bound_view()?.generation;
                        Ok(accept_paint(&frame, entry.viewport, generation)?
                            && self.capture_document_ready()?)
                    })();
                    match captured {
                        Ok(true) => {
                            if let Some(trace) = &mut self.trace {
                                trace.accepted(&frame, false, Instant::now());
                            }
                            return Ok(frame);
                        }
                        Ok(false) => self.recycle_paint(frame)?,
                        // The paint goes back to its view on every path.
                        Err(error) => return finish(Err(error), self.recycle_paint(frame)),
                    }
                }
            }
            if Instant::now() >= deadline {
                bail!(
                    "web first complete paint exceeded the {CAPTURE_FIRST_PAINT_WAIT:?} capture wait"
                )
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    /// Capture source: the first authored paint, or after `settle` of wall time the
    /// latest accepted paint. The page keeps running meanwhile with the ordinary
    /// update path (properties, zero spectrum, paint replacement). After frame-path
    /// recovery, the new page gets the full settle interval.
    pub fn settled_frame(&mut self, settle: Duration) -> Result<OwnedPaint> {
        let attempted_gpu = self.gpu_frames.is_some();
        let failure = match self.capture_frame(settle) {
            Err(error) if attempted_gpu && self.cleanup_failure.is_none() => error,
            result => return result,
        };
        // Polling the first frame can report a transport failure before update
        // has requested recovery. CEF retains the CPU choice in its launch recipe.
        let failure_message = format!("{failure:#}");
        if !self.recovery_requested {
            self.request_recovery(failure.downcast::<wlr_web::WebError>()?)?;
        }
        let deadline = Instant::now() + CAPTURE_RECREATION_BUDGET;
        while self.service_recovery(RelaunchPolicy::SingleAttempt)? {
            if Instant::now() >= deadline {
                bail!(
                    "web browser recreation exceeded {CAPTURE_RECREATION_BUDGET:?} after capture failure: {failure_message}"
                );
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        self.capture_frame(settle)
    }

    fn capture_document_ready(&self) -> Result<bool> {
        // With shared memory the startup PNG is the first paint and precedes Ready.
        // On the DMA-BUF path the Ready barrier carries the first paint.
        Ok(!self.capture_waits_for_ready
            || matches!(
                self.live_view(self.pages.first().number())?
                    .map(|view| view.document_state()),
                Some(wlr_web::CefDocumentState::Ready { .. })
            ))
    }

    fn capture_frame(&mut self, settle: Duration) -> Result<OwnedPaint> {
        let page = self.pages.first().number();
        let first = self.first_frame()?;
        if settle.is_zero() {
            return Ok(first);
        }
        let previous = match self
            .pages
            .get_mut(page)
            .and_then(web_pages::Page::bound_view_mut)
        {
            Ok(entry) => entry.staged.replace(first),
            Err(error) => return finish(Err(error), self.recycle_paint(first)),
        };
        if let Some(previous) = previous {
            self.recycle_paint(previous)?;
        }
        let deadline = Instant::now() + settle;
        // A replaced paint is discarded one dispatch before its successor is copied.
        let grace = deadline + Duration::from_secs(5);
        loop {
            self.update()?;
            if self.recovery_requested || self.cleanup_failure.is_some() {
                bail!("web session failed before the requested capture time")
            }
            let now = Instant::now();
            if now >= deadline && self.has_staged(page)? && self.capture_document_ready()? {
                break;
            }
            if now >= grace {
                bail!("web paint replacement did not complete after the capture time")
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        self.take_staged(page)?
            .context("settled web capture has a staged paint")
    }
    fn stop_browser(&mut self) -> Result<()> {
        // Report exhaustion before combining cleanup errors for diagnostics.
        let control = self.management.as_ref().map(|managed| &managed.control);
        let transfer = if self.session.is_some() && self.recovery.is_none() {
            match CefRecovery::stop(&mut self.session) {
                Ok(recovery) => {
                    self.recovery = Some(recovery);
                    Ok(())
                }
                Err(error) => Err(error.into()),
            }
        } else {
            Ok(())
        };
        // Transfer failure retains the owner. Still attempt explicit teardown and
        // preserve both the primary transfer error and any cleanup failure.
        let live = self
            .session
            .as_mut()
            .map_or(Ok(()), CefInstance::stop)
            .inspect_err(|error| report_web_exhaustion(control, error))
            .map_err(Into::into);
        let recovery = if let Some(recovery) = &mut self.recovery {
            recovery.cancel();
            loop {
                let polled = recovery.poll();
                self.diagnostics.collect_retired(recovery);
                match polled {
                    Err(error) => {
                        report_web_exhaustion(control, &error);
                        break Err(error.into());
                    }
                    Ok(CefRecoveryPoll::Pending) => std::thread::sleep(Duration::from_millis(2)),
                    Ok(CefRecoveryPoll::Stopped) => break Ok(()),
                    Ok(CefRecoveryPoll::Failed) => {
                        break Err(anyhow::anyhow!(
                            "CEF cleanup: {}",
                            recovery.failure().unwrap_or("unconfirmed retirement")
                        ));
                    }
                    Ok(CefRecoveryPoll::Ready(_) | CefRecoveryPoll::Retryable) => {
                        break Err(anyhow::anyhow!(
                            "cancelled CEF retirement returned an unexpected state"
                        ));
                    }
                }
            }
        } else {
            Ok(())
        };
        let result = finish(transfer, finish(live, recovery));
        let cleanup_confirmed = match &result {
            Ok(()) => true,
            Err(error)
                if matches!(
                    error.downcast_ref::<wlr_web::WebError>(),
                    Some(wlr_web::WebError::MemoryExhausted)
                ) =>
            {
                true
            }
            Err(error) => {
                self.cleanup_failure
                    .get_or_insert_with(|| format!("{error:#}"));
                false
            }
        };
        if cleanup_confirmed {
            if let Some(frames) = self.gpu_frames.take() {
                frames.slots.retire();
            }
            self.session = None;
            self.recovery = None;
        }
        if let Some(failure) = &self.cleanup_failure {
            return finish(Err(anyhow::anyhow!("CEF cleanup: {failure}")), result);
        }
        result
    }
    fn diagnostic_sample(&self) -> WebDiagnosticSample {
        let now = Instant::now();
        WebDiagnosticSample {
            elapsed: self
                .diagnostics
                .started
                .map_or(Duration::ZERO, |started| now.duration_since(started)),
            identity: self
                .session
                .as_ref()
                .zip(self.pages.first().view.as_ref())
                .and_then(|(session, page)| cef_view(session, page.view).ok())
                .map(|view| view.document_state().identity())
                .or_else(|| {
                    if !self.diagnostics_finalized {
                        return None;
                    }
                    self.diagnostics
                        .latest_cef
                        .as_ref()
                        .or(self.diagnostics.first_cef.as_ref())
                        .map(|record| record.identity())
                }),
            provider: self
                .session
                .as_ref()
                .map(|s| DiagnosticText::new(s.diagnostics(), WEB_SAMPLE_BYTES)),
            trace: self.trace.as_ref().map(|trace| {
                let (viewport, generation) = self.trace_viewport();
                DiagnosticText::new(
                    trace.render(viewport, generation, self.diagnostics_finalized, now),
                    WEB_TRACE_BYTES,
                )
            }),
        }
    }
    /// Explicit independent observation. Call from a setup/control boundary, never
    /// as a substitute for a missing metric endpoint; this method does no output I/O.
    pub fn sample_diagnostic_start(&mut self) {
        if self.diagnostics_finalized {
            return;
        }
        self.diagnostics.start_requests = self.diagnostics.start_requests.saturating_add(1);
        if self.diagnostics.start.is_none() {
            self.diagnostics.start = Some(self.diagnostic_sample());
        }
    }
    /// Moves completion data once, only after successful Web stop. App must also
    /// finish native/presentation retirement before external serialization/export.
    pub fn take_retired_packet(&mut self) -> Option<WebRetiredPacket> {
        if !self.diagnostics_finalized
            || self.cleanup_failure.is_some()
            || self.session.is_some()
            || self.recovery.is_some()
            || self.monitor.is_some()
            || self.pcm.is_some()
        {
            return None;
        }
        self.retired_packet.take().map(|packet| *packet)
    }

    /// Stops the browser and everything fed by it. A managed playback
    /// reports memory exhaustion to its manager ([`Self::report_analysis`]).
    pub fn stop(&mut self) -> Result<()> {
        let pointer = self.cancel_surface_pointers();
        let canvas = self.discard_staged_pages();
        let monitor = self.monitor.take().map_or(Ok(()), |mut monitor| {
            monitor.stop().context("stopping output MONITOR")
        });
        let pcm = self.pcm.take().map_or(Ok(()), |mut pcm| {
            pcm.stop().context("stopping browser PCM playback")
        });
        let browser = self.stop_browser().context("stopping CEF session");
        let result = finish(
            pointer,
            finish(canvas, finish(finish(monitor, pcm), browser)),
        );
        let (viewport, generation) = self.trace_viewport();
        if let Some(trace) = &mut self.trace {
            trace.emit(viewport, generation, true);
        }
        if let Some(group) = &mut self.group {
            group.finish(result.is_err());
        }
        if result.is_ok() && !self.diagnostics_finalized {
            self.diagnostics_finalized = true;
            let final_sample = self.diagnostic_sample();
            let (first_trace, latest_trace, trace_samples, trace_truncated) =
                self.trace.as_mut().map_or((None, None, 0, 0), |trace| {
                    (
                        trace.first.take(),
                        trace.latest.take(),
                        trace.samples,
                        trace.truncated,
                    )
                });
            self.retired_packet = Some(Box::new(WebRetiredPacket {
                data: *std::mem::take(&mut self.diagnostics),
                final_sample,
                first_trace,
                latest_trace,
                trace_samples,
                trace_truncated,
            }));
        }
        result
    }
}

/// Whether a failed browser stop still confirmed the browser's retirement:
/// memory exhaustion is reported by the confirmed retirement itself.
pub fn retirement_confirmed(result: &anyhow::Result<()>) -> bool {
    match result {
        Ok(()) => true,
        Err(error) => matches!(
            error.downcast_ref::<wlr_web::WebError>(),
            Some(wlr_web::WebError::MemoryExhausted)
        ),
    }
}

fn report_web_exhaustion(
    control: Option<&crate::manager::WorkerControl>,
    error: &wlr_web::WebError,
) {
    let Some(control) = control else { return };
    let error: &(dyn std::error::Error + 'static) = error;
    if std::iter::successors(Some(error), |&cause| cause.source()).any(|cause| {
        matches!(
            cause.downcast_ref::<wlr_web::WebError>(),
            Some(wlr_web::WebError::MemoryExhausted)
        )
    }) {
        control.resource_exhausted(ResourceLimit::Memory);
    }
}

#[cfg(test)]
pub(crate) fn memory_exhausted_playback_for_test() -> (WebPlayback, WebPageId) {
    let (mut playback, page) = diagnostic_tests::empty_playback();
    playback.session = Some(CefInstance::memory_exhausted_fixture());
    (playback, page)
}

fn can_recover_session(session: Option<&CefInstance>) -> bool {
    session.and_then(CefInstance::recovery_reason).is_some()
}

fn audio_update_interval(frame_service: bool, pcm: bool, monitor: bool) -> Duration {
    if frame_service {
        Duration::from_millis(1)
    } else if pcm {
        crate::web_pcm::UPDATE_INTERVAL
    } else if monitor {
        Duration::from_millis(34)
    } else {
        Duration::from_millis(100)
    }
}

// Concrete state for the independent monitor stream, never page/viewport generations.
#[derive(Default)]
struct SpectrumForwarding {
    state: Option<(u64, AudioState)>,
    accepted: Option<u64>,
    observed: u64,
}
enum SpectrumEvent<'a> {
    State(AudioState, u64),
    Values(&'a [f32; 128], u64, Instant),
}
impl SpectrumForwarding {
    fn deliver(
        &mut self,
        snapshot: SpectrumSnapshot,
        now: Instant,
        mut send: impl FnMut(SpectrumEvent<'_>) -> Result<bool>,
    ) -> Result<()> {
        if self
            .state
            .is_some_and(|(generation, _)| snapshot.generation < generation)
        {
            return Ok(());
        }
        if snapshot.state == SpectrumState::Fresh
            && snapshot
                .captured_at
                .is_some_and(|captured_at| captured_at > now)
        {
            bail!("MONITOR spectrum capture timestamp is in the future");
        }
        let new_generation = self
            .state
            .is_none_or(|(generation, _)| generation != snapshot.generation);
        if new_generation {
            self.accepted = None;
            self.observed = 0;
        }
        if snapshot.state == SpectrumState::Fresh && snapshot.sequence < self.observed {
            return Ok(());
        }
        self.observed = self.observed.max(snapshot.sequence);
        let snapshot = snapshot.at(now);
        let fresh = snapshot.state == SpectrumState::Fresh
            && snapshot.captured_at.is_some_and(|time| {
                now.checked_duration_since(time)
                    .is_some_and(|age| age <= wlr_web::SPECTRUM_MAX_AGE)
            });
        let state = if fresh {
            AudioState::Running
        } else {
            AudioState::Paused
        };
        if self.state != Some((snapshot.generation, state)) {
            send(SpectrumEvent::State(state, snapshot.generation))?;
            self.state = Some((snapshot.generation, state));
            self.accepted = None;
        }
        if fresh && self.accepted != Some(snapshot.sequence) {
            // Preserve the original sample time on retries; never freshen an old window.
            let captured_at = snapshot
                .captured_at
                .expect("fresh snapshot has capture time");
            if send(SpectrumEvent::Values(
                &snapshot.stereo_bands(),
                snapshot.generation,
                captured_at,
            ))? {
                self.accepted = Some(snapshot.sequence);
            }
        }
        Ok(())
    }
}

fn accept_paint(frame: &OwnedPaint, viewport: CefViewport, generation: u64) -> Result<bool> {
    if frame.generation < generation {
        return Ok(false);
    }
    if frame.generation != generation {
        bail!("web paint has an unexpected viewport generation")
    }
    if [frame.width, frame.height] != viewport.physical_size() {
        bail!("web paint dimensions do not match the current viewport")
    }
    if let Some(slot) = frame.gpu_slot() {
        anyhow::ensure!(
            slot.extent == viewport.physical_size() && frame.stride == 0,
            "web GPU paint layout does not match the current viewport"
        );
    } else {
        view(frame)?.validate()?;
    }
    Ok(true)
}

pub fn view(frame: &OwnedPaint) -> Result<CpuFrameView<'_>, wlr_render::RenderError> {
    if frame.gpu_slot().is_some() {
        return Err(wlr_render::RenderError::Input(
            "web GPU paint has no CPU pixels".into(),
        ));
    }
    Ok(CpuFrameView {
        pixels: &frame.pixels,
        width: frame.width,
        height: frame.height,
        stride: frame.stride,
        timestamp: frame.timestamp,
        format: PixelFormat::Bgra8,
        alpha: AlphaMode::Opaque,
        color: ColorSpace::Srgb,
    })
}

pub use crate::cleanup::finish;

#[cfg(test)]
mod tests {
    use super::*;

    /// `finish` combines results of every owner (scene, manager, audio), not only
    /// the browser: the secondary failure is labelled as cleanup, never as web.
    #[test]
    fn finish_labels_the_secondary_failure_as_cleanup() {
        let combined = finish::<()>(
            Err(anyhow::anyhow!("primary")),
            Err(anyhow::anyhow!("secondary")),
        )
        .unwrap_err();
        let text = combined.to_string();
        assert_eq!(text, "primary; additionally, cleanup: secondary");
        assert!(!text.contains("web"), "{text}");
    }

    #[test]
    fn typed_cef_exhaustion_reaches_retirement_after_a_stringified_error() {
        let (mut playback, _page) = super::diagnostic_tests::empty_playback();
        let (control, events) = crate::manager::WorkerControl::for_test(crate::manager::Ticket {
            request: 1,
            connection: 0,
        });
        playback.report_analysis(&control);
        let error = playback
            .request_recovery(wlr_web::WebError::MemoryExhausted)
            .unwrap_err();
        assert!(!playback.recovery_requested);

        control
            .finish(&Err(anyhow::anyhow!(error.to_string())))
            .unwrap();
        let receipt = events.try_recv().unwrap();
        assert_eq!(receipt["event"], "retired");
        assert_eq!(receipt["exhausted"], "memory");
    }

    #[test]
    fn only_a_failure_of_memory_exhaustion_confirms_the_browser_retirement() {
        assert!(retirement_confirmed(&Ok(())));
        assert!(retirement_confirmed(&Err(
            wlr_web::WebError::MemoryExhausted.into()
        )));
        assert!(!retirement_confirmed(&Err(anyhow::anyhow!(
            "CEF cleanup: unconfirmed retirement"
        ))));
    }

    #[test]
    fn memory_exhaustion_receipt_reflects_cleanup_result() {
        for clean in [true, false] {
            let (mut playback, _page) = memory_exhausted_playback_for_test();
            let (control, events) =
                crate::manager::WorkerControl::for_test(crate::manager::Ticket {
                    request: 1,
                    connection: 0,
                });
            playback.report_analysis(&control);
            playback.cleanup_failure = (!clean).then(|| "retained cleanup failure".into());
            control.factory_enter().unwrap();
            events.try_recv().unwrap();

            let result = crate::shared_host::retire_managed_browser(&mut playback, &control);
            assert!(result.is_err());
            if !clean {
                assert_eq!(events.try_recv().unwrap()["event"], "cleanup-unconfirmed");
            }
            control.finish(&result).unwrap();
            let receipt = events.try_recv().unwrap();
            assert_eq!(receipt["event"], "retired");
            assert_eq!(receipt["clean"], clean);
            assert_eq!(receipt["exhausted"], "memory");
        }
    }

    #[test]
    fn scope_stop_failure_receipt_includes_memory_exhaustion() {
        let (mut playback, _page) = super::diagnostic_tests::empty_playback();
        playback.session = Some(CefInstance::memory_exhausted_fixture_with_scope_stop_failure());
        let (control, events) = crate::manager::WorkerControl::for_test(crate::manager::Ticket {
            request: 1,
            connection: 0,
        });
        playback.report_analysis(&control);
        control.factory_enter().unwrap();
        events.try_recv().unwrap();

        let result = crate::shared_host::retire_managed_browser(&mut playback, &control);
        let error = result.as_ref().expect_err("scope retirement failed");
        assert_eq!(events.try_recv().unwrap()["event"], "cleanup-unconfirmed");
        assert!(format!("{error:#}").contains("fixture scope stop unavailable"));
        control.finish(&result).unwrap();
        let receipt = events.try_recv().unwrap();
        assert_eq!(receipt["event"], "retired");
        assert_eq!(receipt["clean"], false);
        assert_eq!(receipt["exhausted"], "memory");
    }

    #[test]
    fn accelerated_startup_timeout_releases_slots_and_makes_next_presenter_cpu_only() {
        let (mut playback, page) = super::diagnostic_tests::empty_playback();
        let frame_path = WebFramePath::starting(true);
        let frames = Arc::new(WebGpuFrames::default());
        playback.gpu_frames = Some(AcceleratedWebFrames {
            slots: Arc::clone(&frames),
            cpu_only: Arc::clone(&frame_path.cpu_only),
        });
        let timeout = wlr_web::CefRecoveryReason::AcceleratedStartupTimeout;
        playback.session = Some(CefInstance::recoverable_fixture(timeout));

        playback
            .request_recovery(wlr_web::WebError::Stopped)
            .unwrap();

        assert!(playback.recovery_requested);
        assert!(playback.gpu_frames.is_none());
        assert!(
            playback
                .gpu_slot_texture(
                    &page,
                    wlr_web::GpuSlot {
                        view: CefViewId::FIRST,
                        index: 0,
                        extent: [1, 1],
                    }
                )
                .is_none()
        );
        assert!(frame_path.cpu_only.load(Ordering::Relaxed));
        assert_eq!(Arc::strong_count(&frames), 1);

        let viewport = playback.pages.first().viewport;
        WebPlayback::launch_presented_with(&frame_path, true, viewport, |slots| {
            assert!(slots.is_none(), "a later presenter must try CPU directly");
            Ok(CefInstance::recoverable_fixture(timeout))
        })
        .unwrap();
    }

    #[test]
    fn hardware_web_starts_on_the_dma_buf_frame_path_by_default() {
        let viewport = CefViewport::new([128, 128], 120).unwrap();
        WebPlayback::launch_presented_with(&WebFramePath::default(), true, viewport, |slots| {
            assert!(slots.is_some(), "the default must attach GPU frame slots");
            Ok(CefInstance::recoverable_fixture(
                wlr_web::CefRecoveryReason::TransportDisconnected,
            ))
        })
        .unwrap();
    }

    #[test]
    fn hardware_web_without_a_common_buffer_layout_starts_on_cpu_frames() {
        // WebGL stays on the GPU; the browser has no buffer to hand over.
        let viewport = CefViewport::new([128, 128], 120).unwrap();
        WebPlayback::launch_presented_with(&WebFramePath::default(), false, viewport, |slots| {
            assert!(
                slots.is_none(),
                "no GPU frame slots without a common layout"
            );
            Ok(CefInstance::recoverable_fixture(
                wlr_web::CefRecoveryReason::TransportDisconnected,
            ))
        })
        .unwrap();
    }

    #[test]
    fn next_presenter_launches_on_cpu_after_the_first_falls_back() {
        let frame_path = WebFramePath::starting(true);
        let viewport = CefViewport::new([128, 128], 120).unwrap();
        let fixture =
            || CefInstance::recoverable_fixture(wlr_web::CefRecoveryReason::TransportDisconnected);
        let (first, _page) =
            WebPlayback::launch_presented_with(&frame_path, true, viewport, |slots| {
                assert!(
                    slots.is_some(),
                    "first launch must try the accelerated profile"
                );
                // Simulate CEF returning a CPU session after an accelerated launch failure.
                Ok(fixture())
            })
            .unwrap();
        assert!(first.gpu_frames.is_none());
        drop(first);

        WebPlayback::launch_presented_with(&frame_path, true, viewport, |slots| {
            assert!(
                slots.is_none(),
                "second launch must start in the CPU profile"
            );
            Ok(fixture())
        })
        .unwrap();
    }

    #[test]
    #[ignore = "requires explicit CEF158 helper/runtime, hardware WebGL and an isolated scope"]
    fn capture_recreates_timed_out_accelerated_session_and_returns_cpu_paint() -> Result<()> {
        let helper = std::env::var_os("WLR_CEF_HELPER").context("WLR_CEF_HELPER required")?;
        let runtime = std::env::var_os("WLR_CEF_RUNTIME").context("WLR_CEF_RUNTIME required")?;
        let settle = Duration::from_millis(30);
        let config = CefConfig::new(Path::new(&helper), Path::new(&runtime))?
            .with_lifetime(lifetime("capture", settle))?;
        let config = hardware_or_software(config)?;
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/web/daily-geometry");
        let viewport = CefViewport::new([128, 128], 120)?;
        let frame_path = WebFramePath::starting(true);
        let (mut playback, _page) = WebPlayback::launch_presented(
            &config,
            &frame_path,
            WebAssets::open(&root, "static.html")?,
            viewport,
        )?;
        let result = (|| -> Result<()> {
            let session = playback.session.as_mut().context("accelerated launch")?;
            assert_eq!(session.epoch(), 0);
            // The unbound sink cannot produce a GPU paint. Expire the provider's
            // clock after scope attestation to exercise the pre-Ready timeout.
            session.expire_accelerated_startup_for_test()?;
            let paint = playback.settled_frame(settle)?;
            let session = playback.session.as_ref().context("CPU relaunch")?;
            assert_eq!(session.epoch(), 1);
            assert!(!session.gpu_frames_active());
            assert!(frame_path.cpu_only.load(Ordering::Relaxed));
            assert!(paint.gpu_slot().is_none());
            assert_eq!([paint.width, paint.height], viewport.physical_size());
            assert_eq!(&paint.pixels[..4], &[0, 0, 255, 255], "authored red corner");
            playback.recycle_paint(paint)
        })();
        finish(result, playback.stop())
    }

    /// Browser recreation follows the unified restart policy: even the first
    /// start waits, the delay doubles, the limit is fatal instead of one more
    /// recreation, and a stable run resets the failures in a row.
    #[test]
    fn browser_recreation_waits_doubles_and_ends_at_the_restart_limit() {
        use crate::restart_policy::{MAX_FAILURES, STABLE_RUN};
        let now = Instant::now();
        let mut restarts = CefRestarts::default();
        let mut at = now;
        for delay in [1, 2, 4, 8] {
            restarts.failed(at).expect("within the limit");
            assert!(restarts.scheduled());
            let due = at + Duration::from_secs(delay);
            assert!(
                !restarts.take_due(due - Duration::from_millis(1)),
                "no start before {delay} s"
            );
            assert!(restarts.take_due(due), "start at {delay} s");
            assert!(!restarts.scheduled());
            restarts.running(true, due);
            at = due + Duration::from_secs(1);
        }
        assert_eq!(restarts.budget.failures, MAX_FAILURES - 1);
        assert!(
            restarts.failed(at).is_err(),
            "{MAX_FAILURES} failures in a row are fatal, not another recreation"
        );

        let mut stable = CefRestarts::default();
        stable.failed(now).unwrap();
        stable.failed(now).unwrap();
        assert!(stable.take_due(now + Duration::from_secs(2)));
        let start = now + Duration::from_secs(2);
        stable.running(true, start);
        stable.running(true, start + STABLE_RUN);
        assert_eq!(stable.budget.failures, 0, "a stable run resets the ladder");
        stable.failed(start + STABLE_RUN).unwrap();
        assert!(!stable.take_due(start + STABLE_RUN + Duration::from_millis(999)));
        assert!(stable.take_due(start + STABLE_RUN + Duration::from_secs(1)));
    }
    /// A browser crash reported to `WebPlayback` is a restart failure: each
    /// outage counts once, however often it is reported, and the failure past
    /// the limit is fatal instead of another recreation.
    #[test]
    fn playback_browser_crashes_end_at_the_restart_limit() {
        use crate::restart_policy::MAX_FAILURES;
        let (mut playback, _page) = super::diagnostic_tests::empty_playback();
        playback.session = Some(CefInstance::recoverable_fixture(
            wlr_web::CefRecoveryReason::ProcessExited,
        ));
        for failure in 1..MAX_FAILURES {
            playback
                .request_recovery(wlr_web::WebError::Stopped)
                .expect("within the limit");
            assert!(playback.recovery_requested);
            assert!(playback.restarts.scheduled(), "recreation waits");
            assert_eq!(playback.restarts.budget.failures, failure);
            playback
                .request_recovery(wlr_web::WebError::Stopped)
                .expect("the same outage reported again");
            assert_eq!(playback.restarts.budget.failures, failure);
            // The recreated browser crashes again before a stable run.
            playback.recovery_requested = false;
            playback.restarts.due = None;
        }
        let error = playback
            .request_recovery(wlr_web::WebError::Stopped)
            .expect_err("the crash past the limit is fatal");
        assert!(
            format!("{error:#}").contains("restart limit exhausted"),
            "{error:#}"
        );
    }
    /// A failed relaunch seen while servicing recovery is a restart failure
    /// too: it schedules the retry, polling before it is due records nothing,
    /// and the failure past the limit is fatal instead of another retry.
    #[test]
    fn playback_failed_relaunches_end_at_the_restart_limit() {
        use crate::restart_policy::MAX_FAILURES;
        let (mut playback, _page) = super::diagnostic_tests::empty_playback();
        playback.recovery_requested = true;
        playback.recovery = Some(CefRecovery::retryable_fixture());
        for failure in 1..MAX_FAILURES {
            assert!(
                playback
                    .service_recovery(RelaunchPolicy::RetryWithBackoff)
                    .expect("within the limit")
            );
            assert!(playback.restarts.scheduled(), "the retry waits");
            assert_eq!(playback.restarts.budget.failures, failure);
            assert!(
                playback
                    .service_recovery(RelaunchPolicy::RetryWithBackoff)
                    .expect("retry not yet due")
            );
            assert_eq!(playback.restarts.budget.failures, failure);
            // The retry was taken and the relaunch failed again.
            playback.restarts.due = None;
        }
        let error = playback
            .service_recovery(RelaunchPolicy::RetryWithBackoff)
            .expect_err("the relaunch failure past the limit is fatal");
        assert!(
            format!("{error:#}").contains("restart limit exhausted"),
            "{error:#}"
        );
    }

    /// A resize while the browser recovers keeps the page: the page records
    /// the viewport for the recreated instance and has no view meanwhile.
    #[test]
    fn resize_during_recovery_keeps_the_page_number_and_records_the_viewport() {
        let (mut playback, page) = super::diagnostic_tests::empty_playback();
        playback.session = Some(CefInstance::recoverable_fixture(
            wlr_web::CefRecoveryReason::ProcessExited,
        ));
        playback
            .request_recovery(wlr_web::WebError::Stopped)
            .unwrap();

        let viewport = CefViewport::new([4, 4], 120).unwrap();
        assert!(playback.resize_scaled(&page, viewport).unwrap());

        assert_eq!(playback.page_ids().collect::<Vec<_>>(), [&page]);
        let entry = playback.pages.get(page.number()).unwrap();
        assert_eq!(entry.viewport, viewport);
        assert!(entry.view.is_none());
    }

    /// Recovery reopens the page on the recreated browser: the page keeps its
    /// number and the viewport it got while the browser recovered, its view
    /// becomes the first view of the new instance, the helper receives that
    /// viewport, and the page takes the generation of the new view.
    #[test]
    fn recovery_reopens_the_page_on_the_recreated_browser() {
        let (mut playback, page) = super::diagnostic_tests::empty_playback();
        playback.session = Some(CefInstance::recoverable_fixture(
            wlr_web::CefRecoveryReason::ProcessExited,
        ));
        playback
            .request_recovery(wlr_web::WebError::Stopped)
            .unwrap();
        let viewport = CefViewport::new([4, 4], 120).unwrap();
        assert!(playback.resize_scaled(&page, viewport).unwrap());
        // The restart came due and the relaunch succeeded.
        let (recovery, mut helper) =
            CefRecovery::relaunched_fixture(&mut playback.session).unwrap();
        playback.recovery = Some(recovery);

        playback.update().unwrap();

        assert!(!playback.recovery_requested);
        assert_eq!(playback.page_ids().collect::<Vec<_>>(), [&page]);
        let entry = playback.pages.get(page.number()).unwrap();
        assert_eq!(entry.viewport, viewport);
        let view = entry.bound_view().unwrap();
        assert_eq!(view.view, CefViewId::FIRST);
        assert!(view.staged.is_none() && view.uploaded.is_none());
        let session = playback.session.as_ref().unwrap();
        assert_eq!(session.epoch(), 1);
        assert_eq!(
            view.generation,
            session.view(CefViewId::FIRST).unwrap().generation()
        );
        assert_eq!(
            view.generation,
            (1 << 32) | 2,
            "the first resize of the epoch-1 view"
        );
        assert_eq!(
            helper.next_viewport(Duration::from_secs(5)).unwrap(),
            (CefViewId::FIRST, viewport, view.generation)
        );
        playback.stop().unwrap();
    }

    #[test]
    fn paint_rate_is_the_nearest_rate_a_browser_accepts() {
        for (interval, rate) in [
            (Duration::from_secs_f64(1.0 / 60.0), 60),
            (Duration::from_secs_f64(1.0 / 59.94), 60),
            (Duration::from_secs_f64(1.0 / 143.856), 144),
            (Duration::from_secs_f64(1.0 / 239.913), 240),
            (Duration::from_secs_f64(1.0 / 480.0), 240),
            (Duration::from_secs(5), 1),
            (Duration::ZERO, 240),
        ] {
            assert_eq!(PaintRate::of(interval), rate, "{interval:?}");
        }
    }

    /// The browser is told the rate of the fastest output, again only when it
    /// changes, and a relaunched browser is told it anew.
    #[test]
    fn browser_follows_the_frame_interval_across_a_relaunch() {
        let (mut playback, _page) = super::diagnostic_tests::empty_playback();
        playback.session = Some(CefInstance::recoverable_fixture(
            wlr_web::CefRecoveryReason::ProcessExited,
        ));
        let at = |rate: f64| Duration::from_secs_f64(1.0 / rate);
        let timeout = Duration::from_secs(5);
        playback.set_frame_interval(at(180.0));
        playback
            .request_recovery(wlr_web::WebError::Stopped)
            .unwrap();
        let (recovery, mut helper) =
            CefRecovery::relaunched_fixture(&mut playback.session).unwrap();
        playback.recovery = Some(recovery);
        playback.update().unwrap();
        assert_eq!(helper.next_paint_rate(timeout).unwrap(), 180);

        playback.set_frame_interval(at(180.0));
        assert_eq!(playback.paint_rate.unsent(), None, "nothing changed");
        playback.set_frame_interval(at(20.0));
        playback.update().unwrap();
        assert_eq!(helper.next_paint_rate(timeout).unwrap(), 20);

        helper.crash(playback.session.as_mut().unwrap()).unwrap();
        let deadline = Instant::now() + timeout;
        while !playback.recovery_requested {
            assert!(Instant::now() < deadline, "the failure is noticed");
            playback.update().unwrap();
            std::thread::sleep(Duration::from_millis(2));
        }
        let (recovery, mut helper) =
            CefRecovery::relaunched_fixture(&mut playback.session).unwrap();
        playback.recovery = Some(recovery);
        playback.update().unwrap();
        assert_eq!(helper.next_paint_rate(timeout).unwrap(), 20);
        playback.stop().unwrap();
    }

    /// Recovery brings every page back under its number: the first on the
    /// first view of the recreated instance, the next on a view created for
    /// it, each with its new view's generation and nothing staged. A failure
    /// of the two live pages detaches both, and the next recovery brings them
    /// back on new views again.
    #[test]
    fn recovery_restores_every_page_under_its_number() {
        let (mut playback, first) = super::diagnostic_tests::empty_playback();
        playback.session = Some(CefInstance::recoverable_fixture(
            wlr_web::CefRecoveryReason::ProcessExited,
        ));
        // Opened on the stopped browser: it waits for the recreated one.
        let second = playback
            .open_page(CefViewport::new([8, 4], 240).unwrap())
            .unwrap();
        let mut previous = None;
        for epoch in 1..=2 {
            assert!(playback.recovery_requested);
            assert!(
                playback.pages.iter().all(|page| page.view.is_none()),
                "a failed browser leaves no page a view"
            );
            // The restart came due and the relaunch succeeded.
            let (recovery, helper) =
                CefRecovery::relaunched_fixture(&mut playback.session).unwrap();
            playback.recovery = Some(recovery);

            playback.update().unwrap();

            assert!(!playback.recovery_requested);
            assert_eq!(playback.page_ids().collect::<Vec<_>>(), [&first, &second]);
            let session = playback.session.as_ref().unwrap();
            assert_eq!(session.epoch(), epoch);
            let views = [&first, &second].map(|page| {
                let view = playback
                    .pages
                    .get(page.number())
                    .unwrap()
                    .bound_view()
                    .unwrap();
                assert!(view.staged.is_none() && view.uploaded.is_none());
                assert_eq!(
                    view.generation,
                    session.view(view.view).unwrap().generation(),
                    "{page} has its new view's generation"
                );
                assert_eq!(view.generation >> 32, epoch, "{page}");
                (view.view, view.generation)
            });
            assert_eq!(views[0].0, CefViewId::FIRST);
            assert_eq!(views[1].0, CefViewId::FIRST.next().unwrap());
            assert_ne!(previous, Some(views), "new views, new generations");
            previous = Some(views);
            if epoch == 2 {
                break;
            }
            // The browser crashes.
            helper.crash(playback.session.as_mut().unwrap()).unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            while !playback.recovery_requested {
                assert!(Instant::now() < deadline, "the failure is noticed");
                playback.update().unwrap();
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        playback.stop().unwrap();
    }

    /// A page opened on a stopped browser waits for its recovery: the open
    /// succeeds, recovery is requested and the page is open without a view.
    #[test]
    fn open_page_on_a_stopped_instance_waits_for_recovery() {
        let (mut playback, first) = super::diagnostic_tests::empty_playback();
        playback.session = Some(CefInstance::recoverable_fixture(
            wlr_web::CefRecoveryReason::ProcessExited,
        ));

        let page = playback
            .open_page(CefViewport::new([96, 64], 240).unwrap())
            .unwrap();

        assert!(playback.recovery_requested);
        assert!(playback.restarts.scheduled(), "recreation waits");
        assert_eq!(playback.page_ids().collect::<Vec<_>>(), [&first, &page]);
        assert!(playback.pages.get(page.number()).unwrap().view.is_none());
    }

    /// A page closed while the browser recovers is only no longer wanted;
    /// the last page does not close and comes back to the caller.
    #[test]
    fn a_page_closes_during_recovery_but_the_last_one_does_not() {
        let (mut playback, first) = super::diagnostic_tests::empty_playback();
        playback.session = Some(CefInstance::recoverable_fixture(
            wlr_web::CefRecoveryReason::ProcessExited,
        ));
        let second = playback
            .open_page(CefViewport::new([96, 64], 240).unwrap())
            .unwrap();

        playback.close_page(first).unwrap();
        let refused = playback.close_page(second).unwrap_err();

        assert!(
            format!("{:#}", refused.error).contains("the last page closes with the playback"),
            "{:#}",
            refused.error
        );
        assert_eq!(playback.page_ids().collect::<Vec<_>>(), [&refused.page]);
        assert_eq!(
            playback.pages.restore_plan().first,
            (
                refused.page.number(),
                CefViewport::new([96, 64], 240).unwrap()
            )
        );
    }

    /// Two pages of one browser each paint their own physical viewport on the
    /// CPU frame path; after the second closes, the first goes on painting.
    #[test]
    #[ignore = "requires explicit CEF158 helper/runtime and an isolated scope"]
    fn a_second_page_paints_its_own_viewport_and_closes() -> Result<()> {
        let helper = std::env::var_os("WLR_CEF_HELPER").context("WLR_CEF_HELPER required")?;
        let runtime = std::env::var_os("WLR_CEF_RUNTIME").context("WLR_CEF_RUNTIME required")?;
        let config = CefConfig::new(Path::new(&helper), Path::new(&runtime))?
            .with_timeout(Duration::from_secs(15))?;
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/web/daily-geometry");
        // The animated entry paints continuously, so a page that goes on
        // painting is observable.
        let (mut playback, first) = WebPlayback::launch(
            &config,
            WebAssets::open(&root, "animated.html")?,
            Viewport::new(128, 128)?,
        )?;
        let result = (|| -> Result<()> {
            let second_viewport = CefViewport::new([96, 64], 240)?;
            let second = playback.open_page(second_viewport)?;
            let expected = [[128, 128], second_viewport.physical_size()];
            assert_eq!(expected[1], [192, 128]);
            let mut painted = [false; 2];
            let deadline = Instant::now() + Duration::from_secs(10);
            while painted != [true; 2] {
                anyhow::ensure!(
                    Instant::now() < deadline,
                    "pages painted their viewports within 10 s: {painted:?}"
                );
                playback.update()?;
                anyhow::ensure!(!playback.recovery_requested, "the browser failed");
                for (index, page) in [&first, &second].into_iter().enumerate() {
                    if let Some(paint) = playback.take_frame(page)? {
                        let size = [paint.width, paint.height];
                        playback.recycle_paint(paint)?;
                        anyhow::ensure!(size == expected[index], "{page} painted {size:?}");
                        painted[index] = true;
                    }
                }
                std::thread::sleep(Duration::from_millis(2));
            }

            playback.close_page(second)?;

            assert_eq!(playback.page_ids().collect::<Vec<_>>(), [&first]);
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                anyhow::ensure!(
                    Instant::now() < deadline,
                    "the first page painted within 10 s of the close"
                );
                playback.update()?;
                anyhow::ensure!(!playback.recovery_requested, "the browser failed");
                if let Some(paint) = playback.take_frame(&first)? {
                    let size = [paint.width, paint.height];
                    playback.recycle_paint(paint)?;
                    anyhow::ensure!(size == expected[0], "{first} painted {size:?}");
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        })();
        finish(result, playback.stop())
    }

    #[test]
    fn capture_cpu_relaunch_failure_does_not_schedule_another_launch() {
        let (mut playback, _page) = super::diagnostic_tests::empty_playback();
        playback.recovery_requested = true;
        playback.recovery = Some(CefRecovery::retryable_fixture());

        let error = playback
            .service_recovery(RelaunchPolicy::SingleAttempt)
            .expect_err("capture gets one CPU relaunch attempt");
        assert!(error.to_string().contains("fixture relaunch failure"));
        assert!(!playback.restarts.scheduled());
    }
    #[test]
    fn qualifying_staged_capture_survives_incoming_draw_until_take_and_first_submit() {
        let identity = [1_u64, 2, 3, 4, 5];
        let capture = Some((identity, 9, 700_u64));
        assert!(retain_activation_paint(capture, capture, None));
        assert!(!retain_activation_paint(None, capture, None));
        assert!(!retain_activation_paint(capture, None, None));
        assert!(!retain_activation_paint(capture, capture, Some(700)));
        assert!(!retain_activation_paint(
            capture,
            Some((identity, 9, 701)),
            None
        ));
        assert!(!retain_activation_paint(
            capture,
            Some(([9; 5], 9, 700)),
            None
        ));
        assert!(!retain_activation_paint(
            capture,
            Some((identity, 10, 700)),
            None
        ));
    }

    #[test]
    fn timing_separates_long_gaps_and_never_diffs_source_pts_across_generations() {
        let now = Instant::now();
        let mut trace = WebTrace::new(now);
        let mut frame = OwnedPaint {
            width: 1,
            height: 1,
            stride: 4,
            pixels: vec![0; 4].into(),
            timestamp: Duration::from_secs(1),
            sequence: 1,
            generation: 1,
        };
        trace.accepted(&frame, false, now);
        trace.uploaded(
            &frame,
            4,
            Duration::from_millis(2),
            now + Duration::from_millis(4),
        );
        frame.sequence += 1;
        frame.timestamp += Duration::from_millis(33);
        trace.accepted(&frame, false, now + Duration::from_millis(34));
        trace.uploaded(
            &frame,
            1,
            Duration::from_millis(3),
            now + Duration::from_millis(50),
        );
        assert_eq!(trace.source_gaps.total_us, 33000);
        assert_eq!(trace.upload_source_gaps.total_us, 33000);
        assert_eq!(trace.staged_age.total_us, 20000);
        assert_eq!(trace.upload_work.total_us, 5000);
        assert_eq!((trace.upload_bytes, trace.full_uploads), (5, 1));
        frame.generation = 2;
        frame.sequence = 1;
        frame.timestamp = Duration::from_secs(9);
        trace.accepted(&frame, false, now + Duration::from_secs(1));
        trace.uploaded(&frame, 4, Duration::ZERO, now + Duration::from_secs(1));
        trace.epoch += 1;
        frame.timestamp = Duration::ZERO;
        trace.accepted(&frame, false, now + Duration::from_secs(2));
        trace.uploaded(&frame, 4, Duration::ZERO, now + Duration::from_secs(2));
        assert_eq!(trace.source_gaps.total_us, 33000);
        assert_eq!(trace.upload_source_gaps.total_us, 33000);
        assert_eq!(
            trace.arrival_gaps.counts[9], 2,
            "long gaps are retained outside SHORT<=100ms subset"
        );
    }
    #[test]
    fn trace_counts_distinct_paints_and_unread_replacements_across_epochs() {
        let now = Instant::now();
        let mut trace = WebTrace::new(now);
        let mut paint = OwnedPaint {
            width: 1,
            height: 1,
            stride: 4,
            pixels: vec![0; 4].into(),
            timestamp: Duration::ZERO,
            sequence: 1,
            generation: 1,
        };
        trace.accepted(&paint, false, now);
        trace.accepted(&paint, true, now + Duration::from_secs(1));
        assert_eq!((trace.paints, trace.replacements, trace.uploads), (1, 0, 0));
        paint.sequence = 4;
        trace.accepted(&paint, true, now + Duration::from_secs(2));
        assert_eq!((trace.paints, trace.replacements), (2, 1));
        assert_eq!(trace.max_paint_gap, Duration::from_secs(2));
        trace.epoch += 1;
        paint.sequence = 1;
        trace.accepted(&paint, false, now + Duration::from_secs(7));
        assert_eq!(trace.paints, 3);
        assert_eq!(trace.skipped_sequences, 2, "no cross-epoch sequence gap");
        assert_eq!(trace.latest_gap, Duration::from_secs(5));
        assert_eq!(trace.max_paint_gap, Duration::from_secs(5));
        assert_eq!(
            trace.uploads, 0,
            "accepted delivery never implies GPU upload"
        );
    }

    #[test]
    fn startup_mute_policy_preserves_explicit_monitor_and_silent_commands_have_neither() {
        let options = crate::audio::AudioOptions {
            volume: 50,
            mute: true,
            source: Some("default-monitor".to_owned()),
            ..Default::default()
        };
        let policy = WebAudioPolicy::new(&options, "preview", 50);
        assert_eq!(policy.volume, 0);
        assert_eq!(policy.source, Some("default-monitor"));
        for command in ["inspect", "capture"] {
            let policy = WebAudioPolicy::new(&options, command, 50);
            assert_eq!(policy.volume, 0);
            assert!(policy.source.is_none());
        }
    }
    #[test]
    fn concrete_audio_modes_choose_pipe_safe_cadence_without_changing_defaults() {
        assert_eq!(
            audio_update_interval(false, false, false),
            Duration::from_millis(100)
        );
        assert_eq!(
            audio_update_interval(false, false, true),
            Duration::from_millis(34)
        );
        assert_eq!(
            audio_update_interval(false, true, false),
            Duration::from_millis(8)
        );
        assert_eq!(
            audio_update_interval(false, true, true),
            Duration::from_millis(8)
        );
        assert_eq!(
            audio_update_interval(true, true, true),
            Duration::from_millis(1)
        );
        assert_eq!(
            audio_update_interval(true, false, false),
            Duration::from_millis(1)
        );
    }
    #[test]
    fn spectrum_retries_preserve_time_and_expiry_clears_once_without_generation_reversal() {
        let now = Instant::now();
        let mut forwarding = SpectrumForwarding::default();
        let mut snapshot = SpectrumSnapshot::zero(SpectrumState::Fresh, 7);
        snapshot.sequence = 4;
        snapshot.captured_at = Some(now);
        snapshot.left[0] = 0.75;
        let mut states = Vec::new();
        let mut times = Vec::new();
        for (delay, accepted) in [
            (0, false),
            (100, false),
            (200, true),
            (220, true),
            (251, true),
            (300, true),
        ] {
            forwarding
                .deliver(snapshot, now + Duration::from_millis(delay), |event| {
                    match event {
                        SpectrumEvent::State(state, generation) => states.push((state, generation)),
                        SpectrumEvent::Values(values, generation, captured_at) => {
                            assert_eq!(values[0], 0.75);
                            assert_eq!(generation, 7);
                            times.push(captured_at);
                        }
                    }
                    Ok(accepted)
                })
                .unwrap();
        }
        assert_eq!(
            times,
            vec![now; 3],
            "retry does not refresh capture time; accepted sequence not repeated"
        );
        assert_eq!(
            states,
            vec![(AudioState::Running, 7), (AudioState::Paused, 7)]
        );
        forwarding
            .deliver(
                SpectrumSnapshot::zero(SpectrumState::Unavailable, 8),
                now,
                |event| {
                    assert!(matches!(event, SpectrumEvent::State(AudioState::Paused, 8)));
                    Ok(true)
                },
            )
            .unwrap();
        forwarding
            .deliver(snapshot, now, |_| {
                panic!("old generation must not revert monitor state")
            })
            .unwrap();
        snapshot.generation = 8;
        forwarding
            .deliver(snapshot, now, |event| {
                if let SpectrumEvent::State(state, generation) = event {
                    assert_eq!((state, generation), (AudioState::Running, 8));
                }
                Ok(true)
            })
            .unwrap();
        forwarding
            .deliver(
                SpectrumSnapshot::zero(SpectrumState::Stopped, 8),
                now,
                |event| {
                    assert!(matches!(event, SpectrumEvent::State(AudioState::Paused, 8)));
                    Ok(true)
                },
            )
            .unwrap();
    }
    #[test]
    fn cef_fractional_source_extent_is_independent_of_nearest_native_buffer() {
        let size = wlr_platform::SurfaceSize {
            physical: wlr_platform::PhysicalSize {
                width: 876,
                height: 629,
            },
            css_size: [701, 503],
            scale120: 150,
        };
        let viewport = surface_viewport(size).unwrap();
        assert_eq!(viewport.css_size(), [701, 503]);
        assert_eq!(viewport.physical_size(), [877, 629]);
        let edp = surface_viewport(wlr_platform::SurfaceSize {
            physical: wlr_platform::PhysicalSize {
                width: 2880,
                height: 1800,
            },
            css_size: [2304, 1440],
            scale120: 150,
        })
        .unwrap();
        assert_eq!(edp.physical_size(), [2880, 1800]);
        assert!(matches!(
            lifetime("background", Duration::ZERO),
            CefLifetime::Continuous
        ));
        assert!(
            matches!(lifetime("preview", Duration::ZERO),CefLifetime::Bounded(duration) if duration==Duration::from_secs(33))
        );
        assert!(
            matches!(lifetime("capture", Duration::ZERO),CefLifetime::Bounded(duration) if duration==Duration::from_secs(33))
        );
        assert!(
            matches!(lifetime("capture", Duration::from_secs(30)),CefLifetime::Bounded(duration) if duration==Duration::from_secs(63))
        );
    }
    #[test]
    fn mirror_background_is_a_continuous_web_run() {
        assert!(matches!(
            lifetime("mirror-background", Duration::ZERO),
            CefLifetime::Continuous
        ));
        let helper = Some(Path::new("not-opened"));
        validate_request("mirror-background", 0., 3600., false, helper, helper, None)
            .expect("an hour-long Shared background");
    }
    #[test]
    fn web_requests_keep_capture_preview_bounded_and_require_named_background() {
        let helper = Some(Path::new("not-opened"));
        for (command, time, duration, forever, output) in [
            ("background", 0., 1., true, None),
            ("background", 0., 1., false, Some("")),
            ("preview", 0., 21., false, None),
            ("capture", -1., 1., false, None),
            ("capture", f64::NAN, 1., false, None),
            ("capture", 120.5, 1., false, None),
            ("preview", 2.5, 1., false, None),
            ("preview", 0., 1., true, None),
            ("background", 0., f64::NAN, false, Some("DP-1")),
        ] {
            assert!(
                validate_request(command, time, duration, forever, helper, helper, output).is_err()
            );
        }
        assert!(validate_request("capture", 0., 1., false, None, None, None).is_err());
        for time in [0., 2.5, 30., 120.] {
            validate_request("capture", time, 1., false, helper, helper, None).unwrap();
        }
        assert_eq!(capture_settle(2.5).unwrap(), Duration::from_millis(2500));
        validate_request("preview", 0., 20., false, helper, helper, None).unwrap();
        validate_request("background", 0., 3600., false, helper, helper, Some("DP-1")).unwrap();
        validate_request(
            "background",
            0.,
            f64::NAN,
            true,
            helper,
            helper,
            Some("DP-1"),
        )
        .unwrap();
    }
    #[test]
    fn web_forever_uses_actual_platform_background_lifecycle_without_run_deadline() {
        let options = run_options(
            "background",
            [128, 128],
            f64::NAN,
            true,
            Some("DP-1".to_owned()),
            30,
        )
        .unwrap();
        assert!(options.duration.is_none());
        assert!(
            matches!(options.mode,wlr_platform::OutputMode::Background {output} if output=="DP-1")
        );
        let bounded = run_options(
            "background",
            [128, 128],
            120.,
            false,
            Some("DP-1".to_owned()),
            30,
        )
        .unwrap();
        assert_eq!(bounded.duration, Some(Duration::from_secs(120)));
        let preview = run_options("preview", [320, 180], 20., false, None, 30).unwrap();
        assert_eq!(preview.duration, Some(Duration::from_secs(20)));
        assert!(matches!(
            preview.mode,
            wlr_platform::OutputMode::Preview {
                width: 320,
                height: 180
            }
        ));
    }
    #[test]
    fn paint_generation_dimensions_and_bgra_contract_are_explicit() {
        let viewport = CefViewport::new([2, 1], 120).unwrap();
        let mut frame = OwnedPaint {
            width: 2,
            height: 1,
            stride: 8,
            pixels: vec![0; 8].into(),
            timestamp: Duration::ZERO,
            sequence: 1,
            generation: 2,
        };
        assert!(accept_paint(&frame, viewport, 2).unwrap());
        assert!(
            !accept_paint(&frame, viewport, 3).unwrap(),
            "old generation is discarded"
        );
        assert!(
            accept_paint(&frame, viewport, 1).is_err(),
            "future generation is an error"
        );
        frame.width = 1;
        assert!(accept_paint(&frame, viewport, 2).is_err());
        frame.width = 2;
        frame.pixels = vec![0; 7].into();
        assert!(accept_paint(&frame, viewport, 2).is_err());
    }
    #[test]
    fn native_output_fits_backend_profile_without_increasing_limits() {
        let small = viewport([320, 180]).unwrap();
        assert_eq!([small.width(), small.height()], [320, 180]);
        let portrait = viewport([1418, 1710]).unwrap();
        assert!(portrait.width() < 1418 && portrait.height() < 1710);
        assert!(
            (portrait.width() as f64 / portrait.height() as f64 - 1418. / 1710.).abs()
                < 1. / portrait.height() as f64
        );
        assert!(viewport([0, 720]).is_err());
        assert!(viewport([16384, 16384]).is_err());
    }
    #[test]
    fn cleanup_failure_is_reported_and_retains_primary_source() {
        let error = finish::<()>(
            Err(anyhow::anyhow!("paint failed")),
            Err(anyhow::anyhow!("reap failed").context("stopping owned browser")),
        )
        .unwrap_err();
        assert!(error.to_string().contains("paint failed"));
        assert!(error.to_string().contains("reap failed"));
        assert!(finish(Ok(()), Err(anyhow::anyhow!("reap failed"))).is_err());
    }
}

#[cfg(test)]
#[path = "web_audio_tests.rs"]
mod audio_tests;

#[cfg(test)]
#[path = "web_codec_tests.rs"]
mod codec_tests;

#[cfg(test)]
#[path = "web_route_tests.rs"]
mod route_tests;

#[cfg(test)]
#[path = "web_diagnostics_tests.rs"]
mod diagnostic_tests;
