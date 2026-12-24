use std::ffi::{CStr, CString};
use std::fs::File;
use std::io::{ErrorKind, Read, Write};
use std::mem;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr;
use std::sync::atomic::{
    AtomicBool, AtomicI32, AtomicPtr, AtomicU32, AtomicU64, AtomicUsize, Ordering,
};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use rustix::fs::OFlags;
use rustix::io::FdFlags;

use super::generated::*;
use super::navigation::Navigation;
use super::page_duty::{Debt, Owed, Page, PageDuty};
use super::readiness::{Readiness, Tick};
use super::refs::Ref;
use crate::WebError;
use crate::cef_damage::Damage;
use crate::cef_frames::{GpuPaint, Pixels};
use crate::cef_gpu_frames::{self, CopyFault, CopyOutcome, FrameModifiers, RejectReason, Request};
use crate::cef_http::AssetServer;
use crate::cef_ipc::{self, Header, InstanceControl, MAX_FRAME_BYTES, Route, ViewControl};
use crate::cef_metrics::{UiPhase, UiPhases};
use crate::cef_pcm::{PcmFault, Pushed};
use crate::cef_wayland::WaylandStub;

#[derive(Debug)]
struct SpectrumBridge {
    levels: [f32; 128],
    generation: u64,
    deadline: u64,
    available: bool,
    dirty: bool,
    page: Option<(i32, i32)>,
    serial: u64,
    inflight: Option<u64>,
    /// Blocks the page has answered.
    answers: u64,
    last_sent: Instant,
    trace: Option<SpectrumTrace>,
    release_reported: bool,
    test_old_page: Option<(i32, i32)>,
    test_replayed: bool,
    /// Trusted test handles of this view's bridge, from launch arguments.
    test_delay: i32,
    test_sequence: u64,
    test_reload: bool,
}

/// Trusted audio scheduling test handles every view's spectrum bridge starts with.
#[derive(Clone, Copy, Debug, Default)]
struct AudioTest {
    delay: i32,
    reload: bool,
}

/// `WLAS` levels; the instance keeps the latest for views created after them.
#[derive(Clone, Copy, Debug)]
struct SpectrumLevels {
    generation: u64,
    levels: [f32; 128],
    deadline: u64,
    available: bool,
}

impl SpectrumBridge {
    /// Takes `levels` unless the bridge already holds a newer generation.
    fn offer(&mut self, levels: &SpectrumLevels) {
        if levels.generation >= self.generation {
            self.generation = levels.generation;
            self.levels = levels.levels;
            self.deadline = levels.deadline;
            self.available = levels.available;
            self.dirty = true;
        }
    }
    fn release_page(&mut self, page: (i32, i32)) -> bool {
        if self.page != Some(page) {
            return false;
        }
        self.page = None;
        self.reset_inflight();
        self.available = false;
        self.deadline = 0;
        self.dirty = true;
        true
    }
    fn reset_inflight(&mut self) {
        self.inflight = None;
        self.trace = None;
    }
    /// The answers so far while the page owes one.
    fn owes(&self) -> Option<u64> {
        self.inflight.map(|_| self.answers)
    }
    fn acknowledge(&mut self, page: (i32, i32), serial: u64, now: Option<Instant>) -> bool {
        if self.page != Some(page) || self.inflight != Some(serial) {
            return false;
        }
        if let (Some(trace), Some(now)) = (self.trace.as_mut(), now) {
            trace.ack_received = Some(now.saturating_duration_since(trace.started));
        }
        self.inflight = None;
        self.answers += 1;
        true
    }
    fn new(test: AudioTest) -> Self {
        Self {
            levels: [0.0; 128],
            generation: 0,
            deadline: 0,
            available: false,
            dirty: true,
            page: None,
            serial: 0,
            inflight: None,
            answers: 0,
            last_sent: Instant::now(),
            trace: None,
            release_reported: false,
            test_old_page: None,
            test_replayed: false,
            test_delay: test.delay,
            test_sequence: 0,
            test_reload: test.reload,
        }
    }
}

const HASH: &str = "5b7c2284ed2542cf6212981d62ca9122fb2a4e88";
const COMMIT: &str = "89004482e7003e635a6178275ac8c294c1512103";
/// `cef_version_info` of the one admitted build: CEF major, minor, patch and
/// commit number, then Chromium major, minor, build and patch.
const VERSION: [i32; 8] = [158, 0, 7, 3749, 158, 0, 8127, 108];
const CALLBACK_DRAIN_TIMEOUT: Duration = Duration::from_millis(10);

// Aborting on unwind is intentional: CEF may retain callbacks/native threads. This
// guard must outlive every post-initialize stack value and prevent Library::drop
// until the explicit main-thread shutdown has completed.
struct InitializedLifetime {
    armed: bool,
}
impl Drop for InitializedLifetime {
    fn drop(&mut self) {
        if self.armed {
            abort_with_diagnostics(super::diagnostic::DRAIN_TIMEOUT);
        }
    }
}
struct UnloadSentinel {
    enabled: bool,
}
impl Drop for UnloadSentinel {
    fn drop(&mut self) {
        if self.enabled {
            diagnostic(format_args!("CEF158: library-unload sentinel dropped"));
        }
    }
}

fn diagnostic(arguments: std::fmt::Arguments<'_>) {
    super::diagnostic::record(arguments);
}

fn abort_with_diagnostics(timeout: Duration) -> ! {
    super::diagnostic::drain_before_exit(timeout);
    std::process::abort();
}

/// No panic may unwind across a CEF callback. An internal callback failure kills only
/// this isolated helper; the host diagnoses exit and tears down the owned namespace.
pub(super) fn callback<T>(work: impl FnOnce() -> T) -> T {
    match catch_unwind(AssertUnwindSafe(work)) {
        Ok(result) => result,
        Err(_) => abort_with_diagnostics(CALLBACK_DRAIN_TIMEOUT),
    }
}

#[derive(Debug)]
struct Paint {
    header: Header,
    pixels: Pixels,
    force_cutoff: u64,
    document: u64,
    properties: u64,
    ready_barrier: bool,
    activation: u8,
}
impl Paint {
    fn gpu_slot(&self) -> Option<u32> {
        match &self.pixels {
            Pixels::Cpu(_) => None,
            Pixels::Gpu(gpu) => Some(gpu.slot),
        }
    }
}
#[derive(Debug)]
struct Pool {
    free: Vec<Vec<u8>>,
    gpu_free: Vec<u32>,
    gpu_extent: Option<[u32; 2]>,
    pending: Option<Paint>,
    held: Option<Paint>,
    metrics: crate::cef_metrics::PaintMetrics,
    damage: crate::cef_damage::Damage,
    force_transferred: u64,
}
impl Pool {
    /// Frees every buffer of a view whose browser has closed.
    fn release(&mut self) {
        self.free = Vec::new();
        self.pending = None;
        self.held = None;
    }

    fn paint_target(&mut self, held: bool) -> &mut Option<Paint> {
        if held {
            &mut self.held
        } else {
            &mut self.pending
        }
    }

    fn recycle(&mut self, pixels: Pixels) {
        match pixels {
            Pixels::Cpu(buffer) => self.free.push(buffer),
            Pixels::Gpu(gpu) => {
                self.gpu_free.push(gpu.slot);
            }
        }
    }
    fn take_gpu_slot(&mut self, extent: [u32; 2]) -> Option<u32> {
        // An extent change can rebuild the sink's slot textures. Wait for every
        // old lease before requesting any write of a different extent.
        if self.gpu_extent != Some(extent) {
            if self.gpu_free.len() != cef_gpu_frames::SLOTS as usize {
                return None;
            }
            self.gpu_extent = Some(extent);
        }
        self.gpu_free.pop()
    }
    fn take_publication(&mut self) -> Option<(Paint, crate::cef_damage::Damage)> {
        self.pending.take().map(|paint| {
            let cutoff = paint.force_cutoff;
            let damage = if cutoff != self.force_transferred {
                self.metrics.forced_full = self.metrics.forced_full.saturating_add(1);
                crate::cef_damage::Damage::Full
            } else {
                self.damage
            };
            // Coverage is owned by the Preparing lease until sent or terminal failure.
            // Never consume a request newer than this snapshot's capture cutoff.
            self.force_transferred = cutoff;
            self.damage = crate::cef_damage::Damage::Empty;
            (paint, damage)
        })
    }
}
/// Only helper-local arrival times; renderer execution durations remain unknown.
#[derive(Debug)]
struct SpectrumTrace {
    page: (i32, i32),
    serial: u64,
    generation: u64,
    entry: Option<(Duration, i32, bool)>,
    reject: Option<(Duration, i32, bool)>,
    started: Instant,
    dispatch: &'static str,
    send: Option<super::renderer::SendOutcome>,
    stages: [Option<Duration>; 5],
    ack_send: Option<i32>,
    ack_received: Option<Duration>,
    reported: bool,
}
impl SpectrumTrace {
    fn new(page: (i32, i32), serial: u64, generation: u64, started: Instant) -> Self {
        Self {
            page,
            serial,
            generation,
            entry: None,
            reject: None,
            started,
            dispatch: "not_attempted",
            send: None,
            stages: [None; 5],
            ack_send: None,
            ack_received: None,
            reported: false,
        }
    }
    fn entry_observation(
        &mut self,
        header: super::renderer::AudioTraceHeader,
        kind: i32,
        detail: i32,
        pid_matches: bool,
        now: Instant,
        active: bool,
    ) {
        if !active
            || header.page != self.page
            || header.serial != self.serial
            || header.generation != self.generation
        {
            return;
        }
        let value = (
            now.saturating_duration_since(self.started),
            detail,
            pid_matches,
        );
        if kind == 8 && detail > 0 && pid_matches == (detail == self.page.1) && self.entry.is_none()
        {
            self.entry = Some(value);
        }
        if kind == 9 && (1..=5).contains(&detail) && self.reject.is_none() {
            self.reject = Some(value);
        }
    }
    fn stage(
        &mut self,
        page: (i32, i32),
        serial: u64,
        kind: i32,
        outcome: i32,
        now: Instant,
        active: bool,
    ) {
        if !active || self.page != page || self.serial != serial || !(3..=7).contains(&kind) {
            return;
        }
        let slot = &mut self.stages[(kind - 3) as usize];
        if slot.is_none() {
            *slot = Some(now.saturating_duration_since(self.started));
            if kind == 7 {
                self.ack_send = Some(outcome);
            }
        }
    }
    fn fault(&mut self, now: Instant) -> Option<String> {
        if self.reported {
            return None;
        }
        self.reported = true;
        let arrivals = self.stages.map(|stage| stage.map(|age| age.as_micros()));
        let entry = self
            .entry
            .map(|(age, pid, matches)| (age.as_micros(), pid, matches));
        let reject = self
            .reject
            .map(|(age, reason, matches)| (age.as_micros(), reason, matches));
        let mut line = format!(
            "CEF audio-ticket timeout page={}:{} serial={} helper_age_us={} dispatch={} send={:?} entry_us_pid_matches={entry:?} reject_us_code_matches={reject:?} arrivals_us={arrivals:?} ack_send_code={:?} ack_recv_us={:?} order=receive,context_enter,callback_before,callback_after,ack_send clocks=helper_arrivals_only delivery=UNKNOWN",
            self.page.0,
            self.page.1,
            self.serial,
            now.saturating_duration_since(self.started).as_micros(),
            self.dispatch,
            self.send,
            self.ack_send,
            self.ack_received.map(|age| age.as_micros())
        );
        if line.len() > 480 {
            line.truncate(480);
            line.push_str(" truncated=true");
        }
        Some(line)
    }
}

#[derive(Debug)]
struct GpuCapture {
    socket: File,
    modifiers: FrameModifiers,
    fault_output: File,
    rejected: AtomicU64,
    reject_streak: Mutex<RejectStreak>,
}

const PERSISTENT_REJECT_LIMIT: u8 = 30;

#[derive(Debug, Default)]
struct RejectStreak(Option<(RejectReason, u8)>);

impl RejectStreak {
    fn reject(&mut self, reason: RejectReason) -> Option<CopyFault> {
        let (first, count) = self.0.get_or_insert((reason, 0));
        *count = count.saturating_add(1);
        (*count >= PERSISTENT_REJECT_LIMIT).then_some(CopyFault::PersistentReject(*first))
    }

    fn accept(&mut self) {
        self.0 = None;
    }
}

impl GpuCapture {
    fn reject(&self, reason: RejectReason) {
        self.rejected.fetch_add(1, Ordering::Relaxed);
        let fault = self
            .reject_streak
            .lock()
            .expect("CEF GPU reject streak mutex poisoned")
            .reject(reason);
        if let Some(fault) = fault {
            self.fail(fault);
        }
    }

    fn accept(&self) {
        self.reject_streak
            .lock()
            .expect("CEF GPU reject streak mutex poisoned")
            .accept();
    }

    fn fail(&self, fault: CopyFault) -> ! {
        fail_gpu_path(&self.fault_output, fault)
    }
}

fn fail_gpu_path(output: &File, fault: CopyFault) -> ! {
    let exit_code = if let Some(sequence) = fault.encode() {
        let status = Header {
            kind: crate::cef_ipc::Kind::GpuFault,
            generation: 0,
            sequence,
            nanos: 0,
            width: 0,
            height: 0,
            payload: 0,
        }
        .encode();
        // fd4 is nonblocking. One atomic write can be dropped if the pipe is full.
        let _ = rustix::io::write(output, &status);
        cef_gpu_frames::FAILURE_EXIT_CODE
    } else {
        cef_gpu_frames::PROTOCOL_EXIT_CODE
    };
    unsafe extern "C" {
        fn _exit(status: std::ffi::c_int) -> !;
    }
    super::diagnostic::drain_before_exit(CALLBACK_DRAIN_TIMEOUT);
    // SAFETY: _exit takes a process status and never returns or runs CEF's
    // atexit handlers. No GPU source lease is released back to CEF on failure.
    unsafe { _exit(i32::from(exit_code)) }
}

/// State that exists once per helper process and outlives every browser view.
#[derive(Debug)]
struct Process {
    gpu_capture: Option<GpuCapture>,
    wayland: Option<WaylandStub>,
    transfer_trace: bool,
    /// Frames per second every browser paints at most: the launch argument until the
    /// host sends `WLFR`. Changed on the UI thread only.
    paint_rate: AtomicU32,
    free_string: unsafe extern "C" fn(cef_string_userfree_utf16_t),
    stopping: AtomicBool,
    started: Instant,
    audio: Audio,
    /// One for all views: they show one project.
    problems: Mutex<super::page_problems::PageProblems>,
}
impl Process {
    fn problems(&self) -> MutexGuard<'_, super::page_problems::PageProblems> {
        self.problems
            .lock()
            .unwrap_or_else(|_| std::process::abort())
    }
}

/// The process PCM channel with its epoch, position, sounding view and fault accounting.
#[derive(Debug)]
struct Audio {
    mailbox: crate::cef_pcm::PcmMailbox,
    // Lock order: edge -> PcmMailbox producer. No native calls or I/O while held.
    // Couples gate observation, source position, mailbox epoch, sounding view and
    // frame commit.
    edge: Mutex<()>,
    generation: AtomicU64,
    frames: AtomicU64,
    packet_frames: AtomicI32,
    /// Number of the one view whose PCM enters the channel; only the turn changes it,
    /// under `edge`.
    sounding: AtomicU32,
    fault: AtomicU32,
    /// Finite samples clamped into [-1, 1]; reported, never a fault.
    clamped: AtomicU64,
    /// Frames dropped because the loop fell behind the sound; reported, never a fault.
    lost: AtomicU64,
}

/// One browser with its document, geometry, frame pool and CEF handler roots.
#[derive(Debug)]
struct View {
    /// Number the host addresses this page by.
    id: crate::CefViewId,
    process: Arc<Process>,
    width: AtomicU32,
    height: AtomicU32,
    scale120: AtomicU32,
    generation: AtomicU64,
    sequence: AtomicU64,
    paint_extent: AtomicU64,
    paint_callbacks: AtomicU64,
    paint_lock_drop: AtomicU64,
    paint_no_buffer: AtomicU64,
    force_full: AtomicU64,
    browser: AtomicPtr<cef_browser_t>,
    render: AtomicPtr<cef_render_handler_t>,
    life: AtomicPtr<cef_life_span_handler_t>,
    load: AtomicPtr<cef_load_handler_t>,
    request: AtomicPtr<cef_request_handler_t>,
    observer: AtomicPtr<cef_dev_tools_message_observer_t>,
    display: AtomicPtr<cef_display_handler_t>,
    /// A main document began here before: the next one takes its place.
    had_document: AtomicBool,
    readiness: Mutex<Readiness>,
    /// When the page must be shown, unless the host judges that.
    start_deadline: Option<Duration>,
    startup_cutoff: AtomicU64,
    document_ready: AtomicBool,
    document_revision: AtomicU64,
    property_revision: AtomicU64,
    property_fence: AtomicBool,
    properties: Mutex<crate::cef_property_state::Properties>,
    general: Mutex<crate::cef_general::General>,
    media: Mutex<crate::cef_media_state::Browser>,
    activation: Mutex<super::activation::ActivationCapture>,
    activity: Mutex<super::activity::Activity>,
    activity_gate: AtomicBool,
    target_url: String,
    navigation: Mutex<Navigation>,
    document_response: Mutex<Option<crate::cef_http::DocumentResponse>>,
    closed: AtomicBool,
    /// Why this view's renderer is of no more use, found first outside a stop
    /// (`None`: CEF gave a number it does not define); the turn reports it and stops
    /// the instance.
    renderer_terminated: OnceLock<Option<cef_ipc::RendererTermination>>,
    /// The page lost its WebGL context and does not restore it; not reported yet.
    graphics_lost: AtomicBool,
    pool: Mutex<Pool>,
    spectrum: Mutex<SpectrumBridge>,
    audio_handler: AtomicPtr<cef_audio_handler_t>,
    /// This browser's audio stream started and has not stopped; changed under
    /// `Audio::edge`.
    audio_stream: AtomicBool,
    #[cfg(debug_assertions)]
    readiness_fault: ReadinessFault,
}

#[cfg(debug_assertions)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReadinessFaultKind {
    None,
    NoResult,
    LateResult,
    ResizeCancel,
    NegativeResult,
}
#[cfg(debug_assertions)]
#[derive(Debug)]
struct ReadinessFault {
    kind: ReadinessFaultKind,
    old_id: AtomicI32,
    fired: AtomicBool,
    withheld: AtomicBool,
}
#[cfg(debug_assertions)]
impl ReadinessFaultKind {
    fn parse(arguments: &[String]) -> Result<Self, WebError> {
        let kind = match arguments
            .iter()
            .find_map(|arg| arg.strip_prefix("--wlr-readiness-test="))
        {
            None => ReadinessFaultKind::None,
            Some("no-result") => ReadinessFaultKind::NoResult,
            Some("late-result") => ReadinessFaultKind::LateResult,
            Some("resize-cancel") => ReadinessFaultKind::ResizeCancel,
            Some("negative-result") => ReadinessFaultKind::NegativeResult,
            Some(_) => return Err(WebError::Limit("invalid readiness test fault")),
        };
        if kind != ReadinessFaultKind::None {
            diagnostic(format_args!("CEF TEST readiness debug_fault={kind:?}"));
        }
        Ok(kind)
    }
}
#[cfg(debug_assertions)]
impl ReadinessFault {
    fn new(kind: ReadinessFaultKind) -> Self {
        Self {
            kind,
            old_id: AtomicI32::new(0),
            fired: AtomicBool::new(false),
            withheld: AtomicBool::new(false),
        }
    }
}

impl View {
    fn resize_view(&self, viewport: crate::CefViewport, generation: u64) {
        let [width, height] = viewport.css_size();
        self.width.store(width, Ordering::Release);
        self.height.store(height, Ordering::Release);
        self.scale120.store(viewport.scale120(), Ordering::Release);
        self.generation.store(generation, Ordering::Release);
        self.document_ready.store(false, Ordering::Release);
        // Queue the display update before arming captures for the new generation.
        // Only the view whose size changed the output retries a capture of the old size.
        let output_changed = self
            .process
            .wayland
            .as_ref()
            .is_some_and(|stub| stub.set_view(self.id, viewport.physical_size()));
        self.readiness
            .lock()
            .unwrap_or_else(|_| std::process::abort())
            .resize(generation, super::readiness::now(), output_changed);
        clear_pending_paints(self);
    }

    fn paint_viewport(&self) -> Option<crate::CefViewport> {
        crate::CefViewport::new(
            [
                self.width.load(Ordering::Acquire),
                self.height.load(Ordering::Acquire),
            ],
            self.scale120.load(Ordering::Acquire),
        )
        .ok()
    }
    fn force_full(&self) {
        if self
            .force_full
            .try_update(Ordering::AcqRel, Ordering::Acquire, |value| {
                value.checked_add(1)
            })
            .is_err()
        {
            self.process.stopping.store(true, Ordering::Release);
        }
    }
}

impl Audio {
    /// The channel of a process whose first view sounds, starting after epoch `seed`.
    fn new(seed: u64) -> Self {
        Self {
            mailbox: crate::cef_pcm::PcmMailbox::new(),
            edge: Mutex::new(()),
            generation: AtomicU64::new(seed),
            frames: AtomicU64::new(0),
            packet_frames: AtomicI32::new(0),
            sounding: AtomicU32::new(crate::CefViewId::FIRST.get()),
            fault: AtomicU32::new(0),
            clamped: AtomicU64::new(0),
            lost: AtomicU64::new(0),
        }
    }

    fn lock_edge(&self) -> Result<MutexGuard<'_, ()>, WebError> {
        self.edge
            .lock()
            .map_err(|_| WebError::Limit("CEF audio edge poisoned"))
    }

    /// Whether `view` is the one whose PCM enters the channel.
    fn sounds(&self, view: crate::CefViewId) -> bool {
        self.sounding.load(Ordering::Acquire) == view.get()
    }

    fn reset_epoch(&self) -> Result<u64, WebError> {
        let edge = self.lock_edge()?;
        self.next_epoch(&edge)
    }

    /// `WLSV`: under the edge, drops the PCM the sender holds, starts a new epoch and
    /// makes `view` the sounding one. Returns the epoch its PCM starts.
    fn move_to(
        &self,
        view: crate::CefViewId,
        pcm: &mut crate::cef_pcm_wire::PcmSender,
    ) -> Result<u64, WebError> {
        let edge = self.lock_edge()?;
        pcm.clear(&self.mailbox)?;
        let epoch = self.next_epoch(&edge)?;
        self.sounding.store(view.get(), Ordering::Release);
        Ok(epoch)
    }

    /// Starts the next epoch; the caller holds `edge`.
    fn next_epoch(&self, _edge: &MutexGuard<'_, ()>) -> Result<u64, WebError> {
        let previous = self
            .generation
            .try_update(Ordering::AcqRel, Ordering::Acquire, |value| {
                (value as u32 != u32::MAX)
                    .then(|| value.checked_add(1))
                    .flatten()
            })
            .map_err(|_| WebError::Limit("activity PCM epoch exhausted"))?;
        let epoch = previous + 1;
        self.mailbox.start(epoch)?;
        self.frames.store(0, Ordering::Release);
        Ok(epoch)
    }

    /// The loop fell behind the sound by the whole queue. The backlog is dropped by
    /// starting the next epoch, whose first packet tells the host about the break; the
    /// sound goes on live once the loop has returned the old blocks. Until then the
    /// callbacks are dropped too, in the same, still empty epoch.
    fn fall_behind(
        &self,
        edge: &MutexGuard<'_, ()>,
        backlog: usize,
        dropped: usize,
    ) -> Result<(), WebError> {
        let mut lost = dropped;
        if self.frames.load(Ordering::Acquire) != 0 {
            lost += backlog;
            self.next_epoch(edge)?;
        }
        self.lost.fetch_add(lost as u64, Ordering::Relaxed);
        Ok(())
    }

    fn fail(&self, fault: PcmFault) {
        // Preserve the first failure without allocating, formatting or I/O in callbacks.
        let _ = self
            .fault
            .compare_exchange(0, fault.code(), Ordering::AcqRel, Ordering::Acquire);
    }
}

// All published API headers are immutable at stable addresses. The atomics provide
// thread-safe retain/release; callbacks borrow the Object and its View only. Arc
// keeps the view alive through independent CEF-owned handler references.
#[repr(C)]
struct Object<T> {
    api: T,
    refs: AtomicUsize,
    view: Arc<View>,
}

unsafe extern "C" fn add_ref<T>(base: *mut cef_base_ref_counted_t) {
    callback(|| {
        // SAFETY: each registered callback is monomorphized for the actual Object<T>.
        // Its repr(C) API header and that header's base both have offset zero. CEF
        // holds a live reference while retaining; no exclusive Rust borrow is made.
        let object = unsafe { &*base.cast::<Object<T>>() };
        if object.refs.fetch_add(1, Ordering::Relaxed) >= isize::MAX as usize {
            abort_with_diagnostics(CALLBACK_DRAIN_TIMEOUT);
        }
    });
}
unsafe extern "C" fn release<T>(base: *mut cef_base_ref_counted_t) -> i32 {
    callback(|| {
        // SAFETY: same live Object<T>/offset-zero CEF callback contract as add_ref.
        let object = unsafe { &*base.cast::<Object<T>>() };
        let previous = object.refs.fetch_sub(1, Ordering::AcqRel);
        if previous == 0 {
            abort_with_diagnostics(CALLBACK_DRAIN_TIMEOUT);
        }
        if previous == 1 {
            // SAFETY: the last owned reference was removed atomically. Allocation
            // originated in Box::into_raw once and no other reference can access it.
            unsafe {
                drop(Box::from_raw(base.cast::<Object<T>>()));
            }
            1
        } else {
            0
        }
    })
}
unsafe extern "C" fn has_one<T>(base: *mut cef_base_ref_counted_t) -> i32 {
    // SAFETY: registered typed callback receives a live Object<T> base, at offset zero.
    let object = unsafe { &*base.cast::<Object<T>>() };
    i32::from(object.refs.load(Ordering::Acquire) == 1)
}
unsafe extern "C" fn has_any<T>(base: *mut cef_base_ref_counted_t) -> i32 {
    // SAFETY: registered typed callback receives a live Object<T> base, at offset zero.
    let object = unsafe { &*base.cast::<Object<T>>() };
    i32::from(object.refs.load(Ordering::Acquire) > 0)
}
fn base<T>() -> cef_base_ref_counted_t {
    cef_base_ref_counted_t {
        size: mem::size_of::<T>(),
        add_ref: Some(add_ref::<T>),
        release: Some(release::<T>),
        has_one_ref: Some(has_one::<T>),
        has_at_least_one_ref: Some(has_any::<T>),
    }
}

/// The eight CEF handler roots of one view, created together and released together.
///
/// Each root starts with one Rust-owned reference held here; every client getter
/// transfers one more reference to CEF. The `View -> AtomicPtr<Object> -> Arc<View>`
/// cycle is broken only by `ReleasableRoots::release`.
struct ViewRoots {
    client: *mut Object<cef_client_t>,
    render: *mut Object<cef_render_handler_t>,
    life: *mut Object<cef_life_span_handler_t>,
    load: *mut Object<cef_load_handler_t>,
    request: *mut Object<cef_request_handler_t>,
    observer: *mut Object<cef_dev_tools_message_observer_t>,
    display: *mut Object<cef_display_handler_t>,
    audio: *mut Object<cef_audio_handler_t>,
}

impl ViewRoots {
    /// `audio` installs the audio handler: CEF then hands this browser's sound to the
    /// process PCM channel instead of playing it.
    fn new(view: &Arc<View>, accelerated: bool, audio: bool) -> Self {
        // SAFETY: CEF C structs consist solely of integers, raw pointers and nullable C
        // function pointers; all-zero is the documented default, size is then initialized.
        let mut render: cef_render_handler_t = unsafe { mem::zeroed() };
        render.base = base::<cef_render_handler_t>();
        render.get_view_rect = Some(view_rect);
        render.get_screen_info = Some(screen_info);
        render.on_paint = Some(on_paint);
        if accelerated {
            render.on_accelerated_paint = Some(on_accelerated_paint);
        }
        // SAFETY: same generated C POD/default-null validity as render above.
        let mut life: cef_life_span_handler_t = unsafe { mem::zeroed() };
        life.base = base::<cef_life_span_handler_t>();
        life.on_after_created = Some(after_created);
        life.on_before_close = Some(before_close);
        life.on_before_popup = Some(before_popup);
        // SAFETY: generated C POD load handler has valid null-function defaults.
        let mut load: cef_load_handler_t = unsafe { mem::zeroed() };
        load.base = base::<cef_load_handler_t>();
        load.on_load_start = Some(load_start);
        load.on_load_end = Some(load_end);
        load.on_loading_state_change = Some(loading_changed);
        load.on_load_error = Some(load_error);
        // SAFETY: generated request handler is C POD with nullable callbacks.
        let mut request: cef_request_handler_t = unsafe { mem::zeroed() };
        request.base = base::<cef_request_handler_t>();
        request.on_before_browse = Some(before_browse);
        request.on_open_urlfrom_tab = Some(open_url_from_tab);
        request.on_render_process_terminated = Some(render_process_terminated);
        // SAFETY: exact generated C POD callback table, nullable functions default null.
        let mut observer: cef_dev_tools_message_observer_t = unsafe { mem::zeroed() };
        observer.base = base::<cef_dev_tools_message_observer_t>();
        observer.on_dev_tools_method_result = Some(capture_result);
        // SAFETY: exact generated C POD callback table, nullable functions default null.
        let mut display: cef_display_handler_t = unsafe { mem::zeroed() };
        display.base = base::<cef_display_handler_t>();
        display.on_console_message = Some(console_message);
        // SAFETY: same generated C POD/default-null validity; omitted getters return nohandler.
        let mut client: cef_client_t = unsafe { mem::zeroed() };
        client.base = base::<cef_client_t>();
        client.get_render_handler = Some(get_render);
        client.get_life_span_handler = Some(get_life);
        client.get_load_handler = Some(get_load);
        client.get_request_handler = Some(get_request);
        client.get_display_handler = Some(get_display);
        if audio {
            client.get_audio_handler = Some(get_audio);
        }
        client.on_process_message_received = Some(renderer_message);
        // SAFETY: generated all-null audio callback table is valid before publication.
        let mut audio: cef_audio_handler_t = unsafe { mem::zeroed() };
        audio.base = base::<cef_audio_handler_t>();
        audio.get_audio_parameters = Some(audio_parameters);
        audio.on_audio_stream_started = Some(audio_started);
        audio.on_audio_stream_packet = Some(audio_packet);
        audio.on_audio_stream_stopped = Some(audio_stopped);
        audio.on_audio_stream_error = Some(audio_error);
        let audio = object(audio, Arc::clone(view));
        view.audio_handler.store(audio.cast(), Ordering::Release);
        let render = object(render, Arc::clone(view));
        let life = object(life, Arc::clone(view));
        let load = object(load, Arc::clone(view));
        let request = object(request, Arc::clone(view));
        let observer = object(observer, Arc::clone(view));
        let display = object(display, Arc::clone(view));
        let client = object(client, Arc::clone(view));
        view.render.store(render.cast(), Ordering::Release);
        view.life.store(life.cast(), Ordering::Release);
        view.load.store(load.cast(), Ordering::Release);
        view.request.store(request.cast(), Ordering::Release);
        view.observer.store(observer.cast(), Ordering::Release);
        view.display.store(display.cast(), Ordering::Release);
        Self {
            client,
            render,
            life,
            load,
            request,
            observer,
            display,
            audio,
        }
    }

    fn client(&self) -> *mut cef_client_t {
        self.client.cast()
    }

    /// Reference counts of the eight roots, ours included, the client's first.
    ///
    /// The order matters: CEF obtains new handler references only through the client's
    /// getters (the observer reference is one our code passed for a live browser). The client count is read first,
    /// with acquire ordering; if it is one, CEF holds no client and can obtain no new
    /// handler reference after that read, so handler counts of one read afterwards are
    /// final. Reading a handler before the client could miss a reference taken through
    /// the client in between.
    fn counts(&self) -> [usize; 8] {
        // SAFETY: inspect our immutable stable Rust roots, without foreign calls. Each
        // stays allocated while this owner holds its reference.
        let client = unsafe { (*self.client).refs.load(Ordering::Acquire) };
        // SAFETY: as above, read strictly after the client count.
        let handlers = unsafe {
            [
                (*self.life).refs.load(Ordering::Acquire),
                (*self.render).refs.load(Ordering::Acquire),
                (*self.load).refs.load(Ordering::Acquire),
                (*self.audio).refs.load(Ordering::Acquire),
                (*self.observer).refs.load(Ordering::Acquire),
                (*self.request).refs.load(Ordering::Acquire),
                (*self.display).refs.load(Ordering::Acquire),
            ]
        };
        [
            client,
            handlers[0],
            handlers[1],
            handlers[2],
            handlers[3],
            handlers[4],
            handlers[5],
            handlers[6],
        ]
    }

    /// Releases the roots of a closed browser once CEF holds no reference to any of
    /// them; otherwise gives them back to wait for a later turn.
    fn try_release(self) -> Option<Self> {
        if self.counts() != [1; 8] {
            return Some(self);
        }
        // SAFETY: a count of one is this owner's own reference. CEF reaches a root only
        // through a pointer it obtained as a counted reference (client getter return,
        // create_browser argument, observer registration); new handler references come
        // only from the client's getters or from our own code. `counts` reads the client first: a client
        // count of one means CEF can take no new handler reference afterwards, so the
        // handler counts of one read after it are final and CEF holds no pointer to any
        // root. Our own code takes new references only for a live browser, and this
        // view's browser has closed. Release on this UI thread races with nothing.
        ReleasableRoots(self).release();
        None
    }

    /// Fails closed unless each root holds exactly its own reference, then hands
    /// the roots over for release.
    ///
    /// # Safety
    /// Call only on the initialization thread after `cef_shutdown` returned, so a
    /// count of one proves that CEF holds no reference to the root.
    unsafe fn check_after_shutdown(self) -> ReleasableRoots {
        // After CEF shutdown foreign references must be gone; otherwise fail
        // closed/abort instead of freeing potentially referenced memory or unloading
        // native code.
        let counts = self.counts();
        if counts != [1; 8] {
            diagnostic(format_args!(
                "CEF retained handler references after shutdown: {counts:?}"
            ));
            abort_with_diagnostics(super::diagnostic::DRAIN_TIMEOUT);
        }
        ReleasableRoots(self)
    }
}

/// View roots that CEF no longer references, produced only by
/// `ViewRoots::check_after_shutdown` and `ViewRoots::try_release`.
struct ReleasableRoots(ViewRoots);

impl ReleasableRoots {
    /// Drops the last reference of each root, and with it the roots' hold on the view.
    fn release(self) {
        let roots = self.0;
        // SAFETY: remove the last eight Rust-owned references. These are our Rust-only
        // release callbacks/destructors, not CEF calls. This value exists only once
        // every count was one with CEF unable to take a new reference (after
        // cef_shutdown, or for a closed browser), so no foreign references remain.
        unsafe {
            release::<cef_client_t>(roots.client.cast());
            release::<cef_life_span_handler_t>(roots.life.cast());
            release::<cef_render_handler_t>(roots.render.cast());
            release::<cef_load_handler_t>(roots.load.cast());
            release::<cef_audio_handler_t>(roots.audio.cast());
            release::<cef_dev_tools_message_observer_t>(roots.observer.cast());
            release::<cef_request_handler_t>(roots.request.cast());
            release::<cef_display_handler_t>(roots.display.cast());
        }
    }
}

unsafe extern "C" fn get_render(this: *mut cef_client_t) -> *mut cef_render_handler_t {
    callback(|| {
        // SAFETY: this is a live immutable Object<cef_client_t> API header at offset zero.
        let view = &unsafe { &*this.cast::<Object<cef_client_t>>() }.view;
        let render = view.render.load(Ordering::Acquire);
        // SAFETY: the root owner retains this stable render Object until CEF shutdown.
        // The returned pointer transfers one new retained reference to the CEF caller.
        unsafe {
            add_ref::<cef_render_handler_t>(render.cast());
        }
        render
    })
}
unsafe extern "C" fn get_life(this: *mut cef_client_t) -> *mut cef_life_span_handler_t {
    callback(|| {
        // SAFETY: live Object<cef_client_t> header, immutable and held by caller reference.
        let view = &unsafe { &*this.cast::<Object<cef_client_t>>() }.view;
        let life = view.life.load(Ordering::Acquire);
        // SAFETY: the root retains life until shutdown; return transfers one CEF reference.
        unsafe {
            add_ref::<cef_life_span_handler_t>(life.cast());
        }
        life
    })
}
unsafe extern "C" fn get_load(this: *mut cef_client_t) -> *mut cef_load_handler_t {
    callback(|| {
        // SAFETY: live stable client Object at offset zero, CEF owns a caller reference.
        let view = &unsafe { &*this.cast::<Object<cef_client_t>>() }.view;
        let load = view.load.load(Ordering::Acquire);
        // SAFETY: the root retains this handler through shutdown; transfer a new ref.
        unsafe {
            add_ref::<cef_load_handler_t>(load.cast());
        }
        load
    })
}

unsafe extern "C" fn get_request(this: *mut cef_client_t) -> *mut cef_request_handler_t {
    callback(|| {
        // SAFETY: retained immutable client root, called on CEF UI thread.
        let view = &unsafe { &*this.cast::<Object<cef_client_t>>() }.view;
        let request = view.request.load(Ordering::Acquire);
        // SAFETY: transfer one additional handler ref while keeping the Rust root.
        unsafe {
            add_ref::<cef_request_handler_t>(request.cast());
        }
        request
    })
}

/// # Safety
/// `value` is null or a CEF UTF16 string borrowed for this callback scope.
unsafe fn url_text(value: *const cef_string_t) -> Option<String> {
    // SAFETY: the caller guarantees a live borrowed CEF string descriptor.
    let value = unsafe { value.as_ref() }?;
    if value.length == 0 || value.length > 8192 || value.str_.is_null() {
        return None;
    }
    // SAFETY: CEF owns length readable UTF16 elements until callback return.
    String::from_utf16(unsafe { std::slice::from_raw_parts(value.str_, value.length) }).ok()
}

/// # Safety
/// The caller retains the generated frame on the CEF UI thread for this call.
unsafe fn frame_url(view: &View, frame: *mut cef_frame_t) -> Option<String> {
    // SAFETY: caller supplies the live typed frame and generated API13500 table.
    let get = unsafe { (*frame).get_url }?;
    // SAFETY: caller retains frame for the generated get_url call.
    let url = unsafe { get(frame) };
    // SAFETY: get_url returns a live userfree string, owned until the release below.
    let text = unsafe { url_text(url) };
    if !url.is_null() {
        // SAFETY: release exactly this get_url userfree allocation, including failure.
        unsafe {
            (view.process.free_string)(url);
        }
    }
    text
}

fn advance_document(view: &View) -> bool {
    if view
        .document_revision
        .try_update(Ordering::AcqRel, Ordering::Acquire, |revision| {
            revision.checked_add(1)
        })
        .is_err()
    {
        view.readiness
            .lock()
            .unwrap_or_else(|_| std::process::abort())
            .fail("CEF document revision exhausted");
        view.document_ready.store(false, Ordering::Release);
        clear_pending_paints(view);
        return false;
    }
    true
}
fn navigation_started(view: &View) {
    if !advance_document(view) {
        return;
    }
    view.document_ready.store(false, Ordering::Release);
    view.property_revision.store(0, Ordering::Release);
    view.property_fence.store(false, Ordering::Release);
    view.properties
        .lock()
        .unwrap_or_else(|_| std::process::abort())
        .context(None);
    view.general
        .lock()
        .unwrap_or_else(|_| std::process::abort())
        .context(None);
    view.activation
        .lock()
        .unwrap_or_else(|_| std::process::abort())
        .context(None);
    *view
        .document_response
        .lock()
        .unwrap_or_else(|_| std::process::abort()) = None;
    let revision = {
        let mut readiness = view
            .readiness
            .lock()
            .unwrap_or_else(|_| std::process::abort());
        readiness.navigate();
        readiness.revision()
    };
    clear_pending_paints(view);
    let mut bridge = view
        .spectrum
        .lock()
        .unwrap_or_else(|_| std::process::abort());
    if bridge.test_reload && bridge.page.is_some() {
        bridge.test_old_page = bridge.page;
    }
    bridge.page = None;
    bridge.reset_inflight();
    bridge.available = false;
    bridge.deadline = 0;
    bridge.dirty = true;
    drop(bridge);
    diagnostic(format_args!(
        "CEF navigation intent revision={revision} view={}",
        view.id.get()
    ));
}

unsafe extern "C" fn before_browse(
    this: *mut cef_request_handler_t,
    browser: *mut cef_browser_t,
    frame: *mut cef_frame_t,
    request: *mut cef_request_t,
    user_gesture: i32,
    is_redirect: i32,
) -> i32 {
    use super::navigation::{BrowseDecision, browse_decision};

    callback(|| {
        // SAFETY: all three incoming CefRefPtr arguments transfer +1 independently.
        let _browser = unsafe { Ref::owned(browser) };
        // SAFETY: transferred frame ref is adopted even for all early exits.
        let frame = unsafe { Ref::owned(frame) };
        // SAFETY: request also transfers its own native reference, not the string.
        let request = unsafe { Ref::owned(request) };
        let (Some(frame), Some(request)) = (frame, request) else {
            return 1;
        };
        // SAFETY: exact generated live UI callback frame method table.
        let main_frame = unsafe { frame.is_main.is_some_and(|call| call(frame.ptr()) != 0) };
        match browse_decision(main_frame, user_gesture != 0, is_redirect != 0) {
            BrowseDecision::Allow => return 0,
            BrowseDecision::Cancel => {
                diagnostic(format_args!("CEF canceled gesture navigation"));
                return 1;
            }
            BrowseDecision::CheckIntent => {}
        }
        // SAFETY: our retained stable request handler root is live for this callback.
        let view = &unsafe { &*this.cast::<Object<cef_request_handler_t>>() }.view;
        if view.process.stopping.load(Ordering::Acquire) {
            return 1;
        }
        // SAFETY: owned request lives across get_url; its result is owned userfree.
        let url = unsafe {
            request
                .get_url
                .map(|call| call(request.ptr()))
                .unwrap_or(ptr::null_mut())
        };
        // SAFETY: borrowed string remains alive until exactly one release below.
        let target = unsafe { url_text(url) };
        if !url.is_null() {
            // SAFETY: matching release of the get_url userfree allocation.
            unsafe {
                (view.process.free_string)(url);
            }
        }
        let allowed = target
            .as_deref()
            .ok_or(WebError::Limit("invalid CEF main navigation URL"))
            .and_then(|url| {
                view.navigation
                    .lock()
                    .unwrap_or_else(|_| std::process::abort())
                    .intent(url)
            });
        if let Err(error) = allowed {
            let reason = match error {
                WebError::Limit(reason) => reason,
                _ => "invalid CEF main navigation",
            };
            view.readiness
                .lock()
                .unwrap_or_else(|_| std::process::abort())
                .fail(reason);
            view.document_ready.store(false, Ordering::Release);
            clear_pending_paints(view);
            return 1;
        }
        navigation_started(view);
        0
    })
}

/// # Safety
/// CEF calls this on its UI thread. Nonnull browser and frame pointers and the
/// nonnull contents of client and extra_info slots each transfer a live +1.
/// Nonnull slots must be readable for this call. Other pointers are borrowed.
unsafe extern "C" fn before_popup(
    _: *mut cef_life_span_handler_t,
    browser: *mut cef_browser_t,
    frame: *mut cef_frame_t,
    _: i32,
    _: *const cef_string_t,
    _: *const cef_string_t,
    _: cef_window_open_disposition_t,
    _: i32,
    _: *const cef_popup_features_t,
    _: *mut cef_window_info_t,
    client: *mut *mut cef_client_t,
    _: *mut cef_browser_settings_t,
    extra_info: *mut *mut _cef_dictionary_value_t,
    _: *mut i32,
) -> i32 {
    callback(|| {
        // SAFETY: each nonnull by-value CefRefPtr argument transfers one UI-thread reference.
        let (_browser, _frame) = unsafe { (Ref::owned(browser), Ref::owned(frame)) };
        if !client.is_null() {
            // SAFETY: CEF lends the readable slot for the call and transfers one
            // reference to its nonnull value. The wrapper skips unchanged slots.
            let _client = unsafe { Ref::owned(*client) };
        }
        if !extra_info.is_null() {
            // SAFETY: CEF lends this readable slot and transfers its nonnull
            // value just as for the client slot.
            let _extra_info = unsafe { Ref::owned(*extra_info) };
        }
        1
    })
}

/// # Safety
/// CEF calls this on its UI thread and transfers one live reference for each
/// nonnull browser and frame pointer. The handler and target URL are borrowed.
unsafe extern "C" fn open_url_from_tab(
    _: *mut cef_request_handler_t,
    browser: *mut cef_browser_t,
    frame: *mut cef_frame_t,
    _: *const cef_string_t,
    _: cef_window_open_disposition_t,
    _: i32,
) -> i32 {
    callback(|| {
        // SAFETY: each nonnull by-value CefRefPtr argument transfers one UI-thread reference.
        let (_browser, _frame) = unsafe { (Ref::owned(browser), Ref::owned(frame)) };
        1
    })
}

/// Records the first renderer termination of the view outside a stop; the turn
/// reports it (decision `web/view-renderer-crash-recovers-the-instance`).
unsafe extern "C" fn render_process_terminated(
    this: *mut cef_request_handler_t,
    browser: *mut cef_browser_t,
    status: cef_termination_status_t,
    _: i32,
    _: *const cef_string_t,
) {
    callback(|| {
        // SAFETY: the by-value CefRefPtr browser argument transfers one UI-thread
        // reference; the error string is borrowed for this call and not read.
        let _browser = unsafe { Ref::owned(browser) };
        // SAFETY: our retained stable request handler root is live for this callback.
        let view = &unsafe { &*this.cast::<Object<cef_request_handler_t>>() }.view;
        if !view.process.stopping.load(Ordering::Acquire) {
            // A later termination of the same view finds the first one kept.
            let _ = view
                .renderer_terminated
                .set(cef_ipc::RendererTermination::from_cef(status));
        }
    });
}

unsafe extern "C" fn load_start(
    this: *mut cef_load_handler_t,
    browser: *mut cef_browser_t,
    frame: *mut cef_frame_t,
    _: cef_transition_type_t,
) {
    callback(|| {
        // SAFETY: generated callback CefRefPtr arguments transfer one reference;
        // adopt them for this call, preserving separately retained long-lived roots.
        let _browser_owner = unsafe { Ref::owned(browser) };
        // SAFETY: frame is also a transferred callback reference, not the handler self.
        let _frame_owner = unsafe { Ref::owned(frame) };
        if frame.is_null() {
            return;
        }
        // SAFETY: adopted frame owner and borrowed handler remain live on the UI thread.
        let main = unsafe { (*frame).is_main.is_some_and(|is_main| is_main(frame) != 0) };
        if main {
            // SAFETY: live immutable handler root; mutable flag uses atomic access.
            let view = &unsafe { &*this.cast::<Object<cef_load_handler_t>>() }.view;
            if view.had_document.swap(true, Ordering::AcqRel) {
                view.process.problems().new_document(Instant::now());
            }
            // SAFETY: callback owner retains frame throughout this copied URL read.
            if let Some(url) = unsafe { frame_url(view, frame) } {
                view.navigation
                    .lock()
                    .unwrap_or_else(|_| std::process::abort())
                    .commit(&url);
            }
        }
    });
}
unsafe extern "C" fn load_end(
    this: *mut cef_load_handler_t,
    browser: *mut cef_browser_t,
    frame: *mut cef_frame_t,
    status: i32,
) {
    callback(|| {
        // SAFETY: every incoming CefRefPtr transfers one independent reference.
        let _browser = unsafe { Ref::owned(browser) };
        // SAFETY: adopt the transferred frame before checking any method/early exit.
        let frame = unsafe { Ref::owned(frame) };
        let Some(frame) = frame else {
            return;
        };
        // SAFETY: our stable handler root and adopted frame are live on CEF UI.
        let view = &unsafe { &*this.cast::<Object<cef_load_handler_t>>() }.view;
        // SAFETY: exact generated frame method table, adopted owner keeps it live.
        if !unsafe { frame.is_main.is_some_and(|call| call(frame.ptr()) != 0) } {
            return;
        }
        // SAFETY: frame is retained and used on its CEF UI thread.
        let Some(url) = (unsafe { frame_url(view, frame.ptr()) }) else {
            return;
        };
        let result = view
            .navigation
            .lock()
            .unwrap_or_else(|_| std::process::abort())
            .completed(&url, status);
        if view.process.stopping.load(Ordering::Acquire) {
            return;
        }
        match result {
            Ok(true) => view
                .readiness
                .lock()
                .unwrap_or_else(|_| std::process::abort())
                .main_loaded(),
            Ok(false) => {} // superseded load-end cannot open the current intent
            Err(error) => {
                let intent = view
                    .navigation
                    .lock()
                    .unwrap_or_else(|_| std::process::abort())
                    .revision();
                diagnostic(format_args!(
                    "CEF main load HTTP status={status} revision={intent} source=load_end"
                ));
                let reason = match error {
                    WebError::Limit(reason) => reason,
                    _ => "CEF main load failed",
                };
                view.document_ready.store(false, Ordering::Release);
                view.readiness
                    .lock()
                    .unwrap_or_else(|_| std::process::abort())
                    .fail(reason);
                clear_pending_paints(view);
            }
        }
    });
}

fn clear_pending_paints(view: &View) {
    let mut pool = view.pool.lock().unwrap_or_else(|_| std::process::abort());
    if let Some(paint) = pool.pending.take() {
        pool.recycle(paint.pixels);
    }
    if let Some(paint) = pool.held.take() {
        pool.recycle(paint.pixels);
    }
    pool.damage = crate::cef_damage::Damage::Full;
    view.force_full();
}

fn begin_activity_quiescence(view: &View) {
    view.activity_gate.store(false, Ordering::Release);
    // Host output is already gated. Keep admitted startup/activation paints and
    // the sender's preparing lease: their real publication settles quiescence.
    // Dropping either here strands Ready/Activation in Queued forever. Pending
    // output is discarded only after those proofs settle, at Activity::Done.
    let mut spectrum = view
        .spectrum
        .lock()
        .unwrap_or_else(|_| std::process::abort());
    spectrum.available = false;
    spectrum.deadline = 0;
    spectrum.dirty = false;
}

fn startup_published(view: &View, sequence: u64) -> Option<u64> {
    let ready = view
        .readiness
        .lock()
        .unwrap_or_else(|_| std::process::abort())
        .published(sequence);
    if !ready {
        return None;
    }
    let mut pool = view.pool.lock().unwrap_or_else(|_| std::process::abort());
    // A final ordinary Draw between Q completion and catch-up publication also
    // needs a bounded final snapshot, even if no further callback ever arrives.
    if let Some(held) = pool.held.take() {
        if let Some(old) = pool.pending.replace(held) {
            pool.recycle(old.pixels);
        }
        pool.damage = crate::cef_damage::Damage::Full;
    }
    view.document_ready.store(true, Ordering::Release);
    Some(view.startup_cutoff.load(Ordering::Acquire))
}

unsafe extern "C" fn loading_changed(
    this: *mut cef_load_handler_t,
    browser: *mut cef_browser_t,
    loading: i32,
    _: i32,
    _: i32,
) {
    callback(|| {
        // SAFETY: callback transfers browser +1; the handler self remains borrowed.
        let _browser = unsafe { Ref::owned(browser) };
        // SAFETY: generated stable UI-thread handler root is live during callback.
        let view = &unsafe { &*this.cast::<Object<cef_load_handler_t>>() }.view;
        view.readiness
            .lock()
            .unwrap_or_else(|_| std::process::abort())
            .loading(loading != 0);
    });
}

unsafe extern "C" fn load_error(
    this: *mut cef_load_handler_t,
    browser: *mut cef_browser_t,
    frame: *mut cef_frame_t,
    error: cef_errorcode_t,
    _: *const cef_string_t,
    failed_url: *const cef_string_t,
) {
    callback(|| {
        // SAFETY: generated callback transfers browser/frame +1 on the UI thread.
        let _browser = unsafe { Ref::owned(browser) };
        // SAFETY: same transferred ownership for frame, including error exits.
        let frame = unsafe { Ref::owned(frame) };
        if let Some(frame) = frame {
            // SAFETY: adopted live frame and generated is_main signature.
            if unsafe { frame.is_main.is_some_and(|call| call(frame.ptr()) != 0) } {
                // SAFETY: live stable UI-thread load handler.
                let view = &unsafe { &*this.cast::<Object<cef_load_handler_t>>() }.view;
                // SAFETY: failed_url is borrowed UTF16 for this callback, unlike
                // frame.get_url which may already refer to a replacement document.
                let Some(failed_url) = (unsafe { url_text(failed_url) }) else {
                    return;
                };
                if !view
                    .navigation
                    .lock()
                    .unwrap_or_else(|_| std::process::abort())
                    .failed(&failed_url, error)
                {
                    return;
                }
                view.document_ready.store(false, Ordering::Release);
                let intent_revision = view
                    .navigation
                    .lock()
                    .unwrap_or_else(|_| std::process::abort())
                    .revision();
                let mut readiness = view
                    .readiness
                    .lock()
                    .unwrap_or_else(|_| std::process::abort());
                let status = view
                    .document_response
                    .lock()
                    .unwrap_or_else(|_| std::process::abort())
                    .as_ref()
                    .and_then(|response| response.failure_status(intent_revision, &failed_url));
                let reason = if let Some(status) = status {
                    diagnostic(format_args!(
                        "CEF main load error code={error} HTTP status={status} revision={}",
                        intent_revision
                    ));
                    "CEF main document returned unsuccessful HTTP status"
                } else {
                    diagnostic(format_args!(
                        "CEF main load error code={error} HTTP status=unknown revision={} current_intent=true failed_url_bytes={}",
                        intent_revision,
                        failed_url.len()
                    ));
                    "CEF main document failed to load"
                };
                readiness.fail(reason);
                drop(readiness);
                clear_pending_paints(view);
            }
        }
    });
}

unsafe extern "C" fn get_display(this: *mut cef_client_t) -> *mut cef_display_handler_t {
    callback(|| {
        // SAFETY: live stable client Object at offset zero, CEF owns a caller reference.
        let view = &unsafe { &*this.cast::<Object<cef_client_t>>() }.view;
        let display = view.display.load(Ordering::Acquire);
        // SAFETY: the root retains this handler through shutdown; transfer a new ref.
        unsafe {
            add_ref::<cef_display_handler_t>(display.cast());
        }
        display
    })
}

/// Takes the errors of the page's console, and keeps Chromium from writing any console
/// line itself: a page may write one in every frame.
unsafe extern "C" fn console_message(
    this: *mut cef_display_handler_t,
    browser: *mut cef_browser_t,
    level: cef_log_severity_t,
    message: *const cef_string_t,
    source: *const cef_string_t,
    line: i32,
) -> i32 {
    callback(|| {
        // SAFETY: CEF transfers one browser reference; both strings are borrowed for
        // this UI-thread callback, and this is our retained exact handler Object.
        unsafe {
            let _browser = Ref::owned(browser);
            if level >= cef_log_severity_t_LOGSEVERITY_ERROR {
                let view = &(*this.cast::<Object<cef_display_handler_t>>()).view;
                let seen = super::page_problems::Seen {
                    kind: crate::CefPageProblemKind::Console,
                    message: &super::page_call::bounded(
                        message,
                        super::page_call::MAX_CONSOLE_UNITS,
                    ),
                    url: &super::page_call::bounded(source, super::page_call::MAX_UNITS),
                    line,
                };
                view.process.problems().seen(&seen, Instant::now());
            }
        }
        1
    })
}

unsafe extern "C" fn capture_result(
    this: *mut cef_dev_tools_message_observer_t,
    browser: *mut cef_browser_t,
    id: i32,
    success: i32,
    result: *const std::ffi::c_void,
    size: usize,
) {
    callback(|| {
        // SAFETY: CEF transfers one browser reference; result bytes are borrowed
        // only until this UI-thread callback returns, and never escape that scope.
        let _browser = unsafe { Ref::owned(browser) };
        // SAFETY: this is our retained exact generated observer Object.
        let view = &unsafe { &*this.cast::<Object<cef_dev_tools_message_observer_t>>() }.view;
        {
            let mut activity = view
                .activity
                .lock()
                .unwrap_or_else(|_| std::process::abort());
            if activity.expected(id) {
                if result.is_null() || size > 4096 {
                    activity.fail("browser activity result exceeds4096bytes or missing");
                } else {
                    // SAFETY: CEF borrows exactly size result bytes for this callback;
                    // the cap is checked before creating a slice or parsing JSON.
                    let bytes = unsafe { std::slice::from_raw_parts(result.cast::<u8>(), size) };
                    if activity.result(id, success != 0, bytes).is_err() {
                        activity.fail("browser activity inspector result rejected");
                    }
                }
                return;
            }
        }
        let expected = {
            let mut readiness = view
                .readiness
                .lock()
                .unwrap_or_else(|_| std::process::abort());
            if success != 0 {
                readiness.answered(id);
            }
            readiness.expected(id).is_some()
        } || view
            .activation
            .lock()
            .unwrap_or_else(|_| std::process::abort())
            .expected(id)
            .is_some();
        if !expected {
            return;
        }
        #[cfg(debug_assertions)]
        if view.readiness_fault.kind == ReadinessFaultKind::NoResult
            || (view.readiness_fault.kind == ReadinessFaultKind::ResizeCancel
                && view.readiness_fault.old_id.load(Ordering::Acquire) == id)
        {
            if !view.readiness_fault.withheld.swap(true, Ordering::AcqRel) {
                diagnostic(format_args!("CEF TEST readiness withheld-result id={id}"));
            }
            return;
        }
        #[cfg(debug_assertions)]
        let success = if view.readiness_fault.kind == ReadinessFaultKind::NegativeResult {
            diagnostic(format_args!("CEF TEST readiness negative-result id={id}"));
            0
        } else {
            success
        };
        if view.process.stopping.load(Ordering::Acquire) {
            return;
        }
        // The browser cannot read its own surface, as when its GPU process keeps
        // ending: shared memory with Vulkan may still work. This holds for every
        // capture the page waits for, also after a navigation or a new size; without
        // the other path the same failure ends the browser for good.
        if success == 0
            && let Some(capture) = &view.process.gpu_capture
        {
            capture.fail(CopyFault::Startup);
        }
        if success == 0 || result.is_null() || size > super::readiness::MAX_RESULT_BYTES {
            view.readiness
                .lock()
                .unwrap_or_else(|_| std::process::abort())
                .fail("CEF capture failed or exceeded result budget");
            return;
        }
        // SAFETY: CEF documents size readable result bytes until callback return;
        // null and the size budget were checked above.
        let json = unsafe { std::slice::from_raw_parts(result.cast::<u8>(), size) };
        finish_capture(view, id, super::readiness::captured_extent(json));
    });
}

/// The capture `id` finished: Chromium has drawn what the page held when it was asked
/// for. Draws that arrived meanwhile may be older; the next one is not.
fn finish_capture(view: &View, id: i32, extent: Result<[u32; 2], WebError>) {
    let mut readiness = view
        .readiness
        .lock()
        .unwrap_or_else(|_| std::process::abort());
    let physical = view.paint_viewport().map(|view| view.physical_size());
    match extent {
        Err(error) => {
            readiness.fail(match error {
                WebError::Limit(reason) => reason,
                _ => "CEF capture failed",
            });
            return;
        }
        Ok(extent) if Some(extent) != physical => {
            readiness.captured_other_size(id, super::readiness::now());
            view.activation
                .lock()
                .unwrap_or_else(|_| std::process::abort())
                .cancel_view();
            return;
        }
        Ok(_) => {}
    }
    readiness.captured(id);
    drop(readiness);
    view.activation
        .lock()
        .unwrap_or_else(|_| std::process::abort())
        .captured(id);
    let mut pool = view.pool.lock().unwrap_or_else(|_| std::process::abort());
    if let Some(old) = pool.held.take() {
        pool.recycle(old.pixels);
    }
    drop(pool);
    // A page that stands still draws again only when asked.
    view.force_full();
}

unsafe extern "C" fn view_rect(
    this: *mut cef_render_handler_t,
    browser: *mut cef_browser_t,
    rect: *mut cef_rect_t,
) {
    callback(|| {
        // SAFETY: generated callback CefRefPtr arguments transfer one reference;
        // adopt them for this call, preserving separately retained long-lived roots.
        let _browser_owner = unsafe { Ref::owned(browser) };
        // SAFETY: CEF supplies live typed handler and a writable rect for this callback.
        let view = &unsafe { &*this.cast::<Object<cef_render_handler_t>>() }.view;
        if !rect.is_null() {
            // SAFETY: output rect is writable for the callback duration; no alias is retained.
            unsafe {
                *rect = cef_rect_t {
                    x: 0,
                    y: 0,
                    width: view.width.load(Ordering::Acquire) as i32,
                    height: view.height.load(Ordering::Acquire) as i32,
                };
            }
        }
    });
}
unsafe extern "C" fn screen_info(
    this: *mut cef_render_handler_t,
    browser: *mut cef_browser_t,
    info: *mut cef_screen_info_t,
) -> i32 {
    callback(|| {
        // SAFETY: CEF transfers browser +1 and borrows the live handler and writable
        // generated screen_info POD for this callback; no foreign pointer is retained.
        unsafe {
            let _browser = Ref::owned(browser);
            if info.is_null() {
                return 0;
            }
            let view = &(*this.cast::<Object<cef_render_handler_t>>()).view;
            let rect = cef_rect_t {
                x: 0,
                y: 0,
                width: view.width.load(Ordering::Acquire) as i32,
                height: view.height.load(Ordering::Acquire) as i32,
            };
            *info = cef_screen_info_t {
                size: mem::size_of::<cef_screen_info_t>(),
                device_scale_factor: view.scale120.load(Ordering::Acquire) as f32 / 120.0,
                depth: 32,
                depth_per_component: 8,
                is_monochrome: 0,
                rect,
                available_rect: rect,
            };
            1
        }
    })
}

unsafe extern "C" fn on_paint(
    this: *mut cef_render_handler_t,
    browser: *mut cef_browser_t,
    kind: cef_paint_element_type_t,
    dirty_count: usize,
    dirty_rects: *const cef_rect_t,
    buffer: *const std::ffi::c_void,
    width: i32,
    height: i32,
) {
    callback(|| {
        // SAFETY: generated callback CefRefPtr arguments transfer one reference;
        // adopt them for this call, preserving separately retained long-lived roots.
        let _browser_owner = unsafe { Ref::owned(browser) };
        if kind != 0 || buffer.is_null() || width <= 0 || height <= 0 {
            return;
        }
        let Ok(length) = cef_ipc::frame_bytes(width as u32, height as u32) else {
            return;
        };
        // SAFETY: CEF holds this callback handler reference throughout this call.
        let view = &unsafe { &*this.cast::<Object<cef_render_handler_t>>() }.view;
        // Chromium draws without a GPU after its GPU process failed three times, and
        // may still end itself later. The display process starts the browser again on
        // shared memory, where WebGL and composition have the GPU.
        if let Some(capture) = &view.process.gpu_capture {
            if !view.process.stopping.load(Ordering::Acquire) {
                capture.fail(CopyFault::SoftwareFrame);
            }
            return;
        }
        accept_paint(view, [width as u32, height as u32], |pool, held, header| {
            let target = if held {
                &mut pool.held
            } else {
                &mut pool.pending
            };
            let mut bytes = match pool.free.pop() {
                Some(bytes) => bytes,
                None if target
                    .as_ref()
                    .is_some_and(|paint| matches!(paint.pixels, Pixels::Cpu(_))) =>
                {
                    let Paint {
                        pixels: Pixels::Cpu(bytes),
                        ..
                    } = target.take()?
                    else {
                        unreachable!("CPU paint selected for buffer reuse");
                    };
                    if view.process.transfer_trace {
                        pool.metrics.pending_replacements =
                            pool.metrics.pending_replacements.saturating_add(1);
                    }
                    bytes
                }
                None => {
                    no_paint_buffer(view);
                    return None;
                }
            };
            let (damage, area) = if dirty_count > 0 && dirty_count <= 256 && !dirty_rects.is_null()
            {
                // SAFETY: CEF158 supplies dirty_count readable cef_rect_t entries until
                // OnPaint returns. Count is bounded before creating this borrowed slice.
                let rects = unsafe { std::slice::from_raw_parts(dirty_rects, dirty_count) };
                let values = || rects.iter().map(|r| [r.x, r.y, r.width, r.height]);
                let (width, height) = (header.width, header.height);
                (
                    Damage::from_rects(values(), width, height),
                    if view.process.transfer_trace {
                        crate::cef_metrics::damage_areas(values(), width, height)
                    } else {
                        None
                    },
                )
            } else {
                (Damage::Full, None)
            };
            bytes.resize(length, 0);
            let measured = view.process.transfer_trace.then(Instant::now);
            // SAFETY: CEF158 supplies width*height*4 readable BGRA bytes for PET_VIEW
            // until return. The extent and byte count were bounded before this copy.
            bytes.copy_from_slice(unsafe {
                std::slice::from_raw_parts(buffer.cast::<u8>(), length)
            });
            if let Some(measured) = measured {
                pool.metrics.record(area, length, measured.elapsed());
            }
            Some((Pixels::Cpu(bytes), damage))
        });
    });
}

/// # Safety
/// CEF supplies a live render handler on its UI thread and transfers the browser
/// reference. The optional paint info and its open plane descriptor are valid
/// for the duration of this callback.
unsafe extern "C" fn on_accelerated_paint(
    this: *mut cef_render_handler_t,
    browser: *mut cef_browser_t,
    kind: cef_paint_element_type_t,
    _: usize,
    _: *const cef_rect_t,
    info: *const cef_accelerated_paint_info_t,
) {
    callback(|| {
        // SAFETY: this CEF callback transfers a browser reference for this call.
        let _browser_owner = unsafe { Ref::owned(browser) };
        // SAFETY: CEF holds this handler and its view state for the entire callback.
        let view = &unsafe { &*this.cast::<Object<cef_render_handler_t>>() }.view;
        let Some(capture) = &view.process.gpu_capture else {
            return;
        };
        let reject = |reason| {
            view.force_full();
            capture.reject(reason);
        };
        if kind != cef_paint_element_type_t_PET_VIEW || info.is_null() {
            reject(RejectReason::View);
            return;
        }
        // SAFETY: verified CEF158 supplies a readable size field on a non-null paint
        // info pointer for this callback. Check the struct size before borrowing it.
        if unsafe { (*info).size } != mem::size_of::<cef_accelerated_paint_info_t>() {
            reject(RejectReason::Abi);
            return;
        }
        // SAFETY: the outer ABI size covers these initialized CEF fields. Use
        // field reads since CEF need not initialize planes outside plane_count.
        let (plane_count, format, modifier, extra) = unsafe {
            (
                (&raw const (*info).plane_count).read(),
                (&raw const (*info).format).read(),
                (&raw const (*info).modifier).read(),
                &raw const (*info).extra,
            )
        };
        // SAFETY: the verified outer layout covers the nested size field.
        let extra_size = unsafe { (&raw const (*extra).size).read() };
        if extra_size < mem::size_of::<cef_accelerated_paint_info_common_t>() {
            reject(RejectReason::Abi);
            return;
        }
        if plane_count != 1 {
            reject(RejectReason::Planes);
            return;
        }
        if format != cef_color_type_t_CEF_COLOR_TYPE_BGRA_8888 {
            reject(RejectReason::Format);
            return;
        }
        if !capture.modifiers.admits(modifier) {
            reject(RejectReason::Modifier);
            return;
        }
        // SAFETY: both checked sizes cover coded_size and plane_count guarantees
        // the first plane is populated. CEF lends them until callback return.
        let (size, plane) = unsafe {
            (
                (&raw const (*extra).coded_size).read(),
                (&raw const (*info).planes)
                    .cast::<cef_accelerated_paint_native_pixmap_plane_t>()
                    .read(),
            )
        };
        let [Ok(width), Ok(height)] = [size.width, size.height].map(u32::try_from) else {
            reject(RejectReason::Layout);
            return;
        };
        let Ok(offset) = u32::try_from(plane.offset) else {
            reject(RejectReason::Layout);
            return;
        };
        let request = Request {
            view: view.id,
            slot: 0,
            extent: [width, height],
            stride: plane.stride,
            offset,
            plane_count: plane_count as u32,
            format,
            modifier,
            generation: 1,
            sequence: 1,
        };
        if plane.fd < 0 || request.validate().is_err() {
            reject(RejectReason::Layout);
            return;
        }
        if view
            .paint_viewport()
            .is_none_or(|view| view.physical_size() != request.extent)
        {
            reject(RejectReason::Extent);
            return;
        }
        accept_paint(view, request.extent, |pool, held, header| {
            copy_gpu_paint(view, pool, held, request.extent, header.sequence, |slot| {
                let request = Request {
                    slot,
                    generation: header.generation,
                    sequence: header.sequence,
                    ..request
                };
                // SAFETY: CEF keeps the single plane fd open through this callback.
                // sendmsg duplicates it and only a completed copy or skip permits return.
                let fd = unsafe { BorrowedFd::borrow_raw(plane.fd) };
                let started = Instant::now();
                let outcome = cef_gpu_frames::copy(&capture.socket, request, fd)
                    .unwrap_or_else(|fault| capture.fail(fault));
                let took = started.elapsed();
                if took >= cef_gpu_frames::SLOW_COPY {
                    diagnostic(format_args!("DMA-BUF copy took {} ms", took.as_millis()));
                }
                // Before Ready, the startup deadline bounds retries for a skipped Draw.
                match outcome {
                    CopyOutcome::Copied => capture.accept(),
                    CopyOutcome::Skipped if view.document_ready.load(Ordering::Acquire) => {
                        capture.reject(RejectReason::SinkStarting);
                    }
                    CopyOutcome::Skipped | CopyOutcome::SkippedViewport => {}
                }
                outcome
            })
        });
    });
}

fn copy_gpu_paint(
    view: &View,
    pool: &mut Pool,
    held: bool,
    extent: [u32; 2],
    sequence: u64,
    copy: impl FnOnce(u32) -> CopyOutcome,
) -> Option<(Pixels, Damage)> {
    // accept_paint keeps the pool locked until replacement, so this frame
    // cannot be taken for publication while its texture is being overwritten.
    let reusable = if pool.gpu_extent == Some(extent) {
        pool.paint_target(held).as_ref().and_then(Paint::gpu_slot)
    } else {
        None
    };
    let slot = reusable.or_else(|| take_gpu_slot(view, pool, extent))?;
    match copy(slot) {
        CopyOutcome::Copied => Some((
            Pixels::Gpu(GpuPaint {
                slot,
                copy_sequence: sequence,
            }),
            Damage::Full,
        )),
        CopyOutcome::Skipped | CopyOutcome::SkippedViewport => {
            if reusable.is_none() {
                pool.gpu_free.push(slot);
            }
            view.force_full();
            None
        }
    }
}

fn take_gpu_slot(view: &View, pool: &mut Pool, extent: [u32; 2]) -> Option<u32> {
    if let Some(slot) = pool.take_gpu_slot(extent) {
        Some(slot)
    } else {
        no_paint_buffer(view);
        None
    }
}

fn no_paint_buffer(view: &View) {
    view.force_full();
    if view.process.transfer_trace {
        view.paint_no_buffer.fetch_add(1, Ordering::Relaxed);
    }
}

fn accept_paint(
    view: &View,
    [width, height]: [u32; 2],
    fill: impl FnOnce(&mut Pool, bool, Header) -> Option<(Pixels, Damage)>,
) {
    // Already-dispatched capture transactions may finish during Pausing.
    // Host gating prevents presentation; native freeze stops authored work.
    // Both callbacks and epoch/floor publication are serialized on the CEF UI thread.
    if view.process.transfer_trace {
        view.paint_callbacks.fetch_add(1, Ordering::Relaxed);
    }
    view.paint_extent.store(
        (u64::from(width) << 32) | u64::from(height),
        Ordering::Release,
    );
    let Some(viewport) = view.paint_viewport() else {
        return;
    };
    if view.process.stopping.load(Ordering::Acquire) {
        return;
    }
    if view.property_fence.load(Ordering::Acquire) {
        // Renderer DOM changes can precede its ACK. Reject pixels under the old tag.
        view.force_full();
        return;
    }
    let (revision, first_draw) = {
        let readiness = view
            .readiness
            .lock()
            .unwrap_or_else(|_| std::process::abort());
        if !readiness.ready() && !readiness.waiting_for_draw() {
            return;
        }
        (readiness.revision(), readiness.waiting_for_draw())
    };
    let (qualifying, holding) = {
        let activation = view
            .activation
            .lock()
            .unwrap_or_else(|_| std::process::abort());
        (
            activation.waiting_for_draw(activation_view(view)),
            activation.holding(),
        )
    };
    let held = holding && qualifying.is_none();
    if [width, height] != viewport.physical_size() {
        // A future dirty rectangle may depend on this skipped paint.
        view.force_full();
        return;
    }
    let Ok(mut pool) = view.pool.try_lock() else {
        view.force_full();
        if view.process.transfer_trace {
            view.paint_lock_drop.fetch_add(1, Ordering::Relaxed);
        }
        return;
    };
    let force_cutoff = view.force_full.load(Ordering::Acquire);
    let sequence = view.sequence.load(Ordering::Relaxed) + 1;
    let mut header = Header {
        kind: crate::cef_ipc::Kind::Frame,
        generation: view.generation.load(Ordering::Acquire),
        sequence,
        nanos: 0,
        width,
        height,
        payload: 0,
    };
    let Some((pixels, damage)) = fill(&mut pool, held, header) else {
        return;
    };
    // No CEF calls in fill, so it cannot re-enter another UI sequence producer.
    view.sequence.store(sequence, Ordering::Relaxed);
    header.nanos = view
        .process
        .started
        .elapsed()
        .as_nanos()
        .min(u64::MAX as u128) as u64;
    if let Pixels::Cpu(bytes) = &pixels {
        header.payload = bytes.len() as u32;
    }
    pool.damage.add(damage);
    let mut paint = Paint {
        header,
        pixels,
        force_cutoff,
        document: view.document_revision.load(Ordering::Acquire),
        properties: view.property_revision.load(Ordering::Acquire),
        ready_barrier: false,
        activation: 0,
    };
    if first_draw {
        let mut readiness = view
            .readiness
            .lock()
            .unwrap_or_else(|_| std::process::abort());
        if !readiness.draw_queued(revision, sequence) {
            pool.recycle(paint.pixels);
            return;
        }
        paint.ready_barrier = true;
        view.startup_cutoff.store(force_cutoff, Ordering::Release);
        pool.damage = Damage::Full;
    }
    if let Some(request) = qualifying
        && view
            .activation
            .lock()
            .unwrap_or_else(|_| std::process::abort())
            .queued(request, sequence)
    {
        paint.activation = request.kind;
        pool.damage = Damage::Full;
    }
    let slot = paint.gpu_slot();
    if let Some(previous) = pool.paint_target(held).replace(paint) {
        if view.process.transfer_trace {
            pool.metrics.pending_replacements = pool.metrics.pending_replacements.saturating_add(1);
        }
        // An in-place GPU copy transferred the slot to the new paint.
        if slot.is_none() || previous.gpu_slot() != slot {
            pool.recycle(previous.pixels);
        }
    }
}
unsafe extern "C" fn after_created(
    this: *mut cef_life_span_handler_t,
    browser: *mut cef_browser_t,
) {
    callback(|| {
        // SAFETY: generated callback CefRefPtr arguments transfer one reference;
        // adopt them for this call, preserving separately retained long-lived roots.
        let _browser_owner = unsafe { Ref::owned(browser) };
        if browser.is_null() {
            return;
        }
        // SAFETY: live handler/browser supplied by CEF on the browser UI thread.
        let view = &unsafe { &*this.cast::<Object<cef_life_span_handler_t>>() }.view;
        // SAFETY: retained by this view for its subsequent UI-thread resize/close
        // operations. The matching release occurs in this view's before_close.
        unsafe {
            if let Some(retain) = (*browser).base.add_ref {
                retain(ptr::addr_of_mut!((*browser).base));
            }
        }
        // A view owns exactly one browser; a second one on its client is fatal.
        if !view.browser.swap(browser, Ordering::AcqRel).is_null() {
            abort_with_diagnostics(CALLBACK_DRAIN_TIMEOUT);
        }
        // CEF creates the browser asynchronously: a `WLFR` handled meanwhile found none.
        apply_paint_rate(view);
    });
}
unsafe extern "C" fn before_close(this: *mut cef_life_span_handler_t, browser: *mut cef_browser_t) {
    callback(|| {
        // SAFETY: generated callback CefRefPtr arguments transfer one reference;
        // adopt them for this call, preserving separately retained long-lived roots.
        let _browser_owner = unsafe { Ref::owned(browser) };
        // SAFETY: live handler supplied by CEF; the view roots survive shutdown.
        let view = &unsafe { &*this.cast::<Object<cef_life_span_handler_t>>() }.view;
        let browser = view.browser.swap(ptr::null_mut(), Ordering::AcqRel);
        if !browser.is_null() {
            // SAFETY: release exactly the browser reference retained by this view in
            // after_created.
            // No browser CEF calls are made after this callback or after shutdown.
            unsafe {
                if let Some(release) = (*browser).base.release {
                    release(ptr::addr_of_mut!((*browser).base));
                }
            }
        }
        diagnostic(format_args!("CEF158: OnBeforeClose view={}", view.id.get()));
        view.closed.store(true, Ordering::Release);
    });
}

unsafe extern "C" fn get_audio(this: *mut cef_client_t) -> *mut cef_audio_handler_t {
    callback(|| {
        // SAFETY: immutable live client/handler roots; getter transfers one extra ref.
        unsafe {
            let view = &(*this.cast::<Object<cef_client_t>>()).view;
            let handler = view.audio_handler.load(Ordering::Acquire);
            add_ref::<cef_audio_handler_t>(handler.cast());
            handler
        }
    })
}
unsafe extern "C" fn audio_parameters(
    _: *mut cef_audio_handler_t,
    browser: *mut cef_browser_t,
    parameters: *mut cef_audio_parameters_t,
) -> i32 {
    callback(|| {
        // SAFETY: browser argument transfers a reference; params is writable CEF POD
        // for this UI callback, not retained. Request the explicit supported profile.
        unsafe {
            let _browser = Ref::owned(browser);
            if parameters.is_null() {
                return 0;
            }
            (*parameters).sample_rate = 48000;
            (*parameters).frames_per_buffer = 1024;
            (*parameters).channel_layout = cef_channel_layout_t_CEF_CHANNEL_LAYOUT_STEREO;
        }
        1
    })
}
unsafe extern "C" fn audio_started(
    this: *mut cef_audio_handler_t,
    browser: *mut cef_browser_t,
    parameters: *const cef_audio_parameters_t,
    channels: i32,
) {
    callback(|| {
        // SAFETY: transferred browser reference and borrowed params are valid for this
        // capture-thread callback. Metadata is copied before return, no V8/host calls.
        unsafe {
            let _browser = Ref::owned(browser);
            let view = &(*this.cast::<Object<cef_audio_handler_t>>()).view;
            if parameters.is_null()
                || channels != 2
                || (*parameters).sample_rate != 48000
                || (*parameters).channel_layout != cef_channel_layout_t_CEF_CHANNEL_LAYOUT_STEREO
            {
                view.process.audio.fail(PcmFault::UnsupportedStream);
                return;
            }
            let audio = &view.process.audio;
            let Ok(edge) = audio.lock_edge() else {
                audio.fail(PcmFault::StreamStart);
                return;
            };
            // Only the sounding view's stream starts an epoch; another view's stream
            // is followed so a later `WLSV` hears it at once.
            if audio.sounds(view.id) && audio.next_epoch(&edge).is_err() {
                audio.fail(PcmFault::StreamStart);
                return;
            }
            view.audio_stream.store(true, Ordering::Release);
        }
    });
}
unsafe extern "C" fn audio_packet(
    this: *mut cef_audio_handler_t,
    browser: *mut cef_browser_t,
    data: *mut *const f32,
    frames: i32,
    _: i64,
) {
    callback(|| {
        // SAFETY: CEF158 audio callback owns browser +1 and borrows exactly two
        // readable planar float channels until return, as validated by Started.
        // The checked copy ends here; no pointer enters IPC or another thread.
        unsafe {
            let _browser = Ref::owned(browser);
            let view = &(*this.cast::<Object<cef_audio_handler_t>>()).view;
            let Ok(edge) = view.process.audio.edge.lock() else {
                view.process.audio.fail(PcmFault::Transfer);
                return;
            };
            if view.process.stopping.load(Ordering::Acquire)
                || !view.activity_gate.load(Ordering::Acquire)
                || !view.process.audio.sounds(view.id)
            {
                return;
            }
            if !view.audio_stream.load(Ordering::Acquire)
                || frames <= 0
                || frames > 4096
                || data.is_null()
                || (*data).is_null()
                || (*data.add(1)).is_null()
            {
                view.process.audio.fail(PcmFault::InvalidPlanes);
                return;
            }
            view.process
                .audio
                .packet_frames
                .store(frames, Ordering::Release);
            let position = view.process.audio.frames.load(Ordering::Acquire);
            let timestamp = crate::audio::pcm_timestamp(position);
            let generation = view.process.audio.generation.load(Ordering::Acquire);
            match view.process.audio.mailbox.push_planar(
                std::slice::from_raw_parts(*data, frames as usize),
                std::slice::from_raw_parts(*data.add(1), frames as usize),
                timestamp,
                generation,
            ) {
                Ok(Pushed::Queued { clamped }) => {
                    view.process
                        .audio
                        .clamped
                        .fetch_add(clamped as u64, Ordering::Relaxed);
                }
                Ok(Pushed::Overflow { backlog }) => {
                    let audio = &view.process.audio;
                    if audio.fall_behind(&edge, backlog, frames as usize).is_err() {
                        audio.fail(PcmFault::StreamStart);
                    }
                    return;
                }
                Err(fault) => {
                    view.process.audio.fail(fault);
                    return;
                }
            }
            if view
                .process
                .audio
                .frames
                .try_update(Ordering::AcqRel, Ordering::Acquire, |value| {
                    value.checked_add(frames as u64)
                })
                .is_err()
            {
                view.process.audio.fail(PcmFault::PositionExhausted);
            }
        }
    });
}
unsafe extern "C" fn audio_stopped(this: *mut cef_audio_handler_t, browser: *mut cef_browser_t) {
    callback(|| {
        // SAFETY: callback transfers browser reference; handler root is live.
        unsafe {
            let _browser = Ref::owned(browser);
            let view = &(*this.cast::<Object<cef_audio_handler_t>>()).view;
            let Ok(_edge) = view.process.audio.edge.lock() else {
                view.process.audio.fail(PcmFault::Transfer);
                return;
            };
            view.audio_stream.store(false, Ordering::Release);
        }
    });
}
unsafe extern "C" fn audio_error(
    this: *mut cef_audio_handler_t,
    browser: *mut cef_browser_t,
    _: *const cef_string_t,
) {
    callback(|| {
        // SAFETY: callback transfers browser reference; borrowed error string is not
        // retained. Report a bounded fault flag without allocation/waits on this thread.
        unsafe {
            let _browser = Ref::owned(browser);
            let view = &(*this.cast::<Object<cef_audio_handler_t>>()).view;
            // CEF ends the capture of a browser it destroys with this error, after
            // OnBeforeClose: the stream ends with its view, as with Stopped. A view
            // the host closes while the instance goes on may be the one that played.
            if view.closed.load(Ordering::Acquire) {
                let Ok(_edge) = view.process.audio.edge.lock() else {
                    view.process.audio.fail(PcmFault::Transfer);
                    return;
                };
                view.audio_stream.store(false, Ordering::Release);
                return;
            }
            view.process.audio.fail(PcmFault::NativeError);
        }
    });
}

fn object<T>(api: T, view: Arc<View>) -> *mut Object<T> {
    Box::into_raw(Box::new(Object {
        api,
        refs: AtomicUsize::new(1),
        view,
    }))
}

fn verify(api: &CefApi, expected_hash: &str, expected_major: i32) -> Result<(), WebError> {
    // SAFETY: dynamically loaded functions use exact generated signatures. This is
    // deliberately the first CEF API call and selects explicit version 13500.
    let hash = unsafe { (api.cef_api_hash)(13500, 0) };
    if hash.is_null() {
        return Err(WebError::Browser("CEF API13500 hash unavailable".into()));
    }
    // SAFETY: cef_api_hash returns process-lifetime NUL-terminated static C strings.
    let hash = unsafe { CStr::from_ptr(hash) }
        .to_str()
        .map_err(|e| WebError::Browser(e.to_string()))?;
    if hash != expected_hash {
        return Err(WebError::Browser(format!(
            "CEF API13500 platform hash mismatch: {hash}"
        )));
    }
    // SAFETY: API hash entry2 is the static build commit hash; ABI version is selected.
    let commit = unsafe { (api.cef_api_hash)(13500, 2) };
    // SAFETY: check nonnull before reading the static NUL-terminated commit string.
    if commit.is_null() || unsafe { CStr::from_ptr(commit) }.to_bytes() != COMMIT.as_bytes() {
        return Err(WebError::Browser("CEF build commit mismatch".into()));
    }
    let version = [
        expected_major,
        VERSION[1],
        VERSION[2],
        VERSION[3],
        VERSION[4],
        VERSION[5],
        VERSION[6],
        VERSION[7],
    ];
    for (index, expected) in version.into_iter().enumerate() {
        // SAFETY: verified ABI declares int cef_version_info(int), valid entries0..7.
        if unsafe { (api.cef_version_info)(index as i32) } != expected {
            return Err(WebError::Browser("CEF runtime version mismatch".into()));
        }
    }
    Ok(())
}

pub(super) fn text(value: &str) -> (Vec<u16>, cef_string_t) {
    let mut backing: Vec<u16> = value.encode_utf16().collect();
    let string = cef_string_t {
        str_: backing.as_mut_ptr(),
        length: backing.len(),
        dtor: None,
    };
    (backing, string)
}
fn nonblocking(file: &impl AsFd) -> Result<(), WebError> {
    let flags = rustix::fs::fcntl_getfl(file).map_err(std::io::Error::from)?;
    rustix::fs::fcntl_setfl(file, flags | OFlags::NONBLOCK).map_err(std::io::Error::from)?;
    let fdflags = rustix::io::fcntl_getfd(file).map_err(std::io::Error::from)?;
    rustix::io::fcntl_setfd(file, fdflags | FdFlags::CLOEXEC).map_err(std::io::Error::from)?;
    Ok(())
}

fn frame_socket(
    args: &[String],
    prefix: &str,
    other: Option<i32>,
) -> Result<Option<File>, WebError> {
    use std::os::unix::fs::FileTypeExt;
    let mut matches = args.iter().filter_map(|arg| arg.strip_prefix(prefix));
    let Some(value) = matches.next() else {
        return Ok(None);
    };
    let fd = value
        .parse::<i32>()
        .map_err(|_| WebError::Limit("invalid frame descriptor"))?;
    if fd < 5
        || Some(fd) == other
        || matches.next().is_some()
        || !std::fs::metadata(format!("/proc/self/fd/{fd}"))
            .is_ok_and(|m| m.file_type().is_socket())
    {
        return Err(WebError::Limit("owned frame socket unavailable"));
    }
    // SAFETY: the browser entry receives exclusive launcher sockets. Distinct
    // fd numbers and socket type exclude other adopted pipe/file descriptors.
    let file = unsafe { File::from_raw_fd(fd) };
    if rustix::net::sockopt::socket_type(&file).map_err(std::io::Error::from)?
        != rustix::net::SocketType::SEQPACKET
    {
        return Err(WebError::Limit("paint descriptor is not SEQPACKET"));
    }
    nonblocking(&file)?;
    Ok(Some(file))
}

/// The frame rate the user set: what the page is told, and the paint rate until the
/// host sends `WLFR`.
fn configured_frame_rate(arguments: &[String]) -> Result<u32, WebError> {
    let configured = arguments
        .iter()
        .find_map(|arg| arg.strip_prefix("--wlr-fps="))
        .map_or(Ok(30), |value| {
            value
                .parse()
                .map_err(|_| WebError::Browser("invalid helper argument --wlr-fps=".into()))
        })?;
    crate::cef_session::validate_frame_rate(configured)
}

pub(crate) fn run() -> Result<(), WebError> {
    let arguments: Vec<String> = std::env::args().collect();
    let abi_only = arguments.get(1).is_some_and(|arg| arg == "--abi-check");
    let browser_process = !arguments.iter().any(|arg| arg.starts_with("--type="));
    // Chromium subprocesses can enter a sandbox or fork inside cef_execute_process.
    // Start the writer only in the browser process or the ABI-only entry point.
    let diagnostics = if browser_process || abi_only {
        super::diagnostic::start()
    } else {
        None
    };
    #[cfg(target_env = "gnu")]
    crate::cef_gpu::return_driver_heap(&arguments);
    let outcome = run_cef(&arguments, abi_only, browser_process);
    if let Err(error) = &outcome {
        super::diagnostic::report_exit_error(diagnostics, error);
    }
    outcome
}

fn run_cef(arguments: &[String], abi_only: bool, browser_process: bool) -> Result<(), WebError> {
    #[cfg(not(debug_assertions))]
    if arguments
        .iter()
        .any(|arg| arg.starts_with("--wlr-readiness-test="))
    {
        return Err(WebError::Limit(
            "readiness fault injection requires a debug helper",
        ));
    }
    // Before libcef constructors or execute_process: bwrap dev-bind must have
    // mounted exactly the retained host render inode. ABI-only loads no browser.
    let identity = if abi_only {
        None
    } else {
        crate::cef_gpu::verify_entry(arguments)?
    };
    let accelerated =
        browser_process && arguments.iter().any(|arg| arg == cef_gpu_frames::PATH_ARG);
    if let Some(identity) = identity.filter(|_| browser_process) {
        // A verified hardware identity: both hardware profiles composite on the
        // GPU and differ in how frames reach the host (decision
        // `web/shm-frames-gpu-compositing`).
        let hardware = true;
        let profile = crate::cef_gpu::BrowserProfile::select(
            crate::cef_gpu::Angle::of_launch(arguments),
            hardware,
        );
        let (backend, frames) = (profile.backend_label(), profile.frames_label());
        diagnostic(format_args!(
            "CEF hardware policy verified backend={backend} software_rasterizer=disabled compositing=gpu frames={frames} {}",
            identity.label()
        ));
    }
    let library = if abi_only {
        arguments
            .get(2)
            .ok_or_else(|| WebError::Browser("--abi-check requires explicit library".into()))?
            .as_str()
    } else {
        "/runtime/libcef.so"
    };
    // SAFETY: path identifies an explicitly trusted native runtime; loading invokes
    // native ELF initialization. Generated symbols remain owned by this Library until
    // every CEF object is closed and cef_shutdown returned. No runtime ABI is guessed.
    let api = unsafe { CefApi::new(library) }
        .map_err(|e| WebError::Browser(format!("load matching CEF runtime: {e}")))?;
    let expected_hash = if abi_only {
        arguments
            .iter()
            .find_map(|arg| arg.strip_prefix("--expected-hash="))
            .unwrap_or(HASH)
    } else {
        HASH
    };
    let expected_major = if abi_only {
        arguments
            .iter()
            .find_map(|arg| arg.strip_prefix("--expected-major="))
            .map_or(Ok(VERSION[0]), |value| {
                value
                    .parse::<i32>()
                    .map_err(|_| WebError::Browser("invalid expected-major".into()))
            })?
    } else {
        VERSION[0]
    };
    verify(&api, expected_hash, expected_major)?;
    diagnostic(format_args!(
        "CEF158: API13500/hash/commit/version guard passed"
    ));
    if abi_only {
        println!("PASS CEF13500 platform hash/build/version guard");
        return Ok(());
    }
    // CEF/Chromium registers process-exit work outside Rust ownership. Keep the
    // verified library mapped for this dedicated helper process, including after
    // cef_shutdown; dlclose is not a process-exit barrier for native TLS/atexit.
    // Exactly one allocation/library mapping is reclaimed by the OS at helper exit.
    let api: &'static CefApi = Box::leak(Box::new(api));
    // rustix initializes its vDSO clock lookup using PR_GET_AUXV on recent Linux.
    // CEF correctly forbids that discovery syscall after renderer sandbox entry.
    // Resolve it before execute_process/zygote fork; descendants inherit the cached
    // read-only lookup and keep the same CLOCK_MONOTONIC without relaxing seccomp.
    let _ = crate::audio::monotonic_nanos();
    let _unload_sentinel = UnloadSentinel {
        enabled: arguments
            .iter()
            .any(|argument| argument == "--wlr-panic-after-initialize"),
    };

    let c_arguments: Vec<_> = arguments
        .iter()
        .map(|arg| CString::new(arg.as_bytes()).map_err(|e| WebError::Browser(e.to_string())))
        .collect::<Result<_, _>>()?;
    let mut pointers: Vec<_> = c_arguments
        .iter()
        .map(|arg| arg.as_ptr().cast_mut())
        .collect();
    let args = cef_main_args_t {
        argc: pointers.len() as i32,
        argv: pointers.as_mut_ptr(),
    };
    // SAFETY: argument strings/pointers live across execute_process; null app/sandbox
    // pointers are documented Linux defaults. API/build guard ran first in each process.
    let renderer = super::renderer::Renderer::new(api);
    // SAFETY: stable app/renderer/native-function roots outlive execute and shutdown.
    let subprocess = unsafe { (api.cef_execute_process)(&args, renderer.app(), ptr::null_mut()) };
    if subprocess >= 0 {
        if subprocess == 0 {
            return Ok(());
        } else {
            return Err(WebError::Browser(format!(
                "CEF subprocess exited {subprocess}"
            )));
        }
    }
    use std::os::unix::fs::FileTypeExt;
    for fd in [3, 4] {
        if !std::fs::metadata(format!("/proc/self/fd/{fd}"))
            .is_ok_and(|metadata| metadata.file_type().is_fifo())
        {
            return Err(WebError::IsolationUnavailable(
                "CEF helper command/frame pipes missing".into(),
            ));
        }
    }
    // SAFETY: the owned host launcher supplies fd3 command/fd4 frame pipes only to
    // the browser main process. Subprocesses have already returned above, and these
    // unique File owners set CLOEXEC before CEF creates renderer/zygote children.
    let (mut input, mut output) = unsafe { (File::from_raw_fd(3), File::from_raw_fd(4)) };
    nonblocking(&input)?;
    nonblocking(&output)?;
    let mut pcm_output = arguments
        .iter()
        .find_map(|argument| argument.strip_prefix("--wlr-pcm-fd="))
        .map(|value| -> Result<File, WebError> {
            let fd = value.parse::<i32>().map_err(|_| {
                WebError::IsolationUnavailable("invalid owned PCM descriptor".into())
            })?;
            if fd < 5
                || !std::fs::metadata(format!("/proc/self/fd/{fd}"))
                    .is_ok_and(|metadata| metadata.file_type().is_fifo())
            {
                return Err(WebError::IsolationUnavailable(
                    "owned PCM pipe is unavailable after sandbox handoff".into(),
                ));
            }
            // SAFETY: the dedicated host supplies this uniquely owned inherited pipe,
            // validated above and in the binary entry; no other Rust owner exists.
            let file = unsafe { File::from_raw_fd(fd) };
            nonblocking(&file)?;
            Ok(file)
        })
        .transpose()?;
    if arguments
        .iter()
        .any(|argument| argument == "--wlr-local-audio")
        != pcm_output.is_some()
    {
        return Err(WebError::IsolationUnavailable(
            "local audio requires its dedicated owned pipe".into(),
        ));
    }
    let frame_output = frame_socket(arguments, "--wlr-frame-fd=", None)?
        .ok_or(WebError::Limit("owned frame socket missing"))?;
    let gpu_socket = frame_socket(
        arguments,
        cef_gpu_frames::FD_ARG,
        Some(frame_output.as_raw_fd()),
    )?;
    if accelerated != gpu_socket.is_some() {
        return Err(WebError::Limit(
            "accelerated frame descriptor/profile mismatch",
        ));
    }
    let parse = |name: &str, default: u32| -> Result<u32, WebError> {
        arguments
            .iter()
            .find_map(|arg| arg.strip_prefix(name))
            .map_or(Ok(default), |v| {
                v.parse()
                    .map_err(|_| WebError::Browser(format!("invalid helper argument {name}")))
            })
    };
    let epoch = arguments
        .iter()
        .find_map(|arg| arg.strip_prefix("--wlr-epoch="))
        .map_or(Ok(0u64), |value| {
            value
                .parse()
                .map_err(|_| WebError::Limit("invalid CEF epoch"))
        })?;
    if epoch > u64::from(u32::MAX) {
        return Err(WebError::Limit("CEF epoch exhausted"));
    }
    let initial_properties = arguments
        .iter()
        .find_map(|arg| arg.strip_prefix("--wlr-properties="))
        .map_or(Ok(0u64), |value| {
            value
                .parse()
                .map_err(|_| WebError::Limit("invalid initial property revision"))
        })?;
    let seed = epoch << 32;
    let startup_deadline = arguments
        .iter()
        .find_map(|arg| arg.strip_prefix(crate::CEF_STARTUP_DEADLINE_ARG))
        .and_then(|value| value.parse().ok())
        .map(Duration::from_nanos)
        .ok_or(WebError::Limit("invalid CEF startup deadline"))?;
    let width = parse("--wlr-width=", 128)?;
    let height = parse("--wlr-height=", 96)?;
    let scale120 = parse("--wlr-scale120=", 120)?;
    let frame_rate = configured_frame_rate(arguments)?;
    let viewport = crate::CefViewport::new([width, height], scale120)?;
    let (wayland, gpu_capture) = if let Some(socket) = gpu_socket {
        let render_node = identity
            .ok_or(WebError::Limit(
                "accelerated frame path requires a render node",
            ))?
            .path();
        let modifiers = FrameModifiers::from_arguments(arguments)?;
        let stub = WaylandStub::start(
            std::path::Path::new(cef_gpu_frames::WAYLAND_SOCKET),
            &render_node,
            crate::CefViewId::FIRST,
            viewport.physical_size(),
            modifiers.clone(),
        )
        .unwrap_or_else(|_| fail_gpu_path(&output, CopyFault::Startup));
        (
            Some(stub),
            Some(GpuCapture {
                socket,
                modifiers,
                fault_output: output.try_clone()?,
                rejected: AtomicU64::new(0),
                reject_streak: Mutex::new(RejectStreak::default()),
            }),
        )
    } else {
        (None, None)
    };
    let lifetime_ms = parse("--wlr-session-ms=", 20000)?;
    let lifetime = if lifetime_ms == 0 {
        None
    } else {
        Some(Duration::from_millis(u64::from(lifetime_ms)))
    };
    let local_audio = arguments
        .iter()
        .any(|argument| argument == "--wlr-local-audio");
    let mut asset_server = arguments
        .iter()
        .find_map(|argument| argument.strip_prefix("--wlr-entry="))
        .map(AssetServer::open)
        .ok_or(WebError::Limit("rooted project entry missing"))??;
    if let Some(imports) = crate::cef_imports::MountedImports::from_arguments(arguments)? {
        asset_server.install_imports(imports)?;
    }
    let mut audio_test = AudioTest {
        delay: 0,
        reload: arguments.iter().any(|arg| arg == "--wlr-audio-test-reload"),
    };
    if let Some(delay) = arguments
        .iter()
        .find_map(|argument| argument.strip_prefix("--wlr-audio-test-delay="))
    {
        let delay = delay
            .parse::<i32>()
            .map_err(|_| WebError::Limit("invalid trusted audio scheduling test"))?;
        if i64::from(delay).abs() > 500 {
            return Err(WebError::Limit("audio scheduling test delay exceeds500ms"));
        }
        audio_test.delay = delay;
    }
    if arguments.iter().any(|arg| arg == "--wlr-audio-test-no-ack") {
        audio_test.delay = 501;
    }
    let template = PageTemplate {
        target_url: asset_server.url().to_owned(),
        frame_rate,
        accelerated,
        local_audio,
        epoch,
        audio_test,
        #[cfg(debug_assertions)]
        readiness_fault: ReadinessFaultKind::parse(arguments)?,
    };
    let first = ViewParams {
        id: crate::CefViewId::FIRST,
        viewport,
        generation: seed | 1,
        properties: initial_properties,
        startup_deadline,
    };
    let transfer_trace = arguments.iter().any(|arg| arg == "--wlr-transfer-trace");
    let process = Arc::new(Process {
        gpu_capture,
        wayland,
        transfer_trace,
        paint_rate: AtomicU32::new(frame_rate),
        free_string: api.cef_string_userfree_utf16_free,
        stopping: AtomicBool::new(false),
        started: Instant::now(),
        audio: Audio::new(seed),
        problems: Mutex::new(super::page_problems::PageProblems::new(
            asset_server.url(),
            asset_server.project_files()?,
            transfer_trace,
        )),
    });
    let mut views = Views::new(template);
    if arguments
        .iter()
        .any(|arg| arg == "--wlr-startup-test-delay")
    {
        std::thread::sleep(Duration::from_millis(5500));
    }
    // SAFETY: generated zero-default settings are valid after required size set.
    let mut settings: cef_settings_t = unsafe { mem::zeroed() };
    settings.size = mem::size_of::<cef_settings_t>();
    settings.no_sandbox = 0;
    settings.windowless_rendering_enabled = 1;
    settings.log_severity = 3;
    settings.background_color = 0xff000000;
    let (_subprocess_backing, subprocess_path) = text("/app/wlr-cef-helper");
    settings.browser_subprocess_path = subprocess_path;
    let (_root_backing, root_path) = text("/tmp/cef-profile");
    settings.root_cache_path = root_path;
    let (_cache_backing, cache_path) = text("/tmp/cef-profile/cache");
    settings.cache_path = cache_path;
    let (_resources_backing, resources_path) = text("/runtime");
    settings.resources_dir_path = resources_path;
    let (_locales_backing, locales_path) = text("/runtime/locales");
    settings.locales_dir_path = locales_path;
    // SAFETY: args/settings backing strings live through initialization; callback
    // roots have stable addresses. Linux sandbox is enabled and null app is supported.
    let mut lifetime_guard = InitializedLifetime { armed: true };
    // SAFETY: guarded main-thread initialization uses live args/settings backing
    // strings and verified ABI; stable callback roots remain alive through shutdown.
    let initialized =
        unsafe { (api.cef_initialize)(&args, &settings, renderer.app(), ptr::null_mut()) };

    if initialized == 0 {
        diagnostic(format_args!(
            "CEF initialize returned false; exiting without shutdown or library unload"
        ));
        if let Some(capture) = &process.gpu_capture {
            capture.fail(CopyFault::Startup);
        }
        // process::exit skips destructors; give queued diagnostics their bounded drain.
        super::diagnostic::drain_before_exit(super::diagnostic::DRAIN_TIMEOUT);
        std::process::exit(1);
    }
    if arguments
        .iter()
        .any(|arg| arg == "--wlr-panic-after-initialize")
    {
        panic!("injected CEF main-thread panic after initialize");
    }
    if arguments
        .iter()
        .any(|arg| arg == "--wlr-close-stderr-after-initialize")
    {
        // SAFETY: the dedicated helper exclusively owns inherited stderr at fd2;
        // no Rust File owns it. This diagnostic fault affects only this subprocess.
        unsafe {
            rustix::io::close(2);
        }
    }
    diagnostic(format_args!("CEF158: initialize returned {initialized}"));
    let frame_channel = crate::cef_frames::PublishChannel::new(frame_output);
    let outcome = views.open(api, &process, first).and_then(|()| {
        run_process(
            api,
            &process,
            &mut views,
            ProcessPipes {
                control: &mut input,
                status: &mut output,
                audio: pcm_output.as_mut(),
                frames: &frame_channel,
            },
            lifetime,
            &mut asset_server,
        )
    });
    // run_process returns only once every browser has closed; the loop state of the
    // views, which owns CEF references, is gone before shutdown.
    let retired = views.into_retired();
    // SAFETY: every browser closed before this point; all view roots/View/Library
    // stay alive throughout shutdown. This executes on the original initialization
    // thread, and no later CEF function is called.
    unsafe {
        (api.cef_shutdown)();
    }
    let roots: Vec<_> = retired
        .into_iter()
        // SAFETY: cef_shutdown has just returned on this initialization thread.
        .map(|roots| unsafe { roots.check_after_shutdown() })
        .collect();
    lifetime_guard.armed = false;
    roots.into_iter().for_each(ReleasableRoots::release);
    outcome
}

/// Process parameters every view of the instance is built from.
#[derive(Debug)]
struct PageTemplate {
    target_url: String,
    /// The frame rate the user set, as the page is told.
    frame_rate: u32,
    accelerated: bool,
    local_audio: bool,
    epoch: u64,
    audio_test: AudioTest,
    #[cfg(debug_assertions)]
    readiness_fault: ReadinessFaultKind,
}

/// Parameters of one view: launch arguments for the first, `WLVC` for the others.
#[derive(Clone, Copy, Debug)]
struct ViewParams {
    id: crate::CefViewId,
    viewport: crate::CefViewport,
    generation: u64,
    properties: u64,
    /// Readiness deadline on the `readiness::now` clock, always set by the host.
    startup_deadline: Duration,
}

impl ViewParams {
    /// A view the host created, with the first-paint deadline the host set.
    fn created(create: cef_ipc::CreateView) -> Self {
        Self {
            id: create.view,
            viewport: create.viewport,
            generation: create.generation,
            properties: create.properties,
            startup_deadline: create.startup_deadline,
        }
    }
}

/// Builds the state of one view, the same way for the first and every created view.
fn build_view(
    process: &Arc<Process>,
    template: &PageTemplate,
    params: ViewParams,
    spectrum: Option<&SpectrumLevels>,
) -> Result<Arc<View>, WebError> {
    let [width, height] = params.viewport.css_size();
    let mut bridge = SpectrumBridge::new(template.audio_test);
    if let Some(levels) = spectrum {
        bridge.offer(levels);
    }
    let mut readiness = Readiness::new(params.generation);
    // The output covers the view before its browser exists. A view that grows it
    // retries a capture cropped by the old output, as after a resize.
    if process
        .wayland
        .as_ref()
        .is_some_and(|stub| stub.set_view(params.id, params.viewport.physical_size()))
    {
        readiness.resize(params.generation, super::readiness::now(), true);
    }
    Ok(Arc::new(View {
        id: params.id,
        process: Arc::clone(process),
        width: AtomicU32::new(width),
        height: AtomicU32::new(height),
        scale120: AtomicU32::new(params.viewport.scale120()),
        generation: AtomicU64::new(params.generation),
        sequence: AtomicU64::new(0),
        paint_extent: AtomicU64::new(0),
        paint_callbacks: AtomicU64::new(0),
        paint_lock_drop: AtomicU64::new(0),
        paint_no_buffer: AtomicU64::new(0),
        force_full: AtomicU64::new(1),
        browser: AtomicPtr::new(ptr::null_mut()),
        render: AtomicPtr::new(ptr::null_mut()),
        life: AtomicPtr::new(ptr::null_mut()),
        load: AtomicPtr::new(ptr::null_mut()),
        request: AtomicPtr::new(ptr::null_mut()),
        observer: AtomicPtr::new(ptr::null_mut()),
        display: AtomicPtr::new(ptr::null_mut()),
        had_document: AtomicBool::new(false),
        readiness: Mutex::new(readiness),
        // The host knows whether the first picture of a DMA-BUF browser arrived.
        start_deadline: (!template.accelerated || params.id != crate::CefViewId::FIRST)
            .then_some(params.startup_deadline),
        startup_cutoff: AtomicU64::new(0),
        document_ready: AtomicBool::new(false),
        document_revision: AtomicU64::new(0),
        property_revision: AtomicU64::new(0),
        property_fence: AtomicBool::new(false),
        properties: Mutex::new(crate::cef_property_state::Properties::new(
            params.properties,
        )),
        general: Mutex::new(crate::cef_general::General::new(template.frame_rate)?),
        media: Mutex::default(),
        activation: Mutex::new(super::activation::ActivationCapture::new()),
        activity: Mutex::new(crate::cef::activity::Activity::default()),
        activity_gate: AtomicBool::new(true),
        navigation: Mutex::new(Navigation::new(&template.target_url, true)),
        target_url: template.target_url.clone(),
        document_response: Mutex::new(None),
        closed: AtomicBool::new(false),
        renderer_terminated: OnceLock::new(),
        graphics_lost: AtomicBool::new(false),
        pool: Mutex::new(Pool {
            free: (0..3)
                .map(|_| Vec::with_capacity(MAX_FRAME_BYTES))
                .collect(),
            gpu_free: if template.accelerated {
                (0..cef_gpu_frames::SLOTS).rev().collect()
            } else {
                Vec::new()
            },
            gpu_extent: None,
            pending: None,
            held: None,
            metrics: crate::cef_metrics::PaintMetrics::default(),
            damage: crate::cef_damage::Damage::Full,
            force_transferred: 0,
        }),
        spectrum: Mutex::new(bridge),
        audio_handler: AtomicPtr::new(ptr::null_mut()),
        audio_stream: AtomicBool::new(false),
        #[cfg(debug_assertions)]
        readiness_fault: ReadinessFault::new(template.readiness_fault),
    }))
}

/// Gives `levels` to the spectrum bridge of each of `views` and keeps them as the
/// instance's latest.
fn offer_spectrum<'a>(
    latest: &mut Option<SpectrumLevels>,
    views: impl IntoIterator<Item = &'a View>,
    levels: SpectrumLevels,
) {
    for view in views {
        view.spectrum
            .lock()
            .unwrap_or_else(|_| std::process::abort())
            .offer(&levels);
    }
    *latest = Some(levels);
}

impl PageTemplate {
    /// The handler roots of `view`. With local audio every view has the audio handler:
    /// CEF asks for it only when a stream starts, so a view sound moves to later must
    /// have it from the start.
    fn roots(&self, view: &Arc<View>) -> ViewRoots {
        ViewRoots::new(view, self.accelerated, self.local_audio)
    }
}

/// A view in the turn: its loop state and the handler roots its browser uses.
struct OpenView {
    page: ViewLoop,
    roots: ViewRoots,
}

/// A view whose browser was asked to close at `since`.
struct ClosingView {
    view: OpenView,
    since: Instant,
}

/// The turn's end of the heard view's PCM: the sender that drains the process mailbox
/// into the PCM pipe, and the status of the last `WLSV` not yet written. Statuses keep
/// the order of the decisions they report: no activity status is written before that
/// status, and no further `WLSV` is handled until it is.
struct Sound {
    sender: crate::cef_pcm_wire::PcmSender,
    moved: Option<Header>,
}

impl Sound {
    /// Writes the pending sound-moved status; a full pipe retries next turn.
    fn send_moved(&mut self, status: &mut File, fault: &mut LoopFault<'_>) {
        let Some(header) = self.moved else {
            return;
        };
        match status.write(&header.encode()) {
            Ok(64) => self.moved = None,
            Err(error)
                if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
            _ => {
                self.moved = None;
                fault.replace(WebError::Limit("sound moved status channel failed"));
            }
        }
    }
}

/// Every view of the instance across turns: open pages, browsers being closed, roots
/// CEF may still reference, what a new view is built from and the sound of the heard
/// one.
struct Views {
    ids: cef_ipc::ViewIds,
    template: PageTemplate,
    /// Latest `WLAS` levels, which a view created later starts from.
    spectrum: Option<SpectrumLevels>,
    open: Vec<OpenView>,
    closing: Vec<ClosingView>,
    /// Roots of closed views until CEF drops its last reference to them.
    retiring: Vec<ViewRoots>,
    /// Views the host closed whose browser is gone, not yet reported to the host.
    released: Vec<crate::CefViewId>,
    sound: Sound,
}

impl Views {
    fn new(template: PageTemplate) -> Self {
        Self {
            ids: cef_ipc::ViewIds::launched(),
            template,
            spectrum: None,
            open: Vec::with_capacity(cef_ipc::MAX_VIEWS),
            closing: Vec::with_capacity(cef_ipc::MAX_VIEWS),
            retiring: Vec::with_capacity(cef_ipc::MAX_VIEWS),
            released: Vec::with_capacity(cef_ipc::MAX_VIEWS),
            sound: Sound {
                sender: crate::cef_pcm_wire::PcmSender::new(),
                moved: None,
            },
        }
    }

    /// A status written before a `WLSV`'s must not follow it: the activity statuses
    /// already decided, and the previous sound move's.
    fn sound_move_waits(&self) -> bool {
        self.sound.moved.is_some() || self.pages().any(|page| page.activity_reply.is_some())
    }

    /// Writes the pending sound-moved status, then advances each page's activity and
    /// page state; activity statuses wait while that status does.
    fn advance_pages(&mut self, api: &CefApi, status: &mut File, fault: &mut LoopFault<'_>) {
        let Self { open, sound, .. } = self;
        sound.send_moved(status, fault);
        let held = sound.moved.is_some();
        for open in open.iter_mut() {
            open.page
                .advance_activity(api, &mut sound.sender, status, held, fault);
            open.page.tick_page(api, fault);
        }
    }

    /// Builds the view `params` names and asks CEF for its browser.
    fn open(
        &mut self,
        api: &CefApi,
        process: &Arc<Process>,
        params: ViewParams,
    ) -> Result<(), WebError> {
        let view = build_view(process, &self.template, params, self.spectrum.as_ref())?;
        let roots = self.template.roots(&view);
        let mut frames = crate::cef_frames::FrameSender::new(view.id, self.template.epoch);
        frames.trace(process.transfer_trace);
        match ViewLoop::create_browser(api, &view, roots.client(), frames) {
            Ok(page) => {
                self.open.push(OpenView { page, roots });
                Ok(())
            }
            Err(error) => {
                self.retiring.push(roots);
                Err(error)
            }
        }
    }

    fn pages(&self) -> impl Iterator<Item = &ViewLoop> {
        self.open.iter().map(|open| &open.page)
    }

    fn pages_mut(&mut self) -> impl Iterator<Item = &mut ViewLoop> {
        self.open.iter_mut().map(|open| &mut open.page)
    }

    fn page_mut(&mut self, id: crate::CefViewId) -> Option<&mut ViewLoop> {
        self.pages_mut().find(|page| page.view.id == id)
    }

    /// Gives `levels` to the spectrum bridge of every open view and keeps them for views
    /// created later.
    fn deliver_spectrum(&mut self, levels: SpectrumLevels) {
        offer_spectrum(
            &mut self.spectrum,
            self.open.iter().map(|open| &*open.page.view),
            levels,
        );
    }

    /// Stops the page of `id` and asks CEF to close its browser.
    fn begin_close(&mut self, id: crate::CefViewId, fault: &mut LoopFault<'_>) {
        if let Some(index) = self.open.iter().position(|open| open.page.view.id == id) {
            let view = self.open.remove(index);
            self.close(view, fault);
        }
    }

    /// The instance stops: every open view closes.
    fn close_all(&mut self, fault: &mut LoopFault<'_>) {
        while let Some(view) = self.open.pop() {
            self.close(view, fault);
        }
    }

    fn close(&mut self, mut view: OpenView, fault: &mut LoopFault<'_>) {
        view.page.stop();
        view.page.close_browser(fault);
        self.closing.push(ClosingView {
            view,
            since: Instant::now(),
        });
    }

    /// Retires each view whose browser reported `before_close`: its sender and buffers
    /// go, its roots wait for CEF's last reference, and a view the host closed releases
    /// its place, which the host learns from a view-closed status. A browser not closed
    /// within 2 s aborts: CEF must never shut down with a live browser.
    fn progress_close(&mut self, fault: &mut LoopFault<'_>) {
        let mut index = 0;
        while index < self.closing.len() {
            let closing = &mut self.closing[index];
            closing.view.page.close_browser(fault);
            if !closing.view.page.closed() {
                if closing.since.elapsed() > Duration::from_secs(2) {
                    abort_with_diagnostics(super::diagnostic::DRAIN_TIMEOUT);
                }
                index += 1;
                continue;
            }
            let OpenView { page, roots } = self.closing.swap_remove(index).view;
            let view = &page.view;
            diagnostic(format_args!(
                "CEF158: stopped after {} accepted paints view={}",
                view.sequence.load(Ordering::Acquire),
                view.id.get()
            ));
            // The output no longer needs to cover the closed browser.
            if let Some(stub) = &view.process.wayland {
                stub.remove_view(view.id);
            }
            if self.ids.state(view.id) == cef_ipc::ViewState::Closing {
                match self.ids.released(view.id) {
                    Ok(()) => self.released.push(view.id),
                    Err(error) => fault.replace(error),
                }
            }
            view.pool
                .lock()
                .unwrap_or_else(|_| std::process::abort())
                .release();
            drop(page);
            self.retiring.push(roots);
        }
    }

    /// Retires closed browsers, reports released places and frees unreferenced roots.
    fn service_closing(&mut self, status: &mut File, fault: &mut LoopFault<'_>) {
        self.progress_close(fault);
        self.send_released(status, fault);
        self.release_retired();
    }

    /// Releases the roots CEF no longer references.
    fn release_retired(&mut self) {
        if !self.retiring.is_empty() {
            self.retiring = mem::take(&mut self.retiring)
                .into_iter()
                .filter_map(ViewRoots::try_release)
                .collect();
        }
    }

    /// Writes the view-closed statuses the host has not received yet, in order; a full
    /// pipe retries next turn.
    fn send_released(&mut self, status: &mut File, fault: &mut LoopFault<'_>) {
        while let Some(&view) = self.released.first() {
            match status.write(&cef_ipc::view_closed_status(view).encode()) {
                Ok(64) => {
                    self.released.remove(0);
                }
                Err(error)
                    if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) =>
                {
                    break;
                }
                _ => {
                    fault.replace(WebError::Limit("view closed status channel failed"));
                    break;
                }
            }
        }
    }

    /// No view is open or closing: the instance may shut CEF down.
    fn closed(&self) -> bool {
        self.open.is_empty() && self.closing.is_empty()
    }

    /// The status of the first view, open or closing, whose renderer ended; an error
    /// for a termination CEF 158 does not define.
    fn renderer_terminated(&self) -> Option<Result<Header, WebError>> {
        self.open
            .iter()
            .chain(self.closing.iter().map(|closing| &closing.view))
            .find_map(|open| {
                let view = &open.page.view;
                let termination = view
                    .renderer_terminated
                    .get()?
                    .ok_or(WebError::Limit("unknown CEF renderer termination"));
                Some(termination.map(|termination| {
                    diagnostic(format_args!(
                        "CEF renderer {termination} view={}",
                        view.id.get()
                    ));
                    cef_ipc::renderer_terminated_status(view.id, termination)
                }))
            })
    }

    /// Gives each open view's sender the frame ACKs addressed to it.
    fn dispatch_acks(
        &mut self,
        channel: &crate::cef_frames::PublishChannel,
    ) -> Result<(), WebError> {
        let last = self.ids.last();
        let mut senders: Vec<_> = self
            .open
            .iter_mut()
            .map(|open| &mut open.page.frames)
            .collect();
        channel.dispatch_acks(&mut senders, last)
    }

    /// The roots left for the check after `cef_shutdown`. A view still open or closing
    /// here would shut CEF down with a live browser: abort instead.
    fn into_retired(self) -> Vec<ViewRoots> {
        if !self.closed() {
            diagnostic(format_args!("CEF158: shutdown with a live browser"));
            abort_with_diagnostics(super::diagnostic::DRAIN_TIMEOUT);
        }
        self.retiring
    }
}

unsafe extern "C" fn renderer_message(
    this: *mut cef_client_t,
    browser: *mut cef_browser_t,
    frame: *mut cef_frame_t,
    source: cef_process_id_t,
    message: *mut cef_process_message_t,
) -> i32 {
    callback(|| {
        // SAFETY: CEF transfers +1 browser/frame/message references to this UI callback;
        // self is borrowed and method tables match
        // API13500. Userfree names/URLs are released once before the callback ends.
        unsafe {
            let _browser_owner = Ref::owned(browser);
            let _frame_owner = Ref::owned(frame);
            let _message_owner = Ref::owned(message);
            if source != 1 || frame.is_null() || message.is_null() {
                return 0;
            }
            let view = &(*this.cast::<Object<cef_client_t>>()).view;
            if let Some(answer) = super::media_ipc::decode(view.process.free_string, message, false)
            {
                use super::media_ipc::Message;
                if (*frame).is_main.is_some_and(|call| call(frame) != 0) {
                    if matches!(answer, Message::Listens(_)) {
                        view.process.problems().stop_words();
                    }
                    let mut media = view.media.lock().unwrap_or_else(|_| std::process::abort());
                    match answer {
                        Message::Received(ticket) => media.acknowledge(ticket),
                        Message::Listens(ticket) => media.listens(ticket),
                        Message::State(..) => {}
                    }
                }
                return 1;
            }
            if super::renderer::named_message_list(
                view.process.free_string,
                message,
                super::graphics_v8::MESSAGE,
            )
            .is_some()
            {
                if (*frame).is_main.is_some_and(|call| call(frame) != 0) {
                    view.graphics_lost.store(true, Ordering::Release);
                }
                return 1;
            }
            if let Some(report) = super::page_call::decode(view.process.free_string, message) {
                use super::page_call::Report;
                // A page can only make its own renderer say something else here.
                if (*frame).is_main.is_some_and(|call| call(frame) != 0) {
                    let mut problems = view.process.problems();
                    match report {
                        Ok(Report::Refusal { directive, address }) => {
                            problems.blocked(&directive, &address, Instant::now());
                        }
                        Ok(Report::RejectedTypeError { message }) => {
                            problems.rejected_type_error(&message, Instant::now());
                        }
                        Ok(Report::Problem { kind, message, url }) => problems.seen(
                            &super::page_problems::Seen {
                                kind,
                                message: &message,
                                url: &url,
                                line: 0,
                            },
                            Instant::now(),
                        ),
                        Err(error) => diagnostic(format_args!("{error}")),
                    }
                }
                return 1;
            }
            match super::activity_ipc::decode(view.process.free_string, message) {
                Ok(Some(super::activity_ipc::Message::Reply(ticket, applied, witness))) => {
                    if (*frame).is_main.is_some_and(|call| call(frame) != 0) {
                        let mut activity = view
                            .activity
                            .lock()
                            .unwrap_or_else(|_| std::process::abort());
                        if activity.proof_observed(ticket, applied, witness).is_err() {
                            activity.fail("browser activity renderer fence rejected");
                        }
                    }
                    return 1;
                }
                Ok(Some(_)) | Err(_) => {
                    view.process.stopping.store(true, Ordering::Release);
                    return 1;
                }
                Ok(None) => {}
            }
            match super::general_ipc::decode(view.process.free_string, message) {
                Ok(Some(general)) => {
                    use crate::cef_general::Acknowledgement;

                    if !(*frame).is_main.is_some_and(|call| call(frame) != 0) {
                        return 1;
                    }
                    let mut state = view
                        .general
                        .lock()
                        .unwrap_or_else(|_| std::process::abort());
                    let mut acknowledged = None;
                    let mut released = None;
                    let result = match general {
                        super::general_ipc::Message::Reply(ticket, outcome) => {
                            let result = state.acknowledge_with_discovery(
                                ticket,
                                outcome,
                                view.process.started.elapsed(),
                            );
                            if let Ok(Some(ack)) = result {
                                acknowledged = Some((ticket, outcome, ack));
                            }
                            result
                        }
                        super::general_ipc::Message::Released { context, process } => {
                            state.released(context, process);
                            released = Some((context, process));
                            view.activation
                                .lock()
                                .unwrap_or_else(|_| std::process::abort())
                                .released(context, process);
                            Ok(None)
                        }
                        super::general_ipc::Message::Request(_) => {
                            Err(WebError::Limit("unexpected general request direction"))
                        }
                    };
                    drop(state);
                    if let Some(page) = released {
                        let mut bridge = view
                            .spectrum
                            .lock()
                            .unwrap_or_else(|_| std::process::abort());
                        let serial = bridge.inflight;
                        if bridge.release_page(page)
                            && view.process.transfer_trace
                            && !bridge.release_reported
                        {
                            bridge.release_reported = true;
                            diagnostic(format_args!(
                                "CEF audio-context released page={}:{} pending_serial={serial:?} target_retired=true",
                                page.0, page.1
                            ));
                        }
                    }
                    if let Some((ticket, outcome, ack)) = acknowledged {
                        view.activation
                            .lock()
                            .unwrap_or_else(|_| std::process::abort())
                            .outcome(ticket, outcome);
                        match ack {
                            Acknowledgement::Applied | Acknowledgement::FirstNoListener => {
                                diagnostic(format_args!(
                                    "CEF general FPS ACK document={} fps={} attempt={} outcome={outcome:?}",
                                    ticket.document, ticket.fps, ticket.attempt
                                ));
                            }
                            Acknowledgement::NoListener => {}
                            Acknowledgement::RetryDelayCapped => {
                                diagnostic(format_args!(
                                    "CEF general FPS listener still absent document={}; retrying every {} s",
                                    ticket.document,
                                    crate::cef_general::MAX_RETRY_DELAY.as_secs()
                                ));
                            }
                        }
                    }
                    if let Err(error) = result {
                        let reason = match error {
                            WebError::Limit(reason) => reason,
                            _ => "CEF general properties not delivered",
                        };
                        view.readiness
                            .lock()
                            .unwrap_or_else(|_| std::process::abort())
                            .fail(reason);
                    }
                    return 1;
                }
                Err(_) => {
                    view.readiness
                        .lock()
                        .unwrap_or_else(|_| std::process::abort())
                        .fail("malformed general renderer acknowledgement");
                    return 1;
                }
                Ok(None) => {}
            }
            match super::property_ipc::decode(view.process.free_string, message) {
                Ok(Some(property)) => {
                    if !(*frame).is_main.is_some_and(|call| call(frame) != 0) {
                        return 1;
                    }
                    match property.content {
                        super::property_ipc::Content::Outcome(outcome) => {
                            acknowledge_properties(view, property.ticket, outcome, || {
                                view.process.started.elapsed()
                            });
                        }
                        super::property_ipc::Content::Listens => {
                            view.process.problems().stop_words();
                            view.properties
                                .lock()
                                .unwrap_or_else(|_| std::process::abort())
                                .listens(property.ticket);
                        }
                        super::property_ipc::Content::Values { .. } => {}
                    }
                    return 1;
                }
                Err(_) => {
                    view.readiness
                        .lock()
                        .unwrap_or_else(|_| std::process::abort())
                        .fail("malformed property renderer acknowledgement");
                    return 1;
                }
                Ok(None) => {}
            }
            let Some(list) = super::renderer::message_list(view.process.free_string, message)
            else {
                return 0;
            };
            if !list.get_size.is_some_and(|call| call(list.ptr()) == 9) {
                return 1;
            }
            let Some(get) = list.get_int else {
                return 1;
            };
            let kind = get(list.ptr(), 0);
            let page = (get(list.ptr(), 1), get(list.ptr(), 2));
            let mut bridge = view
                .spectrum
                .lock()
                .unwrap_or_else(|_| std::process::abort());
            let observed_old_ticket =
                if kind == 2 && bridge.test_reload && bridge.test_old_page == Some(page) {
                    bridge.inflight
                } else {
                    None
                };
            if view.process.transfer_trace && (3..=9).contains(&kind) {
                let sequence = u64::from(get(list.ptr(), 5) as u32)
                    | (u64::from(get(list.ptr(), 6) as u32) << 32);
                let valid_detail = if kind <= 7 {
                    (0..=6).contains(&get(list.ptr(), 8))
                } else if kind == 8 {
                    get(list.ptr(), 8) > 0
                } else {
                    (1..=5).contains(&get(list.ptr(), 8))
                };
                let valid = valid_detail
                    && list.get_type.is_some_and(|kind| {
                        (0..7).all(|index| kind(list.ptr(), index) == cef_value_type_t_VTYPE_INT)
                            && kind(list.ptr(), 8) == cef_value_type_t_VTYPE_INT
                            && kind(list.ptr(), 7) == cef_value_type_t_VTYPE_BOOL
                    });
                let active = bridge.inflight.is_some_and(|serial| serial == sequence);
                if valid
                    && (*frame).is_main.is_some_and(|call| call(frame) != 0)
                    && let Some(trace) = bridge.trace.as_mut()
                {
                    if kind <= 7 {
                        trace.stage(
                            page,
                            sequence,
                            kind,
                            get(list.ptr(), 8),
                            Instant::now(),
                            active,
                        );
                    } else {
                        trace.entry_observation(
                            super::renderer::AudioTraceHeader {
                                page,
                                serial: sequence,
                                generation: u64::from(get(list.ptr(), 3) as u32)
                                    | (u64::from(get(list.ptr(), 4) as u32) << 32),
                            },
                            kind,
                            get(list.ptr(), 8),
                            list.get_bool.is_some_and(|call| call(list.ptr(), 7) != 0),
                            Instant::now(),
                            active,
                        );
                    }
                }
                return 1;
            }
            if kind == 0 && (*frame).is_main.is_some_and(|call| call(frame) != 0) {
                // SAFETY: outer callback owners retain frame throughout this
                // UI-thread URL copy. New local documents use the current intent,
                // rather than being permanently tied to the initial entry URL.
                let matches = frame_url(view, frame).is_some_and(|url| {
                    view.navigation
                        .lock()
                        .unwrap_or_else(|_| std::process::abort())
                        .current(&url)
                });
                if matches {
                    if bridge.page.is_some() && bridge.page != Some(page) {
                        if !advance_document(view) {
                            return 1;
                        }
                        view.document_ready.store(false, Ordering::Release);
                        view.property_revision.store(0, Ordering::Release);
                        view.property_fence.store(false, Ordering::Release);
                        view.readiness
                            .lock()
                            .unwrap_or_else(|_| std::process::abort())
                            .context_replaced();
                        clear_pending_paints(view);
                    }
                    if bridge.test_reload && bridge.page.is_some() && bridge.page != Some(page) {
                        bridge.test_old_page = bridge.page;
                    }
                    view.properties
                        .lock()
                        .unwrap_or_else(|_| std::process::abort())
                        .context(Some((
                            page.0,
                            page.1,
                            view.document_revision.load(Ordering::Acquire),
                        )));
                    view.general
                        .lock()
                        .unwrap_or_else(|_| std::process::abort())
                        .context(Some((
                            page.0,
                            page.1,
                            view.document_revision.load(Ordering::Acquire),
                        )));
                    view.activation
                        .lock()
                        .unwrap_or_else(|_| std::process::abort())
                        .context(Some((
                            page.0,
                            page.1,
                            view.document_revision.load(Ordering::Acquire),
                        )));
                    bridge.page = Some(page);
                    bridge.reset_inflight();
                    bridge.available = false;
                    bridge.deadline = 0;
                    bridge.dirty = true;
                }
            } else if kind == 2 && bridge.page == Some(page) {
                let sequence = u64::from(get(list.ptr(), 5) as u32)
                    | (u64::from(get(list.ptr(), 6) as u32) << 32);
                if bridge.acknowledge(
                    page,
                    sequence,
                    view.process.transfer_trace.then(Instant::now),
                ) && sequence == bridge.test_sequence
                    && sequence != 0
                {
                    diagnostic(format_args!(
                        "CEF TEST audio-ack after-paint={}",
                        view.sequence.load(Ordering::Acquire)
                    ));
                    with_host(view, |host| {
                        if let Some(invalidate) = (*host).invalidate {
                            invalidate(host, 0);
                        }
                    });
                }
            }
            if let Some(active) = observed_old_ticket {
                if bridge.inflight != Some(active) {
                    abort_with_diagnostics(CALLBACK_DRAIN_TIMEOUT);
                }
                diagnostic(format_args!(
                    "CEF TEST old-context ACK ignored active={active}"
                ));
            }
            1
        }
    })
}

fn acknowledge_properties(
    view: &View,
    ticket: crate::cef_property_state::Ticket,
    outcome: crate::cef_property_state::Outcome,
    now: impl FnOnce() -> Duration,
) {
    use crate::cef_general::Acknowledgement;

    let log_ack = |applied| {
        diagnostic(format_args!(
            "CEF property ACK document={} desired={} outcome={outcome:?} applied={applied}",
            ticket.document, ticket.revision
        ));
    };
    let mut properties = view
        .properties
        .lock()
        .unwrap_or_else(|_| std::process::abort());
    let old = properties.revision();
    match properties.acknowledge_with_discovery(ticket, outcome, now()) {
        Ok(Some(ack)) => {
            let applied = properties.revision();
            drop(properties);
            match ack {
                Acknowledgement::Applied | Acknowledgement::FirstNoListener => log_ack(applied),
                Acknowledgement::NoListener => {}
                Acknowledgement::RetryDelayCapped => {
                    diagnostic(format_args!(
                        "CEF property listener still absent document={} desired={}; retrying every {} s",
                        ticket.document,
                        ticket.revision,
                        crate::cef_general::MAX_RETRY_DELAY.as_secs()
                    ));
                }
            }
            if applied != old {
                view.property_revision.store(applied, Ordering::Release);
                view.document_ready.store(false, Ordering::Release);
                view.readiness
                    .lock()
                    .unwrap_or_else(|_| std::process::abort())
                    .context_replaced();
                clear_pending_paints(view);
            }
            // Actual OnPaint dropped behind the fence already requests full coverage.
            // An unchanged NoListener ACK alone is not a new paint/damage request.
            view.property_fence.store(false, Ordering::Release);
        }
        Ok(None) => {}
        Err(error) => {
            drop(properties);
            if matches!(error, WebError::Browser(_)) {
                log_ack(old);
            }
            let reason = match error {
                WebError::Limit(reason) => reason,
                _ => "CEF user properties not delivered",
            };
            view.readiness
                .lock()
                .unwrap_or_else(|_| std::process::abort())
                .fail(reason);
        }
    }
}

fn send_activity_command(view: &View, message: &str) -> bool {
    let mut sent = false;
    with_host(view, |host| {
        // SAFETY: live UI-thread host borrows the bounded trusted JSON until return.
        unsafe {
            sent = (*host)
                .send_dev_tools_message
                .is_some_and(|send| send(host, message.as_ptr().cast(), message.len()) != 0);
        }
    });
    sent
}

struct PendingActivity {
    serial: u64,
    paused: bool,
}

impl PendingActivity {
    /// A pause waits until the page is shown and has answered all it was asked.
    fn can_dispatch(&self, shown: bool, quiescent: impl FnOnce() -> bool) -> bool {
        !self.paused || shown && quiescent()
    }
}

/// Gives the page of `view` up: the next turn hands the instance over to recovery,
/// and the last frame stays on screen (decision `web/late-page-is-waited-for`).
fn give_up(
    view: &View,
    termination: cef_ipc::RendererTermination,
    reason: std::fmt::Arguments<'_>,
) {
    if view.renderer_terminated.set(Some(termination)).is_ok() {
        diagnostic(format_args!("{reason} view={}", view.id.get()));
    }
}

/// What the page of `view` owes now. `change` is the number of the pause or return the
/// host waits for.
fn page_now(view: &View, change: Option<u64>) -> Page {
    let (engaged, paused) = {
        let activity = view
            .activity
            .lock()
            .unwrap_or_else(|_| std::process::abort());
        (activity.engaged(), activity.paused())
    };
    let (picture, answers) = {
        let readiness = view
            .readiness
            .lock()
            .unwrap_or_else(|_| std::process::abort());
        if !readiness.shown() {
            return Page::Starting;
        }
        (readiness.owes(), readiness.answers())
    };
    if paused && change.is_none() {
        return Page::Paused;
    }
    // Nobody asks for a picture between the first step of a pause and the last one of
    // the return, nor for one of new settings once a pause is wanted.
    let picture = {
        let activation = view
            .activation
            .lock()
            .unwrap_or_else(|_| std::process::abort());
        let settings = activation.holding()
            || activation.wanted() && view.activity_gate.load(Ordering::Acquire);
        !engaged && (picture || settings)
    };
    Page::Shown(Owed {
        properties: view
            .properties
            .lock()
            .unwrap_or_else(|_| std::process::abort())
            .owes(),
        general: view
            .general
            .lock()
            .unwrap_or_else(|_| std::process::abort())
            .owes(),
        picture: picture.then_some(answers),
        spectrum: view
            .spectrum
            .lock()
            .unwrap_or_else(|_| std::process::abort())
            .owes(),
        change,
    })
}

/// The last word of the trace on a block of the spectrum the page never answered.
fn report_silent_spectrum(view: &View) {
    let mut bridge = view
        .spectrum
        .lock()
        .unwrap_or_else(|_| std::process::abort());
    if view.process.transfer_trace
        && let Some(trace) = bridge.trace.as_mut()
        && let Some(line) = trace.fault(Instant::now())
    {
        diagnostic(format_args!("{line}"));
    }
}

fn tick_activity(
    api: &CefApi,
    view: &View,
    pending: &mut Option<PendingActivity>,
    shown: bool,
) -> Result<(), WebError> {
    let page = view
        .spectrum
        .lock()
        .unwrap_or_else(|_| std::process::abort())
        .page;
    let document = view.document_revision.load(Ordering::Acquire);
    view.activity
        .lock()
        .unwrap_or_else(|_| std::process::abort())
        .check(document, page)?;
    if let Some(request) = pending {
        let can_dispatch = request.can_dispatch(shown, || {
            view.readiness
                .lock()
                .unwrap_or_else(|_| std::process::abort())
                .ready()
                && view
                    .properties
                    .lock()
                    .unwrap_or_else(|_| std::process::abort())
                    .quiescent()
                && view
                    .general
                    .lock()
                    .unwrap_or_else(|_| std::process::abort())
                    .quiescent()
                && view
                    .activation
                    .lock()
                    .unwrap_or_else(|_| std::process::abort())
                    .quiescent()
                && view
                    .spectrum
                    .lock()
                    .unwrap_or_else(|_| std::process::abort())
                    .inflight
                    .is_none()
        });
        if can_dispatch
            && document != 0
            && let Some((context, process)) = page
        {
            view.activity
                .lock()
                .unwrap_or_else(|_| std::process::abort())
                .request(super::activity_ipc::Ticket {
                    context,
                    process,
                    document,
                    serial: request.serial,
                    paused: request.paused,
                })?;
            *pending = None;
        }
    }
    let visible = view
        .activity
        .lock()
        .unwrap_or_else(|_| std::process::abort())
        .take_visibility();
    if let Some(visible) = visible {
        let mut result = Err(WebError::Limit("activity OSR visibility API unavailable"));
        with_host(view, |host| {
            // SAFETY: exact generated pinned OSR host, UI-thread synchronous call.
            unsafe {
                if let Some(hide) = (*host).was_hidden {
                    hide(host, i32::from(!visible));
                    result = Ok(());
                }
            }
        });
        result?;
    }
    let needs = view
        .activity
        .lock()
        .unwrap_or_else(|_| std::process::abort())
        .needs_command();
    if needs {
        let id = view
            .readiness
            .lock()
            .unwrap_or_else(|_| std::process::abort())
            .reserve_id()
            .ok_or(WebError::Limit("activity DevTools ID exhausted"))?;
        let message = view
            .activity
            .lock()
            .unwrap_or_else(|_| std::process::abort())
            .command(id)
            .ok_or(WebError::Limit("activity command state changed"))?;
        if !send_activity_command(view, &message) {
            return Err(WebError::Limit("browser activity DevTools command refused"));
        }
    }
    let barrier = view
        .activity
        .lock()
        .unwrap_or_else(|_| std::process::abort())
        .barrier();
    if let Some(ticket) = barrier {
        let browser = view.browser.load(Ordering::Acquire);
        if browser.is_null() {
            return Err(WebError::Limit("activity browser unavailable"));
        }
        // SAFETY: retained UI-thread browser; getter returns+1 frame; typed fixed
        // message has no authored payload and transfers its message reference.
        unsafe {
            let frame = (*browser)
                .get_main_frame
                .and_then(|get| Ref::owned(get(browser)))
                .ok_or(WebError::Limit("activity main frame unavailable"))?;
            super::activity_ipc::send(
                api,
                frame.ptr(),
                super::activity_ipc::Message::Request(ticket),
            )?;
        }
    }
    Ok(())
}

fn tick_properties(api: &CefApi, view: &View) -> Result<(), WebError> {
    let (loaded, capture_cycle_ready) = {
        let ready = view
            .readiness
            .lock()
            .unwrap_or_else(|_| std::process::abort());
        (ready.loaded(), ready.ready())
    };
    let property_dispatch_allowed = view
        .activation
        .lock()
        .unwrap_or_else(|_| std::process::abort())
        .property_dispatch_allowed();
    // Native/output gates are distinct: initial properties must settle before
    // readiness can complete, even if App requested pause before its first poll.
    // Once Activity leaves Idle, no new authored property callback is allowed.
    let bootstrap_allowed = view
        .activity
        .lock()
        .unwrap_or_else(|_| std::process::abort())
        .bootstrap_properties_allowed();
    let delivery = view
        .properties
        .lock()
        .unwrap_or_else(|_| std::process::abort())
        .request(
            view.process.started.elapsed(),
            loaded
                && property_dispatch_allowed
                && (view.activity_gate.load(Ordering::Acquire) || bootstrap_allowed),
            capture_cycle_ready,
        )?;
    let Some(delivery) = delivery else {
        return Ok(());
    };
    // Set before native send: no property invocation can race an old-tag OnPaint.
    view.property_fence.store(true, Ordering::Release);
    let browser = view.browser.load(Ordering::Acquire);
    if browser.is_null() {
        return Err(WebError::Limit("property delivery has no live browser"));
    }
    // SAFETY: UI-thread retained browser until BeforeClose. Getter owns+1 frame;
    // property message copies bounded data and transfers its message reference.
    unsafe {
        let frame = (*browser)
            .get_main_frame
            .and_then(|get| Ref::owned(get(browser)))
            .ok_or(WebError::Limit("property delivery has no main frame"))?;
        let values = super::property_ipc::Outgoing::Values {
            bytes: &delivery.bytes,
            words_stopped: view.process.problems().words_stopped(),
        };
        super::property_ipc::send(api, frame.ptr(), delivery.ticket, values)?;
    }
    Ok(())
}

fn activation_view(view: &View) -> super::activation::View {
    super::activation::View {
        generation: view.generation.load(Ordering::Acquire),
        document: view.document_revision.load(Ordering::Acquire),
        properties: view.property_revision.load(Ordering::Acquire),
    }
}
fn next_transport_sequence(view: &View) -> Result<u64, WebError> {
    view.sequence
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |old| {
            old.checked_add(1)
        })
        .map(|old| old + 1)
        .map_err(|_| WebError::Limit("CEF transport sequence exhausted"))
}
fn activation_published(view: &View, sequence: u64) -> Result<(), WebError> {
    let published = {
        let mut activation = view
            .activation
            .lock()
            .unwrap_or_else(|_| std::process::abort());
        activation.published(sequence)
    };
    if !published {
        return Ok(());
    }
    let mut pool = view.pool.lock().unwrap_or_else(|_| std::process::abort());
    if let Some(mut ordinary) = pool.held.take() {
        let next = match next_transport_sequence(view) {
            Ok(next) => next,
            Err(error) => {
                pool.recycle(ordinary.pixels);
                return Err(error);
            }
        };
        // New transport ordinal only: old bytes/timestamp remain ordinary data,
        // without post-General content/commit provenance or activation receipt.
        ordinary.header.sequence = next;
        ordinary.activation = 0;
        if let Some(old) = pool.pending.replace(ordinary) {
            pool.recycle(old.pixels);
        }
    }
    pool.damage = crate::cef_damage::Damage::Full;
    Ok(())
}
/// A page already shown gave its settings another answer, as when it registers the
/// listener late: captures it once more, so a Draw with their effect is named.
fn tick_activation(
    view: &View,
    sender: &mut crate::cef_frames::FrameSender,
) -> Result<(), WebError> {
    let shown = view.document_ready.load(Ordering::Acquire)
        && view
            .readiness
            .lock()
            .unwrap_or_else(|_| std::process::abort())
            .ready();
    let ready = shown
        && view.activity_gate.load(Ordering::Acquire)
        && !view.property_fence.load(Ordering::Acquire);
    {
        let activation = view
            .activation
            .lock()
            .unwrap_or_else(|_| std::process::abort());
        if !ready || !activation.needs_capture(activation_view(view)) {
            return Ok(());
        }
    }
    let id = view
        .readiness
        .lock()
        .unwrap_or_else(|_| std::process::abort())
        .reserve_id()
        .ok_or(WebError::Limit("CEF activation request ID exhausted"))?;
    begin_activation(view, sender, id)?;
    if !send_capture(view, id) {
        return Err(WebError::Limit("CEF activation capture request failed"));
    }
    Ok(())
}

/// Makes capture `id` the one after which a Draw shows the page with its settings.
fn begin_activation(
    view: &View,
    sender: &mut crate::cef_frames::FrameSender,
    id: i32,
) -> Result<(), WebError> {
    let snapshot = activation_view(view);
    let floor = view.sequence.load(Ordering::Acquire);
    let request = view
        .activation
        .lock()
        .unwrap_or_else(|_| std::process::abort())
        .begin(id, snapshot, floor)
        .ok_or(WebError::Limit("CEF activation operation missing"))?;
    // Old pending pixels may not replace the qualifying Draw; later Draws wait in the
    // held slot until it is published.
    {
        let mut pool = view.pool.lock().unwrap_or_else(|_| std::process::abort());
        if let Some(old) = pool.pending.take() {
            pool.recycle(old.pixels);
        }
        if let Some(old) = pool.held.take() {
            pool.recycle(old.pixels);
        }
        pool.damage = crate::cef_damage::Damage::Full;
    }
    sender.activation_pending(
        snapshot.generation,
        snapshot.document,
        snapshot.properties,
        floor,
    )?;
    diagnostic(format_args!(
        "CEF activation capture id={id} kind={} document={} request_after_dispatch=true commit_feedback=unavailable",
        request.kind, snapshot.document
    ));
    Ok(())
}

fn send_capture(view: &View, id: i32) -> bool {
    let message = super::readiness::capture_message(id);
    let mut sent = false;
    with_host(view, |host| {
        // SAFETY: live UI-thread host; CEF copies this bounded message during the call.
        unsafe {
            if let Some(send) = (*host).send_dev_tools_message {
                sent = send(host, message.as_ptr().cast(), message.len()) != 0;
            }
        }
    });
    sent
}

fn general_request(
    view: &View,
    ready: bool,
    now: Duration,
) -> Result<Option<crate::cef_general::Ticket>, WebError> {
    // Always service the existing inflight deadline; only new direct authored
    // IPC dispatch is gated from the moment pause intent is admitted.
    view.general
        .lock()
        .unwrap_or_else(|_| std::process::abort())
        .request(now, ready && view.activity_gate.load(Ordering::Acquire))
}

fn tick_general(api: &CefApi, view: &View) -> Result<(), WebError> {
    // Before the first Draw: one capture then covers the properties and this message.
    let ready = view
        .readiness
        .lock()
        .unwrap_or_else(|_| std::process::abort())
        .loaded()
        && view
            .properties
            .lock()
            .unwrap_or_else(|_| std::process::abort())
            .capture_ready()
        && !view.property_fence.load(Ordering::Acquire);
    let ticket = general_request(view, ready, view.process.started.elapsed())?;
    let Some(ticket) = ticket else {
        return Ok(());
    };
    let browser = view.browser.load(Ordering::Acquire);
    if browser.is_null() {
        return Err(WebError::Limit("general delivery has no live browser"));
    }
    // SAFETY: UI-thread browser retained until BeforeClose; getter returns +1,
    // integer-only send transfers a fresh message, no V8/lock crosses this call.
    unsafe {
        let frame = (*browser)
            .get_main_frame
            .and_then(|get| Ref::owned(get(browser)))
            .ok_or(WebError::Limit("general delivery has no main frame"))?;
        super::general_ipc::send(
            api,
            frame.ptr(),
            super::general_ipc::Message::Request(ticket),
        )?;
    }
    Ok(())
}

fn tick_media(api: &CefApi, view: &View) {
    if view.process.stopping.load(Ordering::Acquire) || !view.activity_gate.load(Ordering::Acquire)
    {
        return;
    }
    let page = view
        .spectrum
        .lock()
        .unwrap_or_else(|_| std::process::abort())
        .page;
    let Some((context, process)) = page else {
        return;
    };
    let document = view.document_revision.load(Ordering::Acquire);
    let next = view
        .media
        .lock()
        .unwrap_or_else(|_| std::process::abort())
        .next((context, process, document));
    let Some((ticket, update)) = next else { return };
    let state = super::media_ipc::Outgoing::State {
        bytes: &update.bytes,
        words_stopped: view.process.problems().words_stopped(),
    };
    let browser = view.browser.load(Ordering::Acquire);
    let sent = !browser.is_null() && {
        // SAFETY: the UI thread owns the live browser through BeforeClose.
        // The getter supplies an owned current main frame; send transfers a
        // bounded message, with no Rust lock or V8 handle crossing this call.
        unsafe {
            (*browser)
                .get_main_frame
                .and_then(|get| Ref::owned(get(browser)))
                .filter(|frame| {
                    frame_url(view, frame.ptr()).is_some_and(|url| {
                        view.navigation
                            .lock()
                            .unwrap_or_else(|_| std::process::abort())
                            .current(&url)
                    })
                })
                .and_then(|frame| super::media_ipc::send(api, frame.ptr(), ticket, state))
                .is_some()
        }
    };
    if !sent {
        view.media
            .lock()
            .unwrap_or_else(|_| std::process::abort())
            .send_failed(ticket);
    }
}

fn tick_spectrum(api: &CefApi, view: &View) -> Result<(), WebError> {
    let outgoing = {
        let mut bridge = view
            .spectrum
            .lock()
            .unwrap_or_else(|_| std::process::abort());
        if bridge.available && crate::audio::monotonic_nanos() > bridge.deadline {
            bridge.available = false;
            bridge.dirty = true;
        }
        if !view.activity_gate.load(Ordering::Acquire)
            || !view.document_ready.load(Ordering::Acquire)
            || bridge.inflight.is_some()
            || !bridge.dirty
            || bridge.last_sent.elapsed() < Duration::from_millis(34)
        {
            return Ok(());
        }
        let Some(page) = bridge.page else {
            return Ok(());
        };
        bridge.serial = bridge
            .serial
            .checked_add(1)
            .ok_or(WebError::Limit("spectrum serial exhausted"))?;
        let delay = if bridge.available {
            mem::take(&mut bridge.test_delay)
        } else {
            0
        };
        if delay != 0 {
            bridge.test_sequence = bridge.serial;
        }
        let outgoing = (
            page,
            bridge.generation,
            bridge.serial,
            bridge.available,
            bridge.levels,
            bridge.deadline,
            delay,
            if bridge.test_reload && !bridge.test_replayed {
                let old = bridge.test_old_page;
                bridge.test_replayed = old.is_some();
                old
            } else {
                None
            },
        );
        let now = Instant::now();
        bridge.trace = view
            .process
            .transfer_trace
            .then(|| SpectrumTrace::new(page, bridge.serial, bridge.generation, now));
        bridge.inflight = Some(bridge.serial);
        bridge.last_sent = Instant::now();
        bridge.dirty = false;
        outgoing
    };
    let browser = view.browser.load(Ordering::Acquire);
    if browser.is_null() {
        if view.process.transfer_trace
            && let Some(trace) = view
                .spectrum
                .lock()
                .unwrap_or_else(|_| std::process::abort())
                .trace
                .as_mut()
        {
            trace.dispatch = "no_browser";
        }
        return Ok(());
    }
    if view.process.transfer_trace
        && let Some(trace) = view
            .spectrum
            .lock()
            .unwrap_or_else(|_| std::process::abort())
            .trace
            .as_mut()
    {
        trace.dispatch = "no_main_frame";
    }
    // SAFETY: browser's retained UI-thread reference remains live until BeforeClose.
    // get_main_frame returns one owned reference; send copies bounded scalar data.
    unsafe {
        if let Some(frame) = (*browser)
            .get_main_frame
            .and_then(|call| super::refs::Ref::owned(call(browser)))
        {
            if let Some(old) = outgoing.7 {
                // Test-only bounded replay: no old V8 pointer survives navigation.
                // The fresh positive payload targets the disposed context identity.
                super::renderer::send(
                    api,
                    frame.ptr(),
                    super::renderer::Envelope {
                        kind: 1,
                        context: old.0,
                        renderer_pid: old.1,
                        generation: outgoing.1,
                        sequence: outgoing.2,
                        available: true,
                        delay_ms: 0,
                    },
                    Some((&[1.0; 128], crate::audio::monotonic_nanos() + 250_000_000)),
                );
            }
            let envelope = super::renderer::Envelope {
                kind: 1,
                context: outgoing.0.0,
                renderer_pid: outgoing.0.1,
                generation: outgoing.1,
                sequence: outgoing.2,
                available: outgoing.3,
                delay_ms: outgoing.6,
            };
            if view.process.transfer_trace {
                let outcome = super::renderer::send_traced(
                    api,
                    frame.ptr(),
                    envelope,
                    Some((&outgoing.4, outgoing.5)),
                );
                if let Some(trace) = view
                    .spectrum
                    .lock()
                    .unwrap_or_else(|_| std::process::abort())
                    .trace
                    .as_mut()
                {
                    trace.dispatch = "main_frame";
                    trace.send = Some(outcome);
                }
            } else {
                super::renderer::send(api, frame.ptr(), envelope, Some((&outgoing.4, outgoing.5)));
            }
        }
    }
    Ok(())
}

/// The pending error of the helper loop and the stop it raises. Each site keeps its own
/// precedence: `replace` overwrites an earlier error, `keep` preserves the first one.
struct LoopFault<'a> {
    stopping: &'a AtomicBool,
    error: Option<WebError>,
}

impl LoopFault<'_> {
    fn stop(&self) {
        self.stopping.store(true, Ordering::Release);
    }
    fn replace(&mut self, error: WebError) {
        self.error = Some(error);
        self.stop();
    }
    fn keep(&mut self, error: WebError) {
        self.error.get_or_insert(error);
        self.stop();
    }
}

/// What the fd3 parser does with its buffer after a view handled the message at its head.
enum ControlStep {
    /// The message is incomplete: keep the bytes until the next read.
    Wait,
    /// Drop this many bytes and parse the next message.
    Next(usize),
    /// Drop this many bytes and stop parsing for this turn.
    Halt(usize),
    /// Discard the whole buffer and stop parsing for this turn.
    Reject,
}

/// Loop state of one browser page: its frame sender, control assemblers, pointer, activity
/// handshake and readiness bookkeeping. It reads no control pipe and owns no status pipe.
struct ViewLoop {
    view: Arc<View>,
    observer_registration: Option<Ref<cef_registration_t>>,
    readiness_revision: u64,
    last_damage_request: u64,
    last_geometry: Option<(u64, bool, u64)>,
    geometry_reports: u32,
    property_status_sent: Option<(
        crate::cef_property_state::Ticket,
        crate::cef_property_state::Outcome,
    )>,
    activity_input: Option<PendingActivity>,
    activity_serial: u64,
    activity_reply: Option<Header>,
    activity_release_sent: bool,
    initial_ready: Option<Instant>,
    duty: PageDuty,
    close_requested: bool,
    /// A media update completed by this turn's controls, applied at the end of the turn.
    media_update: Option<crate::cef_media_wire::Encoded>,
    pointer: crate::cef_pointer::Native,
    media_chunks: crate::cef_media_wire::Assembly,
    property_chunks: crate::cef_property_wire::Assembly,
    frames: crate::cef_frames::FrameSender,
}

impl ViewLoop {
    fn create_browser(
        api: &CefApi,
        view: &Arc<View>,
        client: *mut cef_client_t,
        frames: crate::cef_frames::FrameSender,
    ) -> Result<Self, WebError> {
        // SAFETY: generated C POD window/browser settings have documented zero defaults.
        let mut window: cef_window_info_t = unsafe { mem::zeroed() };
        window.size = mem::size_of::<cef_window_info_t>();
        window.windowless_rendering_enabled = 1;
        window.shared_texture_enabled = i32::from(view.process.gpu_capture.is_some());
        window.runtime_style = 2;
        // SAFETY: generated C POD with size initialized immediately.
        let mut browser_settings: cef_browser_settings_t = unsafe { mem::zeroed() };
        browser_settings.size = mem::size_of::<cef_browser_settings_t>();
        let paint_rate = view.process.paint_rate.load(Ordering::Acquire);
        browser_settings.windowless_frame_rate = paint_rate.cast_signed();
        diagnostic(format_args!("CEF158 windowless_frame_rate={paint_rate}"));
        browser_settings.background_color = 0xff000000;
        let url = &view.target_url;
        let (_url_backing, url) = text(url);
        // SAFETY: verified generated API, initialized main thread, live stable retained
        // client root. CEF copies window/settings/url during this async creation call.
        // SAFETY: preserve the Rust client root while transferring an additional CAPI argument reference.
        unsafe {
            add_ref::<cef_client_t>(client.cast());
        }
        // SAFETY: initialized UI thread, verified ABI/PODs and the retained transferred client reference above.
        if unsafe {
            (api.cef_browser_host_create_browser)(
                &window,
                client,
                &url,
                &browser_settings,
                ptr::null_mut(),
                ptr::null_mut(),
            )
        } == 0
        {
            if let Some(capture) = &view.process.gpu_capture {
                capture.fail(CopyFault::Startup);
            }
            return Err(WebError::Browser("CEF browser creation refused".into()));
        }
        diagnostic(format_args!(
            "CEF158: browser creation accepted, pumping UI loop view={}",
            view.id.get()
        ));
        Ok(Self {
            view: Arc::clone(view),
            observer_registration: None,
            readiness_revision: view
                .readiness
                .lock()
                .unwrap_or_else(|_| std::process::abort())
                .revision(),
            last_damage_request: view.force_full.load(Ordering::Acquire),
            last_geometry: None,
            geometry_reports: 0,
            property_status_sent: None,
            activity_input: None,
            activity_serial: 0,
            activity_reply: None,
            activity_release_sent: false,
            initial_ready: None,
            duty: PageDuty::new(view.start_deadline),
            close_requested: false,
            media_update: None,
            pointer: crate::cef_pointer::Native::default(),
            media_chunks: crate::cef_media_wire::Assembly::default(),
            property_chunks: crate::cef_property_wire::Assembly::default(),
            frames,
        })
    }

    fn report_transfer(&self) {
        let view = &*self.view;
        let m = {
            let pool = view.pool.lock().unwrap_or_else(|_| std::process::abort());
            pool.metrics
        };
        diagnostic(format_args!(
            "CEF-transfer side=OnPaint elapsed_ns={} callbacks={} lock_drop={} no_buffer={} snapshots={} rect_area_sum={} bbox_area={} canvas_area={} invalid_damage={} full_copy_bytes={} full_copy_ns={} pending_replacements={} forced_full={} view={}",
            view.process.started.elapsed().as_nanos(),
            view.paint_callbacks.load(Ordering::Relaxed),
            view.paint_lock_drop.load(Ordering::Relaxed),
            view.paint_no_buffer.load(Ordering::Relaxed),
            m.snapshots,
            m.rect_area_sum,
            m.bbox_area,
            m.canvas_area,
            m.invalid_damage,
            m.copy_bytes,
            m.copy_ns,
            m.pending_replacements,
            m.forced_full,
            view.id.get()
        ));
    }

    fn watch_document(&self, server: &mut AssetServer) -> Result<(), WebError> {
        let navigation = self
            .view
            .navigation
            .lock()
            .unwrap_or_else(|_| std::process::abort());
        server.watch_document(self.view.id, navigation.revision(), Some(navigation.url()))
    }

    fn accept_document_response(&self, response: crate::cef_http::DocumentResponse) {
        *self
            .view
            .document_response
            .lock()
            .unwrap_or_else(|_| std::process::abort()) = Some(response);
    }

    fn apply_readiness_revision(&mut self, fault: &mut LoopFault<'_>) {
        let view = &*self.view;
        let revision = view
            .readiness
            .lock()
            .unwrap_or_else(|_| std::process::abort())
            .revision();
        if revision == self.readiness_revision {
            return;
        }
        self.readiness_revision = revision;
        view.activation
            .lock()
            .unwrap_or_else(|_| std::process::abort())
            .cancel_view();
        self.frames.discard_unpublished();
        let document = view.document_revision.load(Ordering::Acquire);
        if document != 0
            && let Err(error) = self.frames.document_pending(
                view.generation.load(Ordering::Acquire),
                document,
                view.property_revision.load(Ordering::Acquire),
            )
        {
            fault.replace(error);
        }
    }

    fn tick_readiness(&mut self, fault: &mut LoopFault<'_>) {
        let view = &*self.view;
        if self.observer_registration.is_none() && !view.browser.load(Ordering::Acquire).is_null() {
            let mut registration = None;
            with_host(view, |host| {
                // SAFETY: exact generated API13500 method, UI-thread live host.
                // Observer argument transfers an additional ref; the root stays
                // alive through shutdown. Returned registration is owned +1.
                unsafe {
                    if let Some(add) = (*host).add_dev_tools_message_observer {
                        let observer = view.observer.load(Ordering::Acquire);
                        add_ref::<cef_dev_tools_message_observer_t>(observer.cast());
                        registration = Ref::owned(add(host, observer));
                    }
                }
            });
            self.observer_registration = registration;
            if self.observer_registration.is_none() {
                view.readiness
                    .lock()
                    .unwrap_or_else(|_| std::process::abort())
                    .fail("CEF DevTools observer registration failed");
            }
        }
        let request = {
            let activity_engaged = view
                .activity
                .lock()
                .unwrap_or_else(|_| std::process::abort())
                .engaged();
            let mut ready = view
                .readiness
                .lock()
                .unwrap_or_else(|_| std::process::abort());
            let now = super::readiness::now();
            let properties_ready = view
                .properties
                .lock()
                .unwrap_or_else(|_| std::process::abort())
                .capture_ready();
            // A pending pause sends the page no more messages.
            let general_ready = !view.activity_gate.load(Ordering::Acquire)
                || view
                    .activation
                    .lock()
                    .unwrap_or_else(|_| std::process::abort())
                    .settings_delivered();
            ready.tick(Tick {
                activity_engaged,
                settings_delivered: properties_ready && general_ready,
                now,
                paint_floor: view.sequence.load(Ordering::Acquire),
            })
        };
        if let Some(request) = request {
            #[cfg(debug_assertions)]
            {
                // Keeps the first request only.
                let _ = view.readiness_fault.old_id.compare_exchange(
                    0,
                    request.id,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
            }
            diagnostic(format_args!(
                "CEF startup capture id={} revision={} generation={} presentation_feedback=unavailable view={}",
                request.id,
                request.revision,
                request.generation,
                view.id.get()
            ));
            let activates = view
                .activation
                .lock()
                .unwrap_or_else(|_| std::process::abort())
                .needs_capture(activation_view(view));
            if activates
                && view.activity_gate.load(Ordering::Acquire)
                && let Err(error) = begin_activation(view, &mut self.frames, request.id)
            {
                fault.replace(error);
            }
            let sent = send_capture(view, request.id);
            if !sent {
                view.readiness
                    .lock()
                    .unwrap_or_else(|_| std::process::abort())
                    .fail("CEF startup capture request refused");
            }
        }
        let readiness_fault = view
            .readiness
            .lock()
            .unwrap_or_else(|_| std::process::abort())
            .fault();
        if let Some(reason) = readiness_fault {
            fault.replace(WebError::Limit(reason));
        }
    }

    /// Gives up a page that has kept the engine waiting for longer than any page may.
    fn check_duty(&mut self, fault: &mut LoopFault<'_>) {
        let view = &*self.view;
        let changing = {
            let activity = view
                .activity
                .lock()
                .unwrap_or_else(|_| std::process::abort());
            activity.engaged() && !activity.paused()
        };
        let change = (self.activity_input.is_some() || changing).then_some(self.activity_serial);
        let page = page_now(view, change);
        let answer = match self.duty.overdue(page, super::readiness::now()) {
            None => return,
            // Nobody has seen this browser yet: the wallpaper before it comes back.
            Some(Debt::Start) if view.id == crate::CefViewId::FIRST => {
                fault.replace(WebError::Limit("CEF startup capture deadline exceeded"));
                return;
            }
            Some(Debt::Change) => {
                let progress = view
                    .activity
                    .lock()
                    .unwrap_or_else(|_| std::process::abort())
                    .progress();
                return give_up(
                    view,
                    cef_ipc::RendererTermination::ActivityFailed,
                    format_args!("browser activity timeout: {progress}"),
                );
            }
            Some(Debt::Start) => "first picture",
            Some(Debt::Properties) => "property ACK",
            Some(Debt::General) => "general property ACK",
            Some(Debt::Picture) => "picture",
            Some(Debt::Spectrum) => {
                report_silent_spectrum(view);
                "audio ACK"
            }
        };
        give_up(
            view,
            cef_ipc::RendererTermination::Unresponsive,
            format_args!("renderer {answer} timeout"),
        );
    }

    fn request_full_repaint(&mut self) {
        let view = &*self.view;
        let requested = view.force_full.load(Ordering::Acquire);
        if requested != self.last_damage_request
            && !view.property_fence.load(Ordering::Acquire)
            && !view.process.stopping.load(Ordering::Acquire)
            && (view.document_ready.load(Ordering::Acquire)
                || view
                    .readiness
                    .lock()
                    .unwrap_or_else(|_| std::process::abort())
                    .waiting_for_draw())
        {
            self.last_damage_request = requested;
            with_host(view, |host| {
                // SAFETY: UI thread live host; request a fresh full snapshot after a
                // skipped callback even if the authored page is now static.
                unsafe {
                    if let Some(invalidate) = (*host).invalidate {
                        invalidate(host, 0);
                    }
                }
            });
        }
    }

    fn report_geometry(&mut self) {
        let view = &*self.view;
        let geometry = (
            view.paint_extent.load(Ordering::Acquire),
            view.document_ready.load(Ordering::Acquire),
            view.generation.load(Ordering::Acquire),
        );
        if geometry.0 == 0 || self.last_geometry == Some(geometry) {
            return;
        }
        self.last_geometry = Some(geometry);
        if self.geometry_reports < 16 {
            self.geometry_reports += 1;
            let css = [
                view.width.load(Ordering::Acquire),
                view.height.load(Ordering::Acquire),
            ];
            let scale = view.scale120.load(Ordering::Acquire);
            let actual = [(geometry.0 >> 32) as u32, geometry.0 as u32];
            let expected = crate::CefViewport::new(css, scale).map(|view| view.physical_size());
            diagnostic(format_args!(
                "CEF geometry elapsed={:?} CSS={css:?} scale120={scale} actualOnPaint={actual:?} expected={expected:?} document_ready={} generation={} copied_sequence={} view={}",
                view.process.started.elapsed(),
                geometry.1,
                geometry.2,
                view.sequence.load(Ordering::Acquire),
                view.id.get()
            ));
        }
    }

    fn check_property_deadline(&self, fault: &mut LoopFault<'_>) {
        if let Err(error) = self
            .property_chunks
            .check_deadline(self.view.process.started.elapsed())
        {
            fault.keep(error);
        }
    }

    fn reconcile_pointer(&mut self, fault: &mut LoopFault<'_>) {
        if let Err(error) = reconcile_pointer(&self.view, &mut self.pointer) {
            fault.keep(error);
        }
    }

    /// `WLBA`: the next browser activity (pause/resume) request.
    fn activity_control(&mut self, control: &[u8], fault: &mut LoopFault<'_>) -> ControlStep {
        if control.len() < crate::cef_activity::CONTROL_BYTES {
            return ControlStep::Wait;
        }
        let serial =
            u64::from_le_bytes(control[12..20].try_into().expect("fixed activity control"));
        let paused =
            u64::from_le_bytes(control[20..28].try_into().expect("fixed activity control"));
        if control[8..12] != 2u32.to_le_bytes()
            || !matches!(paused, 0 | 1)
            || serial != self.activity_serial.checked_add(1).unwrap_or(0)
            || serial == 0
            || self.activity_input.is_some()
        {
            fault.replace(WebError::Limit("invalid browser activity control"));
            return ControlStep::Halt(0);
        }
        self.activity_serial = serial;
        self.activity_input = Some(PendingActivity {
            serial,
            paused: paused == 1,
        });
        begin_activity_quiescence(&self.view);
        ControlStep::Next(crate::cef_activity::CONTROL_BYTES)
    }

    /// `WLPT`: one complete pointer record.
    fn pointer_control(&mut self, record: &[u8], fault: &mut LoopFault<'_>) -> ControlStep {
        if let Err(error) = crate::cef_pointer::Record::decode(record)
            .and_then(|record| receive_pointer(&self.view, &mut self.pointer, record))
        {
            fault.keep(error);
            return ControlStep::Halt(record.len());
        }
        ControlStep::Next(record.len())
    }

    /// `WLPR`: a user property chunk.
    fn property_control(&mut self, control: &[u8], fault: &mut LoopFault<'_>) -> ControlStep {
        let view = &*self.view;
        match self
            .property_chunks
            .push(control, view.process.started.elapsed())
        {
            Ok(Some(chunk)) => {
                if let Some((revision, bytes)) = chunk.complete
                    && let Err(error) = view
                        .properties
                        .lock()
                        .unwrap_or_else(|_| std::process::abort())
                        .accept(revision, &bytes)
                {
                    fault.replace(error);
                    return ControlStep::Halt(chunk.consumed);
                }
                ControlStep::Next(chunk.consumed)
            }
            Ok(None) => ControlStep::Wait,
            Err(error) => {
                fault.replace(error);
                ControlStep::Reject
            }
        }
    }

    /// A media chunk, judged by the instant sampled before this turn's pipe read.
    fn media_control(
        &mut self,
        control: &[u8],
        sampled: Instant,
        fault: &mut LoopFault<'_>,
    ) -> ControlStep {
        match self.media_chunks.poll(sampled).push(control) {
            Ok(Some((consumed, complete))) => {
                if let Some(update) = complete {
                    self.media_update = Some(update);
                }
                ControlStep::Next(consumed)
            }
            Ok(None) => ControlStep::Wait,
            Err(error) => {
                fault.replace(error);
                ControlStep::Halt(0)
            }
        }
    }

    /// Expires partial media chunks once every available control was parsed.
    fn finish_media_poll(&mut self, sampled: Instant) {
        self.media_chunks.poll(sampled).finish();
    }

    /// `WLVP`: a scaled viewport.
    fn viewport_control(&mut self, control: &[u8], fault: &mut LoopFault<'_>) -> ControlStep {
        let (viewport, generation) = match cef_ipc::viewport_request(control) {
            Ok(Some(request)) => request,
            Ok(None) => return ControlStep::Wait,
            Err(error) => {
                fault.replace(error);
                return ControlStep::Reject;
            }
        };
        self.view.resize_view(viewport, generation);
        self.frames.discard_unpublished();
        with_host(&self.view, |host| {
            // SAFETY: live retained browser host on its CEF UI thread; screen
            // info/resize are notifications, no pointer ownership transfer.
            unsafe {
                if let Some(call) = (*host).notify_screen_info_changed {
                    call(host);
                }
                if let Some(call) = (*host).was_resized {
                    call(host);
                }
            }
        });
        ControlStep::Next(cef_ipc::VIEWPORT_BYTES)
    }

    /// Advances the activity handshake. A completed transition of the sounding view clears
    /// the process PCM sender and starts a new PCM epoch before its status is written to
    /// `status`; any other view reports epoch 0. `held` keeps the status unwritten while
    /// an earlier sound-moved status is.
    fn advance_activity(
        &mut self,
        api: &CefApi,
        pcm: &mut crate::cef_pcm_wire::PcmSender,
        status: &mut File,
        held: bool,
        fault: &mut LoopFault<'_>,
    ) {
        let view = &*self.view;
        if !view.process.stopping.load(Ordering::Acquire)
            && let Err(error) = tick_activity(
                api,
                view,
                &mut self.activity_input,
                self.initial_ready.is_some(),
            )
        {
            // The page is stuck or changed under the pause.
            give_up(
                view,
                cef_ipc::RendererTermination::ActivityFailed,
                format_args!("{error}"),
            );
        }
        if self.activity_reply.is_none() && !view.process.stopping.load(Ordering::Acquire) {
            let done = view
                .activity
                .lock()
                .unwrap_or_else(|_| std::process::abort())
                .done();
            if let Some(ticket) = done {
                clear_pending_paints(view);
                self.frames.discard_unpublished();
                // Cleanup must succeed before changing epochs or publishing an
                // applied ACK. A FIFO/recycle fault leaves the gate closed.
                // Capture copy+position commit and reset share the audio edge.
                match activity_epoch(view, pcm) {
                    Ok(epoch) => {
                        let floor = view.sequence.load(Ordering::Acquire);
                        self.activity_reply = Some(Header {
                            kind: crate::cef_ipc::Kind::Activity(view.id),
                            generation: epoch,
                            sequence: ticket.serial,
                            nanos: floor,
                            width: 0,
                            height: u32::from(ticket.paused),
                            payload: 0,
                        });
                        if !ticket.paused {
                            let mut spectrum = view
                                .spectrum
                                .lock()
                                .unwrap_or_else(|_| std::process::abort());
                            spectrum.available = false;
                            spectrum.deadline = 0;
                            spectrum.dirty = false;
                            drop(spectrum);
                            view.activity_gate.store(true, Ordering::Release);
                            with_host(view, |host| {
                                // SAFETY: live UI-thread host, fixed OSR invalidation.
                                unsafe {
                                    if let Some(invalidate) = (*host).invalidate {
                                        invalidate(host, 0);
                                    }
                                }
                            });
                        }
                    }
                    Err(error) => fault.replace(error),
                }
            }
        }
        if let Some(reply) = self.activity_reply
            && !held
        {
            match status.write(&reply.encode()) {
                Ok(64) => {
                    self.activity_reply = None;
                    view.activity
                        .lock()
                        .unwrap_or_else(|_| std::process::abort())
                        .published();
                }
                Err(error)
                    if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
                _ => fault.replace(WebError::Limit("browser activity status channel failed")),
            }
        }
    }

    /// Properties, general settings, activation capture and spectrum of the page.
    fn tick_page(&mut self, api: &CefApi, fault: &mut LoopFault<'_>) {
        if !self.view.process.stopping.load(Ordering::Acquire) {
            self.check_duty(fault);
        }
        let view = &*self.view;
        if !view.process.stopping.load(Ordering::Acquire)
            && let Err(error) = tick_properties(api, view)
        {
            fault.replace(error);
        }
        if !view.process.stopping.load(Ordering::Acquire)
            && let Err(error) = tick_general(api, view)
        {
            fault.replace(error);
        }
        if !view.process.stopping.load(Ordering::Acquire)
            && !view
                .activity
                .lock()
                .unwrap_or_else(|_| std::process::abort())
                .engaged()
            && let Err(error) = tick_activation(view, &mut self.frames)
        {
            fault.replace(error);
        }
        if let Err(error) = tick_spectrum(api, view) {
            fault.replace(error);
        }
    }

    /// Writes a changed property outcome to `status`; a full pipe retries next turn.
    fn send_property_status(&mut self, status: &mut File, fault: &mut LoopFault<'_>) {
        let view = &*self.view;
        let observed = view
            .properties
            .lock()
            .unwrap_or_else(|_| std::process::abort())
            .observed();
        if !view.process.stopping.load(Ordering::Acquire)
            && let Some((ticket, outcome)) = observed
            && self.property_status_sent != Some((ticket, outcome))
        {
            let header = Header {
                kind: crate::cef_ipc::Kind::Properties(view.id),
                generation: ticket.document,
                sequence: ticket.revision,
                nanos: if outcome.delivered() { 1 } else { 2 },
                width: 0,
                height: 0,
                payload: 0,
            }
            .encode();
            match status.write(&header) {
                Ok(64) => self.property_status_sent = Some((ticket, outcome)),
                Err(error)
                    if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
                _ => fault.replace(WebError::Limit("property status channel failed")),
            }
        }
    }

    /// Releases page activity once and stops every page sub-state.
    fn stop(&mut self) {
        let view = &*self.view;
        if !self.activity_release_sent {
            self.activity_release_sent = true;
            if let Some(id) = view
                .readiness
                .lock()
                .unwrap_or_else(|_| std::process::abort())
                .reserve_id()
                && let Some(message) = view
                    .activity
                    .lock()
                    .unwrap_or_else(|_| std::process::abort())
                    .release_command(id)
            {
                send_activity_command(view, &message);
            }
        }
        view.document_ready.store(false, Ordering::Release);
        view.properties
            .lock()
            .unwrap_or_else(|_| std::process::abort())
            .stop();
        view.general
            .lock()
            .unwrap_or_else(|_| std::process::abort())
            .stop();
        view.readiness
            .lock()
            .unwrap_or_else(|_| std::process::abort())
            .stop();
        view.activation
            .lock()
            .unwrap_or_else(|_| std::process::abort())
            .stop();
    }

    /// Cancels the pointer and asks CEF once to close the live browser.
    fn close_browser(&mut self, fault: &mut LoopFault<'_>) {
        let view = &*self.view;
        if self.close_requested || view.browser.load(Ordering::Acquire).is_null() {
            return;
        }
        if self.pointer.cancel()
            && let Err(error) = pointer_capture_lost(view)
        {
            fault.keep(error);
        }
        with_host(view, |host| {
            // SAFETY: UI thread live host, close while the message pump runs.
            unsafe {
                if let Some(close) = (*host).close_browser {
                    close(host, 1);
                }
            }
        });
        self.close_requested = true;
    }

    /// CEF reported `before_close`: the browser is gone.
    fn closed(&self) -> bool {
        self.view.closed.load(Ordering::Acquire)
    }

    /// Services frame credits, records startup and activation publication, recycles
    /// returned buffers and begins the next prepared publication.
    fn publish(&mut self, channel: &crate::cef_frames::PublishChannel, fault: &mut LoopFault<'_>) {
        let view = &*self.view;
        let sender = &mut self.frames;
        if let Err(error) = sender.tick(channel) {
            fault.replace(error);
        }
        if let Some(sequence) = sender.published_sequence()
            && let Some(cutoff) = startup_published(view, sequence)
        {
            self.initial_ready.get_or_insert_with(Instant::now);
            self.last_damage_request = cutoff;
        }
        if let Some(sequence) = sender.published_sequence()
            && let Err(error) = activation_published(view, sequence)
        {
            fault.replace(error);
        }
        while let Some(pixels) = sender.take_recycled() {
            view.pool
                .lock()
                .unwrap_or_else(|_| std::process::abort())
                .recycle(pixels);
        }
        // ACK service runs even without a new OnPaint, so a final static
        // pending frame is published as soon as one of the two credits returns.
        if sender.has_credit() {
            let prepared = {
                let mut pool = view.pool.lock().unwrap_or_else(|_| std::process::abort());
                pool.take_publication()
            };
            if let Some((paint, damage)) = prepared {
                let result = sender.begin_view_damage(
                    paint.header,
                    paint.pixels,
                    damage,
                    paint.document,
                    paint.properties,
                    crate::cef_frames::PublicationFlags {
                        document_ready: paint.ready_barrier,
                        activation: paint.activation,
                    },
                );
                if let Err(error) = result {
                    fault.replace(error);
                }
            }
        }
    }

    /// Applies this turn's completed media update and ticks the page media state.
    fn tick_media(&mut self, api: &CefApi) {
        let update = self.media_update.take();
        if self.view.process.stopping.load(Ordering::Acquire) {
            return;
        }
        if let Some(update) = update {
            self.view
                .media
                .lock()
                .unwrap_or_else(|_| std::process::abort())
                .accept(update);
        }
        tick_media(api, &self.view);
    }

    /// Fires the injected readiness test fault once the page is ready.
    #[cfg(debug_assertions)]
    fn inject_readiness_fault(&self) {
        readiness_fault_tick(&self.view);
    }
}

/// A growing count reported at most every 10 s.
#[derive(Default)]
struct CountReport {
    reported: u64,
    at: Option<Instant>,
}
impl CountReport {
    /// The new total, when it is time to report one.
    fn due(&mut self, total: &AtomicU64, now: Instant) -> Option<u64> {
        let total = total.load(Ordering::Relaxed);
        let rested = self
            .at
            .is_none_or(|at| now.duration_since(at) >= Duration::from_secs(10));
        if total == self.reported || !rested {
            return None;
        }
        self.reported = total;
        self.at = Some(now);
        Some(total)
    }
}

/// What the sound path changed or dropped without a fault.
#[derive(Default)]
struct PcmReports {
    clamped: CountReport,
    lost: CountReport,
}

/// Reports clamped and lost PCM and turns the first PCM fault into a stop.
fn check_pcm(audio: &Audio, reports: &mut PcmReports, fault: &mut LoopFault<'_>) {
    let now = Instant::now();
    if let Some(lost) = reports.lost.due(&audio.lost, now) {
        diagnostic(format_args!(
            "CEF PCM fell behind and went on live: frames lost total={lost} stream_generation={}",
            audio.generation.load(Ordering::Acquire)
        ));
    }
    if let Some(clamped) = reports.clamped.due(&audio.clamped, now) {
        diagnostic(format_args!(
            "CEF PCM clamped finite samples into [-1,1] total={clamped} stream_generation={}",
            audio.generation.load(Ordering::Acquire)
        ));
    }
    let audio_fault = audio.fault.load(Ordering::Acquire);
    if audio_fault != 0 {
        let reason = PcmFault::from_code(audio_fault)
            .map_or("CEF PCM invalid fault code", PcmFault::message);
        diagnostic(format_args!(
            "CEF PCM first fault code={audio_fault} stream_generation={} captured_frames={} callback_frames={}",
            audio.generation.load(Ordering::Acquire),
            audio.frames.load(Ordering::Acquire),
            audio.packet_frames.load(Ordering::Acquire)
        ));
        fault.replace(WebError::Limit(reason));
    }
}

/// The PCM epoch a completed activity transition reports. The sounding view clears the
/// process PCM sender and starts a new epoch; any other view reports epoch 0 and leaves
/// the process audio untouched.
fn activity_epoch(view: &View, pcm: &mut crate::cef_pcm_wire::PcmSender) -> Result<u64, WebError> {
    if !view.process.audio.sounds(view.id) {
        return Ok(0);
    }
    pcm.clear(&view.process.audio.mailbox)
        .and_then(|()| view.process.audio.reset_epoch())
}

/// The addressee of the control at the head of the helper's buffer, judged by the
/// instance's view numbers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Addressed {
    Instance(InstanceControl),
    View(crate::CefViewId, ViewControl),
    /// A whole message of this length for a view closing or closed: dropped.
    Skip(usize),
}

/// Reads the addressee of the control at the head of `control`. A message for a closing
/// or closed view is skipped whole by its own length; one for a view never issued is a protocol
/// violation. `None` means the message has not fully arrived.
fn address(ids: &cef_ipc::ViewIds, control: &[u8]) -> Result<Option<Addressed>, WebError> {
    Ok(match cef_ipc::route(control)? {
        None => None,
        Some(Route::Instance(control)) => Some(Addressed::Instance(control)),
        Some(Route::View(id, kind)) => match ids.state(id) {
            cef_ipc::ViewState::Open => Some(Addressed::View(id, kind)),
            cef_ipc::ViewState::Closing | cef_ipc::ViewState::Closed => {
                cef_ipc::view_message_bytes(control, kind)?.map(Addressed::Skip)
            }
            cef_ipc::ViewState::Unissued => {
                return Err(WebError::Limit("CEF control for an unissued view"));
            }
        },
    })
}

/// `WLVC`: admits the view the host creates, on either frame path. Only the next
/// number is accepted, while fewer than `MAX_VIEWS` are open.
fn admit_create(
    ids: &mut cef_ipc::ViewIds,
    control: &[u8],
) -> Result<Option<cef_ipc::CreateView>, WebError> {
    let Some(create) = cef_ipc::CreateView::decode(control)? else {
        return Ok(None);
    };
    ids.create(create.view)?;
    Ok(Some(create))
}

/// `WLVX`: admits the close of an open view other than the last one. The view stops
/// watching its document at once; it keeps its place until its browser is gone.
fn admit_close(
    ids: &mut cef_ipc::ViewIds,
    server: &mut AssetServer,
    control: &[u8],
) -> Result<Option<crate::CefViewId>, WebError> {
    let Some(view) = cef_ipc::closed_view(control)? else {
        return Ok(None);
    };
    ids.close(view)?;
    server.forget(view);
    Ok(Some(view))
}

/// `WLSV`: admits the move of the sound to an open view that does not sound yet, in an
/// instance with local audio.
fn admit_sound_move(
    ids: &cef_ipc::ViewIds,
    local_audio: bool,
    audio: &Audio,
    control: &[u8],
) -> Result<Option<crate::CefViewId>, WebError> {
    let Some(view) = cef_ipc::sounding_view(control)? else {
        return Ok(None);
    };
    if !local_audio {
        return Err(WebError::Limit("CEF sound move without local audio"));
    }
    if ids.state(view) != cef_ipc::ViewState::Open {
        return Err(WebError::Limit("CEF sound move to a view that is not open"));
    }
    if audio.sounds(view) {
        return Err(WebError::Limit("CEF sound move to the sounding view"));
    }
    Ok(Some(view))
}

/// `WLAS`: audio spectrum levels for every view; `None` until all of it has arrived.
fn spectrum_levels(control: &[u8]) -> Result<Option<SpectrumLevels>, WebError> {
    let Some(data) = control.first_chunk::<{ crate::audio::SPECTRUM_CONTROL_BYTES }>() else {
        return Ok(None);
    };
    let generation = u64::from_le_bytes(data[8..16].try_into().expect("fixed spectrum control"));
    let deadline = u64::from_le_bytes(data[16..24].try_into().expect("fixed spectrum control"));
    let flags = u32::from_le_bytes(data[24..28].try_into().expect("fixed spectrum control"));
    let mut levels = [0.0; 128];
    for (level, bytes) in levels.iter_mut().zip(data[28..].as_chunks::<4>().0.iter()) {
        *level = f32::from_le_bytes(*bytes);
    }
    if data[4..8] != 1u32.to_le_bytes()
        || flags > 3
        || flags == 2
        || levels
            .iter()
            .any(|value| !value.is_finite() || *value < 0.0)
        || deadline > crate::audio::monotonic_nanos().saturating_add(250_000_000)
    {
        return Err(WebError::Limit("invalid spectrum control"));
    }
    Ok(Some(SpectrumLevels {
        generation,
        levels,
        deadline,
        available: flags == 3 && deadline > crate::audio::monotonic_nanos(),
    }))
}

/// `WLHB`/`WLST`: a fixed instance control that must equal `expected` exactly.
fn instance_control(
    control: &[u8],
    expected: [u8; cef_ipc::INSTANCE_CONTROL_BYTES],
    fault: &mut LoopFault<'_>,
) -> ControlStep {
    match control.get(..expected.len()) {
        None => ControlStep::Wait,
        Some(message) if message == expected => ControlStep::Next(expected.len()),
        Some(_) => {
            fault.replace(WebError::Limit("invalid CEF instance control"));
            ControlStep::Reject
        }
    }
}

/// A protocol violation of a control: the rest of the buffer is discarded.
fn reject(error: WebError, fault: &mut LoopFault<'_>) -> ControlStep {
    fault.replace(error);
    ControlStep::Reject
}

/// Parses buffered fd3 control: instance messages are handled here, view messages go to
/// the view they address. Returns true when parsing stopped at the per-turn pointer
/// record limit.
fn route_control(
    api: &CefApi,
    process: &Arc<Process>,
    control_bytes: &mut Vec<u8>,
    views: &mut Views,
    server: &mut AssetServer,
    media_sampled: Instant,
    fault: &mut LoopFault<'_>,
) -> bool {
    let mut pointer_count = 0;
    loop {
        let addressed = match address(&views.ids, control_bytes) {
            Ok(Some(addressed)) => addressed,
            Ok(None) => break,
            Err(error) => {
                fault.replace(error);
                control_bytes.clear();
                break;
            }
        };
        let step = match addressed {
            Addressed::Skip(bytes) => ControlStep::Next(bytes),
            Addressed::Instance(InstanceControl::Heartbeat) => {
                instance_control(control_bytes, cef_ipc::heartbeat(), fault)
            }
            Addressed::Instance(InstanceControl::Stop) => {
                let step = instance_control(control_bytes, cef_ipc::stop(), fault);
                if matches!(step, ControlStep::Next(_)) {
                    fault.stop();
                }
                step
            }
            Addressed::Instance(InstanceControl::Spectrum) => {
                match spectrum_levels(control_bytes) {
                    Ok(None) => ControlStep::Wait,
                    Ok(Some(levels)) => {
                        views.deliver_spectrum(levels);
                        ControlStep::Next(crate::audio::SPECTRUM_CONTROL_BYTES)
                    }
                    Err(error) => reject(error, fault),
                }
            }
            Addressed::Instance(InstanceControl::RestartGpu) => {
                let step = instance_control(control_bytes, cef_ipc::restart_gpu(), fault);
                if matches!(step, ControlStep::Next(_))
                    && let Some(page) = views.pages().next()
                {
                    restart_gpu_process(&page.view);
                }
                step
            }
            Addressed::Instance(InstanceControl::FrameRate) => {
                match cef_ipc::requested_frame_rate(control_bytes) {
                    Ok(None) => ControlStep::Wait,
                    Ok(Some(rate)) => {
                        process.paint_rate.store(rate, Ordering::Release);
                        for page in views.pages() {
                            apply_paint_rate(&page.view);
                        }
                        ControlStep::Next(cef_ipc::FRAME_RATE_BYTES)
                    }
                    Err(error) => reject(error, fault),
                }
            }
            Addressed::Instance(InstanceControl::CreateView) => {
                match admit_create(&mut views.ids, control_bytes) {
                    Ok(None) => ControlStep::Wait,
                    // A view created while the instance stops is never opened: it is
                    // open in name only and closes with the instance.
                    Ok(Some(_)) if process.stopping.load(Ordering::Acquire) => {
                        ControlStep::Next(cef_ipc::CREATE_VIEW_BYTES)
                    }
                    Ok(Some(create)) => {
                        match views.open(api, process, ViewParams::created(create)) {
                            Ok(()) => ControlStep::Next(cef_ipc::CREATE_VIEW_BYTES),
                            Err(error) => {
                                fault.replace(error);
                                ControlStep::Halt(cef_ipc::CREATE_VIEW_BYTES)
                            }
                        }
                    }
                    Err(error) => reject(error, fault),
                }
            }
            Addressed::Instance(InstanceControl::CloseView) => {
                match admit_close(&mut views.ids, server, control_bytes) {
                    Ok(None) => ControlStep::Wait,
                    Ok(Some(view)) => {
                        views.begin_close(view, fault);
                        ControlStep::Next(cef_ipc::CLOSE_VIEW_BYTES)
                    }
                    Err(error) => reject(error, fault),
                }
            }
            Addressed::Instance(InstanceControl::SoundView) if views.sound_move_waits() => {
                ControlStep::Wait
            }
            Addressed::Instance(InstanceControl::SoundView) => {
                match admit_sound_move(
                    &views.ids,
                    views.template.local_audio,
                    &process.audio,
                    control_bytes,
                ) {
                    Ok(None) => ControlStep::Wait,
                    Ok(Some(_)) if process.stopping.load(Ordering::Acquire) => {
                        ControlStep::Next(cef_ipc::SOUND_VIEW_BYTES)
                    }
                    Ok(Some(view)) => match process.audio.move_to(view, &mut views.sound.sender) {
                        Ok(epoch) => {
                            views.sound.moved = Some(cef_ipc::sound_moved_status(view, epoch));
                            ControlStep::Next(cef_ipc::SOUND_VIEW_BYTES)
                        }
                        Err(error) => {
                            fault.replace(error);
                            ControlStep::Halt(cef_ipc::SOUND_VIEW_BYTES)
                        }
                    },
                    Err(error) => reject(error, fault),
                }
            }
            Addressed::View(id, kind) => {
                let Some(view) = views.page_mut(id) else {
                    // Open in name only: closing with the instance. Dropped whole.
                    match cef_ipc::view_message_bytes(control_bytes, kind) {
                        Ok(Some(bytes)) => {
                            control_bytes.drain(..bytes);
                            continue;
                        }
                        Ok(None) => break,
                        Err(error) => {
                            fault.replace(error);
                            control_bytes.clear();
                            break;
                        }
                    }
                };
                match kind {
                    ViewControl::Activity => view.activity_control(control_bytes, fault),
                    ViewControl::Pointer => {
                        if control_bytes.len() < crate::cef_pointer::BYTES {
                            break;
                        }
                        if pointer_count == crate::cef_pointer::TURN {
                            return true;
                        }
                        pointer_count += 1;
                        view.pointer_control(&control_bytes[..crate::cef_pointer::BYTES], fault)
                    }
                    ViewControl::Properties => view.property_control(control_bytes, fault),
                    ViewControl::Media => view.media_control(control_bytes, media_sampled, fault),
                    ViewControl::Viewport => view.viewport_control(control_bytes, fault),
                }
            }
        };
        match step {
            ControlStep::Wait => break,
            ControlStep::Next(consumed) => {
                control_bytes.drain(..consumed);
            }
            ControlStep::Halt(consumed) => {
                control_bytes.drain(..consumed);
                break;
            }
            ControlStep::Reject => {
                control_bytes.clear();
                break;
            }
        }
    }
    false
}

/// Writes the liveness status once a second. A full pipe retries next turn; a broken one
/// stops the process.
fn send_heartbeat(status: &mut File, last: &mut Instant, fault: &LoopFault<'_>) {
    if last.elapsed() < Duration::from_secs(1) {
        return;
    }
    let header = Header {
        kind: crate::cef_ipc::Kind::Heartbeat,
        generation: 1,
        sequence: 0,
        nanos: 0,
        width: 0,
        height: 0,
        payload: 0,
    }
    .encode();
    match status.write(&header) {
        Ok(64) => *last = Instant::now(),
        Err(e) if e.kind() == ErrorKind::WouldBlock => {}
        _ => fault.stop(),
    }
}

/// The process ends of the helper channels: fd3 control input, fd4 status output, the
/// optional PCM pipe and the frame channel every view publishes through.
struct ProcessPipes<'a> {
    control: &'a mut File,
    status: &'a mut File,
    audio: Option<&'a mut File>,
    frames: &'a crate::cef_frames::PublishChannel,
}

/// Watches each open view's navigation, serves the asset origin and hands each view
/// the evidence of its document response.
fn serve_assets(
    process: &Process,
    views: &Views,
    server: &mut AssetServer,
    fault: &mut LoopFault<'_>,
) {
    for page in views.pages() {
        if let Err(error) = page.watch_document(server) {
            fault.replace(error);
        }
    }
    if let Err(error) = server.tick() {
        fault.replace(error);
    }
    // Before the browser can say what the page made of a file it did not get.
    for (kind, path) in server.take_refusals() {
        process.problems().file(kind, &path, Instant::now());
    }
    for page in views.pages() {
        if let Some(response) = server.take_document_response(page.view.id) {
            page.accept_document_response(response);
        }
    }
}

/// Appends what fd3 holds to the bounded control buffer. Returns true when the read
/// left room, so no control is still waiting in the pipe.
fn read_control(
    input: &mut File,
    control_bytes: &mut Vec<u8>,
    last_control: &mut Instant,
    fault: &mut LoopFault<'_>,
) -> bool {
    let mut chunk = [0; crate::audio::SPECTRUM_CONTROL_BYTES * 16];
    let remaining = chunk.len().saturating_sub(control_bytes.len());
    match input.read(&mut chunk[..remaining]) {
        Ok(0) if remaining != 0 => fault.stop(),
        Ok(count) => {
            *last_control = Instant::now();
            control_bytes.extend_from_slice(&chunk[..count]);
        }
        Err(error) if error.kind() == ErrorKind::WouldBlock => {}
        Err(error) => fault.replace(WebError::Io(error)),
    }
    if control_bytes.len() > crate::audio::SPECTRUM_CONTROL_BYTES * 16 {
        fault.replace(WebError::Limit("CEF control buffer budget"));
    }
    control_bytes.len() < chunk.len()
}

/// Runs the helper UI loop: pumps CEF, reads and routes control, sends PCM and heartbeats,
/// and drives every open view through each turn. Process steps (pump, control, PCM,
/// heartbeat, asset server, frame ACKs) run once a turn, page steps once per open view.
/// The loop ends after a stop once every browser has closed.
fn run_process(
    api: &CefApi,
    process: &Arc<Process>,
    views: &mut Views,
    pipes: ProcessPipes<'_>,
    lifetime: Option<Duration>,
    asset_server: &mut AssetServer,
) -> Result<(), WebError> {
    let ProcessPipes {
        control: input,
        status: output,
        audio: mut pcm_output,
        frames,
    } = pipes;
    let mut fault = LoopFault {
        stopping: &process.stopping,
        error: None,
    };
    let mut control_bytes = Vec::with_capacity(crate::audio::SPECTRUM_CONTROL_BYTES * 16);
    // A renderer termination status not yet written: the stop it raised waits for it.
    let mut terminated: Option<Header> = None;
    let started = Instant::now();
    let deadline = lifetime.map(|duration| started + duration);
    let mut last_control = started;
    let mut last_heartbeat = started;
    let mut last_transfer_report = started;
    let mut gpu_told = 0;
    let mut phases = UiPhases::new(process.transfer_trace, process.started);
    let mut pcm_reports = PcmReports::default();
    loop {
        let mut phase = phases.start();
        let turn_started = phase;
        if process.transfer_trace && last_transfer_report.elapsed() >= Duration::from_secs(5) {
            if let Some(capture) = &process.gpu_capture {
                diagnostic(format_args!(
                    "CEF accelerated paint rejected={}",
                    capture.rejected.load(Ordering::Relaxed)
                ));
            }
            for page in views.pages() {
                page.report_transfer();
            }
            if let Some(now) = phase {
                phases.report(now, diagnostic);
            }
            last_transfer_report = Instant::now();
        }
        phases.finish(UiPhase::Report, &mut phase);
        serve_assets(process, views, asset_server, &mut fault);
        phases.finish(UiPhase::Asset, &mut phase);
        // SAFETY: called on CEF initialization/main UI thread while runtime is live.
        unsafe {
            (api.cef_do_message_loop_work)();
        }
        phases.finish(UiPhase::Pump, &mut phase);
        // The renderer of a view ended: the instance stops cleanly and reports it once.
        if !process.stopping.load(Ordering::Acquire)
            && let Some(status) = views.renderer_terminated()
        {
            match status {
                Ok(status) => {
                    terminated = Some(status);
                    fault.stop();
                }
                Err(error) => fault.replace(error),
            }
        }
        for page in views.pages_mut() {
            page.apply_readiness_revision(&mut fault);
            if !process.stopping.load(Ordering::Acquire) {
                page.tick_readiness(&mut fault);
            }
            page.request_full_repaint();
            page.report_geometry();
        }
        check_pcm(&process.audio, &mut pcm_reports, &mut fault);
        for page in views.pages() {
            page.check_property_deadline(&mut fault);
        }
        // Sample before the pipe read so time spent reading cannot expire a partial:
        // `Assembly` judges expiry by this instant (contract test
        // `media_poll_finish_expires_by_the_sampled_instant`). Keep this order here;
        // no test covers it.
        let media_sampled = Instant::now();
        let control_drained =
            read_control(input, &mut control_bytes, &mut last_control, &mut fault);
        if !process.stopping.load(Ordering::Acquire) {
            for page in views.pages_mut() {
                page.reconcile_pointer(&mut fault);
            }
        }
        let pointer_limited = route_control(
            api,
            process,
            &mut control_bytes,
            views,
            asset_server,
            media_sampled,
            &mut fault,
        );
        if control_drained && !pointer_limited {
            for page in views.pages_mut() {
                page.finish_media_poll(media_sampled);
            }
        }
        views.advance_pages(api, output, &mut fault);
        if deadline.is_some_and(|deadline| Instant::now() >= deadline)
            || last_control.elapsed() > Duration::from_secs(5)
        {
            fault.stop();
        }
        for page in views.pages_mut() {
            page.send_property_status(output, &mut fault);
        }
        send_heartbeat(output, &mut last_heartbeat, &fault);
        for page in views.pages() {
            send_graphics_lost(output, &page.view, &mut fault);
        }
        send_page_problems(output, process, &mut fault);
        send_gpu_launched(output, &mut gpu_told, &mut fault);
        send_renderer_terminated(output, &mut terminated, &mut fault);
        if process.stopping.load(Ordering::Acquire) {
            views.close_all(&mut fault);
            if views.sound.sender.clear(&process.audio.mailbox).is_err() {
                process.audio.fail(PcmFault::Recycle);
            }
            phases.finish(UiPhase::Control, &mut phase);
        } else {
            #[cfg(debug_assertions)]
            for page in views.pages() {
                page.inject_readiness_fault();
            }
            phases.finish(UiPhase::Control, &mut phase);
            if let Some(output) = pcm_output.as_mut()
                && let Err(error) = views.sound.sender.tick(&process.audio.mailbox, output)
            {
                fault.replace(error);
            }
            phases.finish(UiPhase::Audio, &mut phase);
            // A violated ACK stops publication on this turn: the cause stays the fault.
            if let Err(error) = views.dispatch_acks(frames) {
                fault.replace(error);
            } else {
                for page in views.pages_mut() {
                    page.publish(frames, &mut fault);
                }
            }
            phases.finish(UiPhase::Publication, &mut phase);
        }
        views.service_closing(output, &mut fault);
        if process.stopping.load(Ordering::Acquire) && views.closed() && terminated.is_none() {
            break;
        }
        for page in views.pages_mut() {
            page.tick_media(api);
        }
        std::thread::sleep(Duration::from_millis(1));
        phases.finish(UiPhase::Sleep, &mut phase);
        phases.turn(turn_started, phase);
    }
    match fault.error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

/// Writes that the page of `view` lost its WebGL context; a full pipe retries next turn.
fn send_graphics_lost(status: &mut File, view: &View, fault: &mut LoopFault<'_>) {
    if !view.graphics_lost.load(Ordering::Acquire) {
        return;
    }
    match status.write(&cef_ipc::graphics_lost_status(view.id).encode()) {
        Ok(64) => view.graphics_lost.store(false, Ordering::Release),
        Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
        _ => fault.replace(WebError::Limit("graphics lost status channel failed")),
    }
}

/// Writes that the browser started another GPU process than the one told last; a full pipe
/// retries next turn.
fn send_gpu_launched(status: &mut File, told: &mut u32, fault: &mut LoopFault<'_>) {
    let launches = super::browser_process::gpu_launches();
    if launches == *told {
        return;
    }
    match status.write(&cef_ipc::gpu_launched_status(launches).encode()) {
        Ok(64) => *told = launches,
        Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
        _ => fault.replace(WebError::Limit("GPU launch status channel failed")),
    }
}

/// Writes what the pages have trouble with; a full pipe retries next turn. A record is
/// shorter than `PIPE_BUF`, so the pipe takes all of it or nothing.
fn send_page_problems(status: &mut File, process: &Process, fault: &mut LoopFault<'_>) {
    let mut problems = process.problems();
    while let Some(problem) = problems.next() {
        let record = cef_ipc::page_problem_status(problem);
        match status.write(&record) {
            Ok(written) if written == record.len() => problems.sent(),
            Err(error)
                if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) =>
            {
                return;
            }
            _ => {
                fault.replace(WebError::Limit("page problem status channel failed"));
                return;
            }
        }
    }
}

/// Writes a pending renderer termination status; a full pipe retries next turn.
fn send_renderer_terminated(
    status: &mut File,
    terminated: &mut Option<Header>,
    fault: &mut LoopFault<'_>,
) {
    let Some(header) = *terminated else {
        return;
    };
    match status.write(&header.encode()) {
        Ok(64) => *terminated = None,
        Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
        _ => {
            *terminated = None;
            fault.replace(WebError::Limit("renderer terminated status channel failed"));
        }
    }
}

#[cfg(debug_assertions)]
fn readiness_fault_tick(view: &View) {
    let fault = &view.readiness_fault;
    if !matches!(
        fault.kind,
        ReadinessFaultKind::LateResult | ReadinessFaultKind::ResizeCancel
    ) || fault.fired.load(Ordering::Acquire)
    {
        return;
    }
    let (ready, revision) = {
        let readiness = view
            .readiness
            .lock()
            .unwrap_or_else(|_| std::process::abort());
        (readiness.ready(), readiness.revision())
    };
    if !ready || revision < 2 {
        return;
    }
    let browser = view.browser.load(Ordering::Acquire);
    if browser.is_null() {
        return;
    }
    {
        let id = fault.old_id.load(Ordering::Acquire);
        if id <= 0 {
            abort_with_diagnostics(super::diagnostic::DRAIN_TIMEOUT);
        }
        let before = view.sequence.load(Ordering::Acquire);
        // SAFETY: the root keeps this foreign CEF browser alive on its UI thread.
        // Retain through its generated native base table, NOT our Object<T> callback:
        // the foreign object has no Rust Object<T> layout. Transfer that exact +1 to
        // capture_result, which adopts/releases callback arguments. Observer self is
        // borrowed from the separate stable Rust-owned root throughout this call.
        unsafe {
            let browser = super::refs::browser_callback_argument(browser);
            capture_result(
                view.observer.load(Ordering::Acquire),
                browser,
                id,
                1,
                b"{}".as_ptr().cast(),
                2,
            );
        }
        if before != view.sequence.load(Ordering::Acquire) {
            abort_with_diagnostics(super::diagnostic::DRAIN_TIMEOUT);
        }
        fault.fired.store(true, Ordering::Release);
        diagnostic(format_args!(
            "CEF TEST readiness late-result ignored id={id} revision={revision}"
        ));
    }
}

fn pointer_target(view: &View) -> crate::cef_pointer::Target {
    let generation = view.generation.load(Ordering::Acquire);
    crate::cef_pointer::Target {
        epoch: generation >> 32,
        generation,
        document: view.document_revision.load(Ordering::Acquire),
    }
}
fn pointer_capture_lost(view: &View) -> Result<(), WebError> {
    let mut result = Err(WebError::Stopped);
    with_host(view, |host| {
        // SAFETY: with_host owns the live generated host reference on the CEF UI
        // thread; adapter borrows it and retains neither pointer nor input data.
        result = unsafe { super::pointer::capture_lost(host) };
    });
    result
}
fn reconcile_pointer(view: &View, native: &mut crate::cef_pointer::Native) -> Result<(), WebError> {
    if native.observe(pointer_target(view)) {
        pointer_capture_lost(view)?;
    }
    Ok(())
}
fn receive_pointer(
    view: &View,
    native: &mut crate::cef_pointer::Native,
    record: crate::cef_pointer::Record,
) -> Result<(), WebError> {
    reconcile_pointer(view, native)?;
    if view.process.stopping.load(Ordering::Acquire) || !view.activity_gate.load(Ordering::Acquire)
    {
        return Ok(());
    }
    // Pointer eligibility excludes property-only Pending/readiness/fence.
    let Some(action) = native.accept(
        record,
        pointer_target(view),
        [
            view.width.load(Ordering::Acquire),
            view.height.load(Ordering::Acquire),
        ],
    )?
    else {
        return Ok(());
    };
    let mut result = Err(WebError::Stopped);
    with_host(view, |host| {
        // SAFETY: borrowed UI-thread host retained for this closure; stack POD
        // event arguments never escape the synchronous generated native adapter.
        result = unsafe { super::pointer::dispatch(host, action) };
    });
    result
}

/// Asks Chromium, through the browser of `view`, for another GPU process: it ends the
/// one that runs, which every view of the instance draws with.
fn restart_gpu_process(view: &View) {
    let id = view
        .readiness
        .lock()
        .unwrap_or_else(|_| std::process::abort())
        .reserve_id();
    let sent = id.is_some_and(|id| {
        send_activity_command(
            view,
            &format!("{{\"id\":{id},\"method\":\"Browser.crashGpuProcess\"}}"),
        )
    });
    diagnostic(format_args!("CEF GPU process restart sent={sent}"));
}

/// Sets the paint rate of the instance on the browser of `view`, if it exists.
fn apply_paint_rate(view: &View) {
    let rate = view.process.paint_rate.load(Ordering::Acquire);
    with_host(view, |host| {
        // SAFETY: live host reference for this UI-thread call; an integer is passed.
        unsafe {
            if let Some(set) = (*host).set_windowless_frame_rate {
                set(host, rate.cast_signed());
            }
        }
    });
}

fn with_host(view: &View, work: impl FnOnce(*mut cef_browser_host_t)) {
    let browser = view.browser.load(Ordering::Acquire);
    if browser.is_null() {
        return;
    }
    // SAFETY: main UI thread holds the browser reference retained in after_created;
    // before_close clears it on the same UI thread. get_host returns a new CEF ref.
    let host = unsafe {
        (*browser)
            .get_host
            .map(|get| get(browser))
            .unwrap_or(ptr::null_mut())
    };
    if host.is_null() {
        return;
    }
    work(host);
    // SAFETY: release exactly the get_host return reference while CEF is live.
    unsafe {
        if let Some(release) = (*host).base.release {
            release(ptr::addr_of_mut!((*host).base));
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn view_control_rejects_unknown_view() {
        use super::Addressed;
        use crate::{CefViewId, cef_ipc};
        let ids = cef_ipc::ViewIds::launched();
        let own = CefViewId::FIRST;
        let other = own.next().unwrap();
        let viewport = crate::CefViewport::new([64, 48], 120).unwrap();
        assert_eq!(
            super::address(&ids, &cef_ipc::viewport_control(own, viewport, 2)).unwrap(),
            Some(Addressed::View(own, cef_ipc::ViewControl::Viewport))
        );
        assert!(
            super::address(&ids, &cef_ipc::viewport_control(other, viewport, 2)).is_err(),
            "a control for a view the helper does not hold is never applied to its page"
        );
        assert_eq!(
            super::address(&ids, &cef_ipc::stop()).unwrap(),
            Some(Addressed::Instance(cef_ipc::InstanceControl::Stop)),
            "instance controls carry no view"
        );
        assert_eq!(super::address(&ids, b"WLVP\x02\0").unwrap(), None);
    }
    #[test]
    fn helper_takes_the_configured_frame_rate_as_it_is() {
        for configured in [1, 30, 60, 61, 120, 180, 240] {
            let arg = format!("--wlr-fps={configured}");
            assert_eq!(super::configured_frame_rate(&[arg]).unwrap(), configured);
        }
        assert_eq!(super::configured_frame_rate(&[]).unwrap(), 30);
        for refused in ["0", "241", "fast"] {
            let arg = format!("--wlr-fps={refused}");
            assert!(super::configured_frame_rate(&[arg]).is_err(), "{refused}");
        }
    }

    #[test]
    fn audio_entry_boundary_requires_typed_opt_in_and_never_acknowledges_rejection() {
        use super::super::renderer::{audio_early_reject, audio_trace_header};
        let fields = [
            Some(1),
            Some(2),
            Some(1),
            Some(4),
            Some(0),
            Some(1),
            Some(0),
        ];
        let header = audio_trace_header(139, true, fields).unwrap();
        assert!(
            audio_trace_header(138, true, fields).is_none(),
            "ordinary wire has no entry marker"
        );
        assert!(audio_trace_header(140, true, fields).is_none());
        assert!(audio_trace_header(139, false, fields).is_none());
        for index in 0..7 {
            let mut malformed = fields;
            malformed[index] = None;
            assert!(audio_trace_header(139, true, malformed).is_none());
        }
        let mut zero_serial = fields;
        zero_serial[5] = Some(0);
        assert!(audio_trace_header(139, true, zero_serial).is_none());
        assert_eq!(
            audio_early_reject(true, Some(0), 1, 1),
            None,
            "ordinary accepted gate unchanged"
        );
        for (payload, delay, requested, observed, reason) in [
            (false, Some(0), 1, 1, 1),
            (true, None, 1, 1, 2),
            (true, Some(502), 1, 1, 3),
            (true, Some(501), 1, 1, 4),
            (true, Some(0), 1, 9, 5),
        ] {
            assert_eq!(
                audio_early_reject(payload, delay, requested, observed),
                Some(reason)
            );
        }
        let now = Instant::now();
        let mut bridge = SpectrumBridge::new(AudioTest::default());
        bridge.page = Some(header.page);
        bridge.inflight = Some(1);
        bridge.trace = Some(SpectrumTrace::new(header.page, 1, 4, now));
        let trace = bridge.trace.as_mut().unwrap();
        trace.entry_observation(header, 8, 9, false, now, true);
        trace.entry_observation(header, 9, 5, false, now + Duration::from_millis(1), true);
        assert_eq!(
            trace.entry,
            Some((Duration::ZERO, 9, false)),
            "reported actualPID not targetPID"
        );
        assert_eq!(trace.reject, Some((Duration::from_millis(1), 5, false)));
        let first = trace.entry;
        trace.entry_observation(header, 8, 1, true, now, true);
        assert_eq!(trace.entry, first);
        assert_eq!(bridge.inflight, Some(1), "entry/reject do not ACK");
        assert!(!bridge.acknowledge((2, 9), 1, None));
        assert_eq!(bridge.owes(), Some(0));
        let mut fresh = SpectrumTrace::new(header.page, 2, 4, now);
        fresh.entry_observation(header, 8, 9, false, now, true);
        assert!(fresh.entry.is_none(), "old serial ignored");
        let mut fresh = SpectrumTrace::new(header.page, 1, 5, now);
        fresh.entry_observation(header, 8, 9, false, now, true);
        assert!(fresh.entry.is_none(), "wrong generation ignored");
        fresh.generation = 4;
        fresh.entry_observation(header, 8, 9, false, now, false);
        assert!(fresh.entry.is_none());
        let line = bridge
            .trace
            .as_mut()
            .unwrap()
            .fault(now + Duration::from_secs(2))
            .unwrap();
        assert!(line.len() <= 512);
        assert!(line.contains("entry_us_pid_matches=Some((0, 9, false))"));
        assert!(line.contains("reject_us_code_matches=Some((1000, 5, false))"));
    }

    #[test]
    fn audio_context_release_retires_only_the_exact_current_target() {
        let now = Instant::now();
        let page = (2, 1);
        let mut bridge = SpectrumBridge::new(AudioTest::default());
        bridge.page = Some(page);
        bridge.serial = 11;
        bridge.inflight = Some(11);
        bridge.trace = Some(SpectrumTrace::new(page, 11, 0, now));
        bridge.available = true;
        bridge.deadline = 900;
        bridge.dirty = false;
        assert!(!bridge.release_page((3, 1)));
        assert!(!bridge.release_page((2, 8)));
        assert_eq!(bridge.inflight, Some(11));
        assert!(bridge.trace.is_some());
        assert!(bridge.release_page(page));
        assert!(bridge.page.is_none(), "tick_spectrum has no target to send");
        assert!(bridge.inflight.is_none());
        assert!(bridge.trace.is_none());
        assert!(!bridge.available);
        assert_eq!(bridge.deadline, 0);
        assert!(bridge.dirty);
        assert_eq!(bridge.owes(), None);
        assert!(!bridge.acknowledge(page, 11, None));
        let replacement = (3, 1);
        bridge.page = Some(replacement);
        bridge.inflight = Some(12);
        bridge.trace = Some(SpectrumTrace::new(replacement, 12, 0, now));
        assert!(!bridge.release_page(page));
        assert_eq!(bridge.page, Some(replacement));
        assert_eq!(bridge.inflight, Some(12));
        assert!(bridge.trace.is_some());
        assert_eq!(
            bridge.owes(),
            Some(0),
            "the live page still owes its answer"
        );
        assert!(bridge.acknowledge(replacement, 12, None));
        assert_eq!((bridge.owes(), bridge.answers), (None, 1));
        assert_eq!(
            bridge.serial, 11,
            "release never resets global serial allocator"
        );
    }

    #[test]
    fn audio_ticket_trace_is_bounded_exact_and_never_settles_audio() {
        let start = Instant::now();
        let page = (7, 321);
        let mut bridge = SpectrumBridge::new(AudioTest::default());
        bridge.page = Some(page);
        bridge.inflight = Some(99);
        bridge.trace = Some(SpectrumTrace::new(page, 99, 0, start));
        let trace = bridge.trace.as_mut().unwrap();
        for (wrong_page, serial, kind, active) in [
            ((8, 321), 99, 3, true),
            (page, 98, 3, true),
            (page, 99, 8, true),
            (page, 99, 3, false),
        ] {
            trace.stage(wrong_page, serial, kind, 6, start, active);
        }
        assert_eq!(trace.stages, [None; 5]);
        for kind in 3..=7 {
            trace.stage(
                page,
                99,
                kind,
                6,
                start + Duration::from_millis((kind - 2) as u64),
                true,
            );
        }
        trace.stage(page, 99, 3, 0, start + Duration::from_secs(1), true);
        assert_eq!(
            trace.stages[0],
            Some(Duration::from_millis(1)),
            "first stage arrival retained"
        );
        assert_eq!(trace.ack_send, Some(6));
        assert_eq!(
            bridge.inflight,
            Some(99),
            "diagnostic stages never clear a ticket"
        );
        assert_eq!(bridge.owes(), Some(0));
        assert!(!bridge.acknowledge((8, 321), 99, Some(start)));
        assert!(!bridge.acknowledge(page, 98, Some(start)));
        assert_eq!(bridge.inflight, Some(99));
        let line = bridge
            .trace
            .as_mut()
            .unwrap()
            .fault(start + Duration::from_secs(2))
            .unwrap();
        assert!(line.len() <= 512);
        assert!(line.contains("serial=99"));
        assert!(
            bridge
                .trace
                .as_mut()
                .unwrap()
                .fault(start + Duration::from_secs(3))
                .is_none()
        );
        assert!(bridge.acknowledge(page, 99, Some(start + Duration::from_secs(3))));
        assert!(bridge.inflight.is_none());
        let trace = bridge.trace.as_mut().unwrap();
        let stages = trace.stages;
        trace.stage(page, 99, 7, 0, start + Duration::from_secs(4), false);
        assert_eq!(trace.stages, stages, "post-ACK marker safely discarded");
        assert_eq!(trace.ack_received, Some(Duration::from_secs(3)));
        let fresh = SpectrumTrace::new(page, 100, 0, start);
        assert_eq!(fresh.stages, [None; 5]);
        assert!(!fresh.reported);
        bridge.trace = Some(fresh);
        bridge.inflight = Some(100);
        bridge.reset_inflight();
        assert!(bridge.trace.is_none());
        assert!(bridge.inflight.is_none());
        assert!(
            !bridge.acknowledge(page, 99, Some(start)),
            "old ACK after context reset cannot settle anything"
        );
    }

    use super::*;

    unsafe extern "C" fn unused_string_free(_: cef_string_userfree_utf16_t) {}
    fn process_state(gpu_capture: Option<GpuCapture>) -> Arc<Process> {
        Arc::new(Process {
            gpu_capture,
            wayland: None,
            transfer_trace: false,
            paint_rate: AtomicU32::new(30),
            free_string: unused_string_free,
            stopping: AtomicBool::new(false),
            started: Instant::now(),
            audio: Audio::new(0),
            problems: Mutex::new(super::super::page_problems::PageProblems::new(
                "",
                crate::assets::ProjectFiles::open(std::path::Path::new(env!("CARGO_MANIFEST_DIR")))
                    .unwrap(),
                false,
            )),
        })
    }

    fn view_state(process: Arc<Process>) -> Arc<View> {
        numbered_view_state(process, crate::CefViewId::FIRST)
    }

    fn numbered_view_state(process: Arc<Process>, id: crate::CefViewId) -> Arc<View> {
        Arc::new(View {
            id,
            process,
            width: AtomicU32::new(1),
            height: AtomicU32::new(1),
            scale120: AtomicU32::new(120),
            generation: AtomicU64::new(1),
            sequence: AtomicU64::new(0),
            paint_extent: AtomicU64::new(0),
            paint_callbacks: AtomicU64::new(0),
            paint_lock_drop: AtomicU64::new(0),
            paint_no_buffer: AtomicU64::new(0),
            force_full: AtomicU64::new(1),
            browser: AtomicPtr::new(ptr::null_mut()),
            render: AtomicPtr::new(ptr::null_mut()),
            life: AtomicPtr::new(ptr::null_mut()),
            load: AtomicPtr::new(ptr::null_mut()),
            request: AtomicPtr::new(ptr::null_mut()),
            observer: AtomicPtr::new(ptr::null_mut()),
            display: AtomicPtr::new(ptr::null_mut()),
            had_document: AtomicBool::new(false),
            readiness: Mutex::new(Readiness::new(1)),
            start_deadline: None,
            startup_cutoff: AtomicU64::new(0),
            document_ready: AtomicBool::new(false),
            document_revision: AtomicU64::new(0),
            property_revision: AtomicU64::new(0),
            property_fence: AtomicBool::new(false),
            properties: Mutex::new(crate::cef_property_state::Properties::new(0)),
            general: Mutex::new(crate::cef_general::General::new(30).unwrap()),
            media: Mutex::default(),
            activation: Mutex::new(crate::cef::activation::ActivationCapture::new()),
            activity: Mutex::new(crate::cef::activity::Activity::default()),
            activity_gate: AtomicBool::new(true),
            document_response: Mutex::new(None),
            target_url: String::new(),
            navigation: Mutex::new(Navigation::new("", false)),
            closed: AtomicBool::new(false),
            renderer_terminated: OnceLock::new(),
            graphics_lost: AtomicBool::new(false),
            pool: Mutex::new(Pool {
                free: Vec::new(),
                gpu_free: (0..cef_gpu_frames::SLOTS).rev().collect(),
                gpu_extent: None,
                pending: None,
                held: None,
                metrics: crate::cef_metrics::PaintMetrics::default(),
                damage: crate::cef_damage::Damage::Full,
                force_transferred: 0,
            }),
            spectrum: Mutex::new(SpectrumBridge::new(AudioTest::default())),
            audio_handler: AtomicPtr::new(ptr::null_mut()),
            audio_stream: AtomicBool::new(false),
            #[cfg(debug_assertions)]
            readiness_fault: ReadinessFault::new(ReadinessFaultKind::None),
        })
    }

    fn state() -> Arc<View> {
        view_state(process_state(None))
    }

    fn ready_gpu_state() -> Arc<View> {
        ready_state(state())
    }

    /// `view` with its startup readiness sequence complete.
    fn ready_state(view: Arc<View>) -> Arc<View> {
        {
            let mut ready = view.readiness.lock().unwrap();
            ready.navigate();
            ready.main_loaded();
            ready.loading(false);
            let capture = ready.request(Duration::ZERO, 1).unwrap();
            ready.captured(capture.id);
            assert!(ready.draw_queued(capture.revision, 2));
            assert!(ready.published(2));
        }
        view.sequence.store(2, Ordering::Relaxed);
        view
    }

    #[test]
    fn gpu_paint_stream_uses_three_slots_plus_one_during_activation() {
        use std::collections::{BTreeSet, VecDeque};

        let view = ready_gpu_state();
        let extent = [1, 1];
        let mut used = BTreeSet::new();
        let mut published = VecDeque::<Paint>::new();
        let render = |published: &VecDeque<Paint>, used: &mut BTreeSet<u32>| {
            let previous = view.sequence.load(Ordering::Relaxed);
            accept_paint(&view, extent, |pool, held, header| {
                copy_gpu_paint(&view, pool, held, extent, header.sequence, |slot| {
                    assert!(published.iter().all(|paint| paint.gpu_slot() != Some(slot)));
                    used.insert(slot);
                    CopyOutcome::Copied
                })
            });
            assert_eq!(view.sequence.load(Ordering::Relaxed), previous + 1);
        };
        for _ in 0..8 {
            for _ in 0..4 {
                render(&published, &mut used);
            }
            let mut pool = view.pool.lock().unwrap();
            if published.len() == 2 {
                pool.recycle(published.pop_front().unwrap().pixels);
            }
            published.push_back(pool.take_publication().unwrap().0);
        }
        assert_eq!(published.len(), 2);
        render(&published, &mut used);
        assert_eq!(used.len(), 3);
        let pending_slot = view
            .pool
            .lock()
            .unwrap()
            .pending
            .as_ref()
            .unwrap()
            .gpu_slot();

        {
            let mut activation = view.activation.lock().unwrap();
            let snapshot = activation_view(&view);
            activation.context(Some((1, 2, snapshot.document)));
            activation.outcome(
                crate::cef_general::Ticket {
                    context: 1,
                    process: 2,
                    document: snapshot.document,
                    fps: 30,
                    attempt: 1,
                },
                crate::cef_general::Outcome::Applied,
            );
            let floor = view.sequence.load(Ordering::Relaxed);
            assert!(activation.begin(1, snapshot, floor).is_some());
        }
        for _ in 0..8 {
            render(&published, &mut used);
            let pool = view.pool.lock().unwrap();
            assert_eq!(pool.pending.as_ref().unwrap().gpu_slot(), pending_slot);
            assert_ne!(pool.held.as_ref().unwrap().gpu_slot(), pending_slot);
            assert!(pool.gpu_free.is_empty());
        }
        assert_eq!(used.len(), 4);
    }

    #[test]
    fn skipped_in_place_copy_keeps_the_pending_paint_token() {
        let view = ready_gpu_state();
        let extent = [1, 1];
        accept_paint(&view, extent, |pool, held, header| {
            copy_gpu_paint(&view, pool, held, extent, header.sequence, |_| {
                CopyOutcome::Copied
            })
        });
        let sequence = view.sequence.load(Ordering::Relaxed);
        let slot = view
            .pool
            .lock()
            .unwrap()
            .pending
            .as_ref()
            .unwrap()
            .gpu_slot();
        accept_paint(&view, extent, |pool, held, header| {
            copy_gpu_paint(&view, pool, held, extent, header.sequence, |target| {
                assert_eq!(Some(target), slot);
                CopyOutcome::Skipped
            })
        });
        assert_eq!(view.sequence.load(Ordering::Relaxed), sequence);
        let mut pool = view.pool.lock().unwrap();
        assert_eq!(pool.gpu_free.len(), cef_gpu_frames::SLOTS as usize - 1);
        let (paint, damage) = pool.take_publication().unwrap();
        assert_eq!(paint.header.sequence, sequence);
        assert_eq!(damage, Damage::Full);
        assert!(matches!(
            paint.pixels,
            Pixels::Gpu(gpu) if Some(gpu.slot) == slot && gpu.copy_sequence == sequence
        ));
    }

    #[test]
    fn gpu_pool_waits_for_publication_ack_and_drops_when_full() {
        let view = state();
        let mut pool = view.pool.lock().unwrap();
        let (host, helper) = crate::cef_frames::pair().unwrap();
        let mut sender = crate::cef_frames::OneViewSender::new(helper, 0);
        let mut receiver = crate::cef_frames::OneViewReceiver::new(host, 0);
        let extent = [1, 1];

        let leased_slot = take_gpu_slot(&view, &mut pool, extent).unwrap();
        let mut slots = cef_gpu_frames::ViewSlotTables::launched(1, extent);
        slots.record_fixture_copy(leased_slot, extent);
        receiver.allow_gpu(Arc::new(Mutex::new(slots)));
        sender
            .begin_view_damage(
                Header {
                    kind: crate::cef_ipc::Kind::Frame,
                    generation: 1,
                    sequence: 1,
                    nanos: 0,
                    width: 1,
                    height: 1,
                    payload: 0,
                },
                Pixels::Gpu(GpuPaint {
                    slot: leased_slot,
                    copy_sequence: 1,
                }),
                Damage::Full,
                1,
                0,
                crate::cef_frames::PublicationFlags {
                    document_ready: true,
                    activation: 0,
                },
            )
            .unwrap();
        sender.tick().unwrap();
        let paint = receiver.poll(1, extent).unwrap().unwrap();
        sender.tick().unwrap();
        assert!(sender.take_recycled().is_none());

        let other_slots: Vec<_> = (1..cef_gpu_frames::SLOTS)
            .map(|_| take_gpu_slot(&view, &mut pool, extent).unwrap())
            .collect();
        assert!(!other_slots.contains(&leased_slot));
        let cutoff = view.force_full.load(Ordering::Acquire);
        assert_eq!(take_gpu_slot(&view, &mut pool, extent), None);
        assert_eq!(view.force_full.load(Ordering::Acquire), cutoff + 1);

        receiver.recycle(paint).unwrap();
        sender.tick().unwrap();
        pool.recycle(sender.take_recycled().unwrap());
        assert_eq!(take_gpu_slot(&view, &mut pool, extent), Some(leased_slot));
        assert!(sender.take_recycled().is_none());
    }

    #[test]
    fn persistent_gpu_reject_uses_the_first_reason_and_accept_resets_the_streak() {
        let mut streak = RejectStreak::default();
        assert_eq!(streak.reject(RejectReason::Extent), None);
        for _ in 1..29 {
            assert_eq!(streak.reject(RejectReason::Modifier), None);
        }
        streak.accept();
        assert_eq!(streak.reject(RejectReason::Format), None);
        for _ in 1..29 {
            assert_eq!(streak.reject(RejectReason::Modifier), None);
        }
        let fault = streak.reject(RejectReason::Modifier).unwrap();
        assert_eq!(
            fault.to_string(),
            "persistent reject: unsupported DMA-BUF format"
        );
        assert_eq!(fault.encode().and_then(CopyFault::decode), Some(fault));
    }

    #[test]
    fn unoffered_modifier_after_ready_counts_towards_the_gpu_fault() {
        let (socket, _peer) = crate::cef_frames::pair().unwrap();
        let (_read, fault_output) = std::io::pipe().unwrap();
        let view = view_state(process_state(Some(GpuCapture {
            socket,
            modifiers: FrameModifiers::new(vec![0]).unwrap(),
            fault_output: File::from(std::os::fd::OwnedFd::from(fault_output)),
            rejected: AtomicU64::new(0),
            reject_streak: Mutex::new(RejectStreak::default()),
        })));
        view.document_ready.store(true, Ordering::Release);
        let mut handler = Object {
            // SAFETY: The C handler table contains only integers and nullable callbacks.
            api: unsafe { mem::zeroed::<cef_render_handler_t>() },
            refs: AtomicUsize::new(1),
            view,
        };
        // SAFETY: This CEF value type contains only integers and C geometry structs.
        let mut info: cef_accelerated_paint_info_t = unsafe { mem::zeroed() };
        info.size = mem::size_of_val(&info);
        info.extra.size = mem::size_of_val(&info.extra);
        info.plane_count = 1;
        info.format = cef_color_type_t_CEF_COLOR_TYPE_BGRA_8888;
        info.modifier = 1;
        for _ in 0..PERSISTENT_REJECT_LIMIT - 1 {
            // SAFETY: The live stack handler and initialized paint info remain
            // valid throughout the call. The test transfers no browser reference.
            unsafe {
                on_accelerated_paint(
                    &raw mut handler.api,
                    ptr::null_mut(),
                    cef_paint_element_type_t_PET_VIEW,
                    0,
                    ptr::null(),
                    &info,
                );
            }
        }
        let capture = handler.view.process.gpu_capture.as_ref().unwrap();
        assert_eq!(capture.rejected.load(Ordering::Relaxed), 29);
        // Probe the thirtieth decision without invoking the process exit.
        assert_eq!(
            capture
                .reject_streak
                .lock()
                .unwrap()
                .reject(RejectReason::Modifier),
            Some(CopyFault::PersistentReject(RejectReason::Modifier)),
        );
    }

    fn gpu_capture(socket: File) -> GpuCapture {
        let (_read, fault_output) = std::io::pipe().unwrap();
        GpuCapture {
            socket,
            modifiers: FrameModifiers::new(vec![0]).unwrap(),
            fault_output: File::from(std::os::fd::OwnedFd::from(fault_output)),
            rejected: AtomicU64::new(0),
            reject_streak: Mutex::new(RejectStreak::default()),
        }
    }

    #[test]
    fn gpu_copy_requests_carry_their_view() {
        use crate::{
            CefViewId,
            cef_gpu_frames::{CopyWorker, GpuFrame, GpuFrameError, GpuFrameSink, ViewSlotTables},
        };
        #[derive(Default)]
        struct Recording(Mutex<Vec<(CefViewId, usize, [u32; 2])>>);
        impl GpuFrameSink for Recording {
            fn copy_in(
                &self,
                view: CefViewId,
                slot: usize,
                frame: GpuFrame<'_>,
            ) -> Result<(), GpuFrameError> {
                self.0.lock().unwrap().push((view, slot, frame.extent));
                Ok(())
            }
            fn release_view(&self, _: CefViewId) {}
            fn forget_sources(&self, _: CefViewId) {}
        }

        let second = CefViewId::FIRST.next().unwrap();
        let (host, socket) = crate::cef_frames::pair().unwrap();
        let tables = Arc::new(Mutex::new(ViewSlotTables::launched(1, [1, 1])));
        tables.lock().unwrap().create(second, 1, [1, 1]).unwrap();
        let sink = Arc::new(Recording::default());
        let _worker = CopyWorker::start(host, sink.clone(), tables).unwrap();
        let view = ready_state(numbered_view_state(
            process_state(Some(gpu_capture(socket))),
            second,
        ));
        view.pool.lock().unwrap().gpu_free = (0..cef_gpu_frames::SLOTS).rev().collect();
        let mut handler = Object {
            // SAFETY: The C handler table contains only integers and nullable callbacks.
            api: unsafe { mem::zeroed::<cef_render_handler_t>() },
            refs: AtomicUsize::new(1),
            view,
        };
        let source = File::open("/dev/null").unwrap();
        // SAFETY: This CEF value type contains only integers and C geometry structs.
        let mut info: cef_accelerated_paint_info_t = unsafe { mem::zeroed() };
        info.size = mem::size_of_val(&info);
        info.extra.size = mem::size_of_val(&info.extra);
        info.extra.coded_size.width = 1;
        info.extra.coded_size.height = 1;
        info.plane_count = 1;
        info.format = cef_color_type_t_CEF_COLOR_TYPE_BGRA_8888;
        info.planes[0].stride = 4;
        info.planes[0].size = 4;
        info.planes[0].fd = source.as_raw_fd();
        // SAFETY: The live stack handler, paint info and its open plane fd remain
        // valid throughout the call. The test transfers no browser reference.
        unsafe {
            on_accelerated_paint(
                &raw mut handler.api,
                ptr::null_mut(),
                cef_paint_element_type_t_PET_VIEW,
                0,
                ptr::null(),
                &info,
            );
        }
        assert_eq!(*sink.0.lock().unwrap(), [(second, 0, [1, 1])]);
        let capture = handler.view.process.gpu_capture.as_ref().unwrap();
        assert_eq!(capture.rejected.load(Ordering::Relaxed), 0);
        assert!(matches!(
            handler.view.pool.lock().unwrap().take_publication(),
            Some((paint, Damage::Full)) if paint.gpu_slot() == Some(0)
        ));
    }

    #[test]
    fn create_view_is_admitted_on_the_gpu_frame_path() {
        use crate::CefViewId;
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let directory = std::env::temp_dir().join(format!(
            "wlr-helper-wl-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let second = CefViewId::FIRST.next().unwrap();
        let third = second.next().unwrap();
        let mut ids = crate::cef_ipc::ViewIds::launched();
        for view in [second, third] {
            assert_eq!(
                admit_create(&mut ids, &create_view(view))
                    .unwrap()
                    .map(|create| create.view),
                Some(view)
            );
        }
        let (socket, _peer) = crate::cef_frames::pair().unwrap();
        let first_viewport = crate::CefViewport::new([64, 48], 120).unwrap();
        let process = Arc::new(Process {
            wayland: Some(
                WaylandStub::start(
                    &directory.join("wayland-0"),
                    std::path::Path::new("/dev/zero"),
                    CefViewId::FIRST,
                    first_viewport.physical_size(),
                    FrameModifiers::new(vec![0]).unwrap(),
                )
                .unwrap(),
            ),
            ..Arc::into_inner(process_state(Some(gpu_capture(socket)))).unwrap()
        });
        let template = PageTemplate {
            accelerated: true,
            ..template(false)
        };
        let first = build_view(&process, &template, params(CefViewId::FIRST), None).unwrap();
        // The second view is taller than the output: the output grows, so its
        // readiness retries a capture cropped by the old output.
        let grown = build_view(
            &process,
            &template,
            ViewParams {
                viewport: crate::CefViewport::new([32, 96], 120).unwrap(),
                ..params(second)
            },
            None,
        )
        .unwrap();
        let within = build_view(
            &process,
            &template,
            ViewParams {
                viewport: crate::CefViewport::new([16, 16], 120).unwrap(),
                ..params(third)
            },
            None,
        )
        .unwrap();
        for (view, retries) in [(&first, false), (&grown, true), (&within, false)] {
            assert_eq!(
                view.readiness.lock().unwrap().revision(),
                u64::from(retries),
                "{:?}",
                view.id
            );
            assert_eq!(
                view.pool.lock().unwrap().gpu_free.len(),
                cef_gpu_frames::SLOTS as usize,
                "{:?} has its own GPU slots",
                view.id
            );
        }
        drop((first, grown, within));
        drop(process);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn skipped_gpu_copy_returns_the_slot_and_requests_full_damage() {
        let view = state();
        let mut pool = view.pool.lock().unwrap();
        let extent = [1, 1];
        let cutoff = view.force_full.load(Ordering::Acquire);
        for _ in 0..cef_gpu_frames::SLOTS {
            assert!(
                copy_gpu_paint(&view, &mut pool, false, extent, 1, |_| {
                    CopyOutcome::Skipped
                })
                .is_none()
            );
        }
        assert_eq!(
            view.force_full.load(Ordering::Acquire),
            cutoff + u64::from(cef_gpu_frames::SLOTS)
        );
        for expected in 0..cef_gpu_frames::SLOTS {
            assert!(matches!(
                copy_gpu_paint(&view, &mut pool, false, extent, 1, |_| CopyOutcome::Copied),
                Some((Pixels::Gpu(gpu), Damage::Full)) if gpu.slot == expected
            ));
        }
    }

    /// Startup up to the finished capture `id`, which also covers the general settings.
    fn capturing_state(outcome: crate::cef_general::Outcome) -> (Arc<View>, i32) {
        let view = state();
        let id = {
            let mut readiness = view.readiness.lock().unwrap();
            readiness.main_loaded();
            readiness.loading(false);
            readiness.request(Duration::ZERO, 0).unwrap().id
        };
        let snapshot = activation_view(&view);
        let mut activation = view.activation.lock().unwrap();
        activation.context(Some((1, 2, snapshot.document)));
        activation.outcome(
            crate::cef_general::Ticket {
                context: 1,
                process: 2,
                document: snapshot.document,
                fps: 30,
                attempt: 1,
            },
            outcome,
        );
        assert!(activation.settings_delivered());
        assert!(activation.begin(id, snapshot, 0).is_some());
        drop(activation);
        (view, id)
    }

    fn draw(view: &View, outcome: CopyOutcome) -> bool {
        let mut taken = false;
        accept_paint(view, [1, 1], |pool, held, header| {
            taken = true;
            copy_gpu_paint(view, pool, held, [1, 1], header.sequence, |_| outcome)
        });
        taken
    }

    /// One capture serves the document and its settings; what is drawn before it
    /// finished, perhaps without them, never leaves the helper.
    #[test]
    fn the_first_draw_after_the_capture_shows_the_page_with_its_settings() {
        for (outcome, kind) in [
            (crate::cef_general::Outcome::Applied, 1),
            (crate::cef_general::Outcome::NoListener, 2),
        ] {
            let (view, id) = capturing_state(outcome);
            assert!(!draw(&view, CopyOutcome::Copied), "a Draw of before");
            let asked = view.force_full.load(Ordering::Acquire);
            finish_capture(&view, id, Ok([1, 1]));
            assert!(
                view.force_full.load(Ordering::Acquire) > asked,
                "a page that stands still is asked for a Draw"
            );
            assert!(view.pool.lock().unwrap().pending.is_none());

            assert!(draw(&view, CopyOutcome::Copied));
            assert!(!view.document_ready.load(Ordering::Acquire));
            let (paint, damage) = view.pool.lock().unwrap().take_publication().unwrap();
            assert!(paint.ready_barrier);
            assert_eq!(paint.activation, kind);
            assert_eq!(damage, Damage::Full);
            let sequence = paint.header.sequence;
            assert_eq!(startup_published(&view, sequence), Some(paint.force_cutoff));
            assert!(view.document_ready.load(Ordering::Acquire));
            assert!(!view.activation.lock().unwrap().quiescent());
            activation_published(&view, sequence).unwrap();
            assert!(view.activation.lock().unwrap().quiescent());
        }
    }

    #[test]
    fn a_skipped_first_copy_waits_for_the_next_draw() {
        let (view, id) = capturing_state(crate::cef_general::Outcome::Applied);
        finish_capture(&view, id, Ok([1, 1]));
        let cutoff = view.force_full.load(Ordering::Acquire);
        assert!(draw(&view, CopyOutcome::Skipped));
        assert_eq!(view.force_full.load(Ordering::Acquire), cutoff + 1);
        assert!(view.pool.lock().unwrap().pending.is_none());
        assert!(view.readiness.lock().unwrap().waiting_for_draw());
        assert!(draw(&view, CopyOutcome::Copied));
        let (paint, _) = view.pool.lock().unwrap().take_publication().unwrap();
        assert!(paint.ready_barrier && paint.activation == 1);
    }

    #[test]
    fn a_capture_of_another_size_or_without_an_image_qualifies_no_draw() {
        for extent in [Ok([2, 1]), Err(WebError::Limit("no image"))] {
            let (view, id) = capturing_state(crate::cef_general::Outcome::Applied);
            finish_capture(&view, id, extent);
            assert!(!draw(&view, CopyOutcome::Copied));
            assert!(view.readiness.lock().unwrap().fault().is_some());
        }
    }

    #[test]
    fn activity_pcm_reset_serializes_old_copy_position_commit_and_new_epoch() {
        let view = state();
        let old = view.process.audio.reset_epoch().unwrap();
        let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
        let (finish_tx, finish_rx) = std::sync::mpsc::sync_channel(1);
        let producer = Arc::clone(&view);
        let copying = std::thread::spawn(move || {
            let _edge = producer.process.audio.edge.lock().unwrap();
            let epoch = producer.process.audio.generation.load(Ordering::Acquire);
            let position = producer.process.audio.frames.load(Ordering::Acquire);
            producer
                .process
                .audio
                .mailbox
                .push_planar(
                    &[0.25; 2],
                    &[0.0; 2],
                    crate::audio::pcm_timestamp(position),
                    epoch,
                )
                .unwrap()
                .queued();
            entered_tx.send(()).unwrap();
            finish_rx.recv_timeout(Duration::from_secs(1)).unwrap();
            producer.process.audio.frames.fetch_add(2, Ordering::AcqRel);
        });
        entered_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(view.process.audio.edge.try_lock().is_err());
        view.activity_gate.store(false, Ordering::Release);
        let reset = Arc::clone(&view);
        let resetting = std::thread::spawn(move || reset.process.audio.reset_epoch().unwrap());
        finish_tx.send(()).unwrap();
        copying.join().unwrap();
        let new = resetting.join().unwrap();
        assert_eq!(new, old + 1);
        assert_eq!(view.process.audio.frames.load(Ordering::Acquire), 0);
        assert!(
            view.process.audio.mailbox.pop().unwrap().is_none(),
            "old epoch never donated"
        );
        // Actual callback under a closed gate cannot donate frames/fault a reset.
        // SAFETY: CEF POD handler has nullable callbacks; only its live size/root
        // and View are consulted by the directly invoked callback below.
        let mut handler: cef_audio_handler_t = unsafe { mem::zeroed() };
        handler.base.size = mem::size_of::<cef_audio_handler_t>();
        let object = object(handler, Arc::clone(&view));
        let left = [0.5; 2];
        let right = [0.0; 2];
        let mut channels = [left.as_ptr(), right.as_ptr()];
        // SAFETY: local handler root and two borrowed2-frame channels remain live;
        // null browser transfers no reference, just as the Ref ownership wrapper allows.
        unsafe {
            audio_packet(object.cast(), ptr::null_mut(), channels.as_mut_ptr(), 2, 0);
            drop(Box::from_raw(object));
        }
        assert_eq!(view.process.audio.frames.load(Ordering::Acquire), 0);
        assert_eq!(view.process.audio.fault.load(Ordering::Acquire), 0);
    }

    /// Chromium float PCM is not clamped before CefAudioHandler (WebAudio gain
    /// above one, inter-sample codec peaks): a finite sample outside [-1, 1]
    /// is clamped once here and never ends the wallpaper.
    #[test]
    fn finite_pcm_sample_outside_unit_range_is_clamped_without_fault() {
        let view = state();
        view.process.audio.reset_epoch().unwrap();
        view.audio_stream.store(true, Ordering::Release);
        // SAFETY: CEF POD handler has nullable callbacks; only its live size/root
        // and View are consulted by the directly invoked callback below.
        let mut handler: cef_audio_handler_t = unsafe { mem::zeroed() };
        handler.base.size = mem::size_of::<cef_audio_handler_t>();
        let object = object(handler, Arc::clone(&view));
        let left = [1.5, 0.25];
        let right = [-3.0, -1.0];
        let mut channels = [left.as_ptr(), right.as_ptr()];
        // SAFETY: local handler root and two borrowed 2-frame channels remain live;
        // null browser transfers no reference, just as the Ref ownership wrapper allows.
        unsafe {
            audio_packet(object.cast(), ptr::null_mut(), channels.as_mut_ptr(), 2, 0);
        }
        assert_eq!(
            view.process.audio.fault.load(Ordering::Acquire),
            0,
            "a loud finite sample is not a terminal PCM fault"
        );
        assert_eq!(view.process.audio.frames.load(Ordering::Acquire), 2);
        assert_eq!(view.process.audio.clamped.load(Ordering::Relaxed), 2);
        let block = view
            .process
            .audio
            .mailbox
            .pop()
            .unwrap()
            .expect("clamped packet queued");
        assert_eq!(block.samples, [1.0, -1.0, 0.25, -1.0]);
        view.process.audio.mailbox.recycle(block).unwrap();
        // NaN/Inf remain a fault: they carry no audio and poison the mixer.
        let left = [f32::NAN, 0.0];
        let mut channels = [left.as_ptr(), right.as_ptr()];
        // SAFETY: same live handler root and borrowed 2-frame channels as above.
        unsafe {
            audio_packet(object.cast(), ptr::null_mut(), channels.as_mut_ptr(), 2, 0);
            drop(Box::from_raw(object));
        }
        assert_eq!(
            PcmFault::from_code(view.process.audio.fault.load(Ordering::Acquire)),
            Some(PcmFault::NonFiniteSample)
        );
    }

    #[test]
    fn actual_property_ack_no_listener_preserves_coverage_and_late_applied_reset() {
        use crate::cef_property_state::{Outcome, Properties};

        let view = state();
        view.document_revision.store(1, Ordering::Release);
        {
            let mut properties = view.properties.lock().unwrap();
            *properties = Properties::new(1);
            properties.accept(1, br#"{"x":{"value":1}}"#).unwrap();
            properties.context(Some((1, 22, 1)));
        }
        view.document_ready.store(true, Ordering::Release);
        {
            let mut ready = view.readiness.lock().unwrap();
            ready.navigate();
            ready.main_loaded();
            ready.loading(false);
            let capture = ready.request(Duration::ZERO, 1).unwrap();
            ready.captured(capture.id);
            assert!(ready.draw_queued(capture.revision, 2));
            assert!(ready.published(2));
            assert!(ready.ready());
        }
        let request = |millis| {
            let ticket = view
                .properties
                .lock()
                .unwrap()
                .request(Duration::from_millis(millis), true, true)
                .unwrap()
                .unwrap()
                .ticket;
            view.property_fence.store(true, Ordering::Release);
            ticket
        };
        // First NoListener settles initial properties without inventing damage,
        // changing the applied revision or reopening the completed capture cycle.
        let initial = request(0);
        acknowledge_properties(&view, initial, Outcome::NoListener, || Duration::ZERO);
        assert_eq!(view.force_full.load(Ordering::Acquire), 1);
        assert!(!view.property_fence.load(Ordering::Acquire));
        assert!(view.document_ready.load(Ordering::Acquire));
        assert!(view.readiness.lock().unwrap().ready());
        assert!(view.properties.lock().unwrap().capture_ready());
        assert_eq!(view.property_revision.load(Ordering::Acquire), 0);
        let retry = request(250);
        view.pool.lock().unwrap().free.push(Vec::with_capacity(4));
        // SAFETY: generated callback table is a zero-valid C POD; the exact base
        // installed below owns this Rust Object and no CEF runtime is called.
        let mut table: cef_render_handler_t = unsafe { mem::zeroed() };
        table.base = base::<cef_render_handler_t>();
        let handler = object(table, Arc::clone(&view));
        // SAFETY: one owned+1 Rust Object with the exact generated offset-zero
        // base; this guard outlives every direct callback invocation below.
        let _owner = unsafe { Ref::owned(handler.cast::<cef_render_handler_t>()) }.unwrap();
        let buffer = [157u8, 79, 19, 255];
        let rect = cef_rect_t {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        };
        // SAFETY: live exact handler, null browser transfers no ref, one readable
        // rect and4 pixel bytes for the declared1x1 view; no native function runs.
        unsafe {
            on_paint(
                handler.cast(),
                ptr::null_mut(),
                0,
                1,
                &rect,
                buffer.as_ptr().cast(),
                1,
                1,
            );
        }
        assert!(view.pool.lock().unwrap().pending.is_none());
        assert_eq!(view.sequence.load(Ordering::Acquire), 0);
        assert_eq!(view.force_full.load(Ordering::Acquire), 2);
        acknowledge_properties(&view, retry, Outcome::NoListener, || {
            Duration::from_millis(250)
        });
        assert_eq!(view.force_full.load(Ordering::Acquire), 2);
        assert!(!view.property_fence.load(Ordering::Acquire));
        assert!(view.document_ready.load(Ordering::Acquire));
        assert!(view.readiness.lock().unwrap().ready());
        // SAFETY: same retained table/borrowed byte buffers as above.
        unsafe {
            on_paint(
                handler.cast(),
                ptr::null_mut(),
                0,
                1,
                &rect,
                buffer.as_ptr().cast(),
                1,
                1,
            );
        }
        let pool = view.pool.lock().unwrap();
        let accepted = pool.pending.as_ref().unwrap();
        assert_eq!(accepted.properties, 0);
        assert!(matches!(&accepted.pixels, Pixels::Cpu(bytes) if bytes.as_slice() == buffer));
        assert_eq!(accepted.force_cutoff, 2);
        drop(pool);
        // A repeated probe with no Draw must leave the outstanding coverage
        // request unchanged. A listener installed later still applies revision1.
        let retry = request(750);
        acknowledge_properties(&view, retry, Outcome::NoListener, || {
            Duration::from_millis(750)
        });
        assert_eq!(view.force_full.load(Ordering::Acquire), 2);
        assert!(view.readiness.lock().unwrap().ready());
        let late = request(1750);
        acknowledge_properties(&view, late, Outcome::Applied, || {
            Duration::from_millis(1750)
        });
        assert!(!view.property_fence.load(Ordering::Acquire));
        assert_eq!(view.property_revision.load(Ordering::Acquire), 1);
        assert!(!view.document_ready.load(Ordering::Acquire));
        assert!(!view.readiness.lock().unwrap().ready());
        assert!(view.pool.lock().unwrap().pending.is_none());
        assert_eq!(view.force_full.load(Ordering::Acquire), 3);
        assert_eq!(view.generation.load(Ordering::Acquire), 1);
        assert_eq!(view.document_revision.load(Ordering::Acquire), 1);
    }

    #[test]
    fn old_snapshot_cannot_consume_force_request_created_after_capture() {
        let view = state();
        let rect = crate::cef_damage::Rect {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        };
        let mut pool = view.pool.lock().unwrap();
        let paint = |sequence, force_cutoff| Paint {
            header: Header {
                kind: crate::cef_ipc::Kind::Frame,
                generation: 1,
                sequence,
                nanos: 0,
                width: 1,
                height: 1,
                payload: 4,
            },
            pixels: Pixels::Cpu(vec![0; 4]),
            force_cutoff,
            document: 1,
            properties: 0,
            ready_barrier: false,
            activation: 0,
        };
        pool.pending = Some(paint(1, 1));
        pool.damage = crate::cef_damage::Damage::Rect(rect);
        view.force_full(); // request2 after snapshot1 was captured, before it is taken.
        let (_, damage) = pool.take_publication().unwrap();
        assert_eq!(damage, crate::cef_damage::Damage::Full);
        assert_eq!(pool.force_transferred, 1);
        assert_eq!(view.force_full.load(Ordering::Acquire), 2);
        pool.pending = Some(paint(2, 2));
        pool.damage = crate::cef_damage::Damage::Rect(rect);
        let (_, damage) = pool.take_publication().unwrap();
        assert_eq!(damage, crate::cef_damage::Damage::Full);
        assert_eq!(pool.force_transferred, 2);
        pool.pending = Some(paint(3, 2));
        pool.damage = crate::cef_damage::Damage::Rect(rect);
        assert_eq!(
            pool.take_publication().unwrap().1,
            crate::cef_damage::Damage::Rect(rect)
        );
    }
    #[test]
    fn callback_references_are_atomic_and_destroy_state_exactly_once() {
        let view = state();
        let weak = Arc::downgrade(&view);
        let process = Arc::downgrade(&view.process);
        let object = object(base::<cef_base_ref_counted_t>(), view);
        let address = object as usize;
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(move || {
                    let base = address as *mut cef_base_ref_counted_t;
                    for _ in 0..1000 {
                        // SAFETY: the main test root keeps Object alive across all scoped
                        // threads. Each add creates exactly the reference this thread releases.
                        unsafe {
                            add_ref::<cef_base_ref_counted_t>(base);
                        }
                        // SAFETY: matching retained reference; no thread removes the root.
                        assert_eq!(unsafe { release::<cef_base_ref_counted_t>(base) }, 0);
                    }
                });
            }
        });
        // SAFETY: all threads joined; the root is the sole remaining stable reference.
        let sole = unsafe { has_one::<cef_base_ref_counted_t>(object.cast()) };
        assert_eq!(sole, 1);
        assert!(
            weak.upgrade().is_some(),
            "state remains alive while root is owned"
        );
        // SAFETY: this removes the one remaining root reference; pointer is never used again.
        let destroyed = unsafe { release::<cef_base_ref_counted_t>(object.cast()) };
        assert_eq!(destroyed, 1);
        assert!(
            weak.upgrade().is_none(),
            "last release destroys view state exactly once"
        );
        assert!(
            process.upgrade().is_none(),
            "the destroyed view releases its process state"
        );
    }
    fn template(local_audio: bool) -> PageTemplate {
        PageTemplate {
            target_url: "http://127.0.0.1:1/index.html".into(),
            frame_rate: 30,
            accelerated: false,
            local_audio,
            epoch: 0,
            audio_test: AudioTest::default(),
            #[cfg(debug_assertions)]
            readiness_fault: ReadinessFaultKind::None,
        }
    }

    fn creation(id: crate::CefViewId) -> crate::cef_ipc::CreateView {
        crate::cef_ipc::CreateView {
            view: id,
            viewport: crate::CefViewport::new([64, 48], 120).unwrap(),
            generation: 1,
            properties: 0,
            startup_deadline: crate::CEF_FIRST_PAINT_BUDGET,
        }
    }

    fn params(id: crate::CefViewId) -> ViewParams {
        ViewParams::created(creation(id))
    }

    fn create_view(id: crate::CefViewId) -> [u8; crate::cef_ipc::CREATE_VIEW_BYTES] {
        creation(id).encode()
    }

    fn asset_server() -> AssetServer {
        let root =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/web/timed");
        AssetServer::at_root(&root, "index.html").unwrap()
    }

    #[test]
    fn created_view_starts_with_the_host_deadline() {
        let mut creation = creation(crate::CefViewId::FIRST.next().unwrap());
        creation.startup_deadline = Duration::from_nanos(987_654_321);
        assert_eq!(
            ViewParams::created(creation).startup_deadline,
            Duration::from_nanos(987_654_321),
            "the host owns every view's first-paint deadline"
        );
    }

    #[test]
    fn closing_view_forgets_its_document_and_frees_its_place_once_released() {
        let mut ids = crate::cef_ipc::ViewIds::launched();
        let mut server = asset_server();
        let url = server.url().to_owned();
        let mut view = crate::CefViewId::FIRST;
        server.watch_document(view, 1, Some(&url)).unwrap();
        for _ in 1..crate::cef_ipc::MAX_VIEWS {
            view = view.next().unwrap();
            admit_create(&mut ids, &create_view(view)).unwrap();
            server.watch_document(view, 1, Some(&url)).unwrap();
        }
        let closed = crate::CefViewId::FIRST.next().unwrap();
        admit_close(&mut ids, &mut server, &crate::cef_ipc::close_view(closed)).unwrap();
        let next = view.next().unwrap();
        assert!(
            admit_create(&mut ids, &create_view(next)).is_err(),
            "a closing view holds its place until its browser is gone"
        );
        ids.released(closed).unwrap();
        admit_create(&mut ids, &create_view(next)).unwrap();
        server
            .watch_document(next, 1, Some(&url))
            .expect("the closed view's watch is gone, so the next view can watch");
    }

    #[test]
    fn create_view_requires_the_next_view_id() {
        use crate::CefViewId;
        let second = CefViewId::FIRST.next().unwrap();
        let third = second.next().unwrap();
        let mut ids = crate::cef_ipc::ViewIds::launched();
        for wrong in [third, CefViewId::FIRST] {
            assert!(matches!(
                admit_create(&mut ids, &create_view(wrong)),
                Err(WebError::Limit(_))
            ));
        }
        assert_eq!(
            admit_create(&mut ids, &create_view(second)[..39]).unwrap(),
            None,
            "a partial creation waits for the rest"
        );
        assert_eq!(
            admit_create(&mut ids, &create_view(second))
                .unwrap()
                .map(|create| create.view),
            Some(second)
        );
        assert!(
            admit_create(&mut ids, &create_view(second)).is_err(),
            "a number is issued once"
        );
    }

    #[test]
    fn create_view_beyond_max_views_is_a_protocol_fault() {
        let mut ids = crate::cef_ipc::ViewIds::launched();
        let mut view = crate::CefViewId::FIRST;
        for _ in 1..crate::cef_ipc::MAX_VIEWS {
            view = view.next().unwrap();
            assert!(admit_create(&mut ids, &create_view(view)).is_ok());
        }
        let beyond = view.next().unwrap();
        assert!(matches!(
            admit_create(&mut ids, &create_view(beyond)),
            Err(WebError::Limit(_))
        ));
        assert_eq!(ids.state(beyond), crate::cef_ipc::ViewState::Unissued);
        admit_close(
            &mut ids,
            &mut asset_server(),
            &crate::cef_ipc::close_view(view),
        )
        .unwrap();
        ids.released(view).unwrap();
        assert_eq!(
            admit_create(&mut ids, &create_view(beyond))
                .unwrap()
                .map(|create| create.view),
            Some(beyond),
            "a closed view frees its place for the next number"
        );
    }

    #[test]
    fn close_of_the_last_view_is_a_protocol_fault() {
        use crate::{CefViewId, cef_ipc::close_view};
        let first = CefViewId::FIRST;
        let second = first.next().unwrap();
        let mut ids = crate::cef_ipc::ViewIds::launched();
        let server = &mut asset_server();
        assert!(matches!(
            admit_close(&mut ids, server, &close_view(first)),
            Err(WebError::Limit(_))
        ));
        admit_create(&mut ids, &create_view(second)).unwrap();
        assert_eq!(
            admit_close(&mut ids, server, &close_view(first)[..15]).unwrap(),
            None
        );
        assert_eq!(
            admit_close(&mut ids, server, &close_view(first)).unwrap(),
            Some(first)
        );
        for invalid in [second, first, second.next().unwrap()] {
            assert!(
                admit_close(&mut ids, server, &close_view(invalid)).is_err(),
                "{invalid:?}: last open, closing or unissued"
            );
        }
        assert_eq!(ids.state(second), crate::cef_ipc::ViewState::Open);
    }

    #[test]
    fn control_for_a_closed_view_is_skipped_whole() {
        use crate::{CefViewId, cef_ipc};
        let first = CefViewId::FIRST;
        let second = first.next().unwrap();
        let mut ids = cef_ipc::ViewIds::launched();
        admit_create(&mut ids, &create_view(second)).unwrap();
        admit_close(&mut ids, &mut asset_server(), &cef_ipc::close_view(first)).unwrap();
        let addressed = |signature: &[u8; 4], length: usize, view: CefViewId| {
            let mut message = vec![0; length];
            message[..4].copy_from_slice(signature);
            cef_ipc::put_view(&mut message, view);
            message
        };
        // A property update split in two chunks, each framed by its own size.
        let property_chunk = |size: usize| {
            let mut chunk = addressed(b"WLPR", crate::cef_property_wire::HEADER + size, first);
            chunk[28..32].copy_from_slice(&(size as u32).to_le_bytes());
            chunk
        };
        let mut media = addressed(b"WLMD", 28 + 17, first);
        media[24..28].copy_from_slice(&17u32.to_le_bytes());
        let viewport = crate::CefViewport::new([64, 48], 120).unwrap();
        let closed = [
            cef_ipc::viewport_control(first, viewport, 2).to_vec(),
            property_chunk(crate::cef_property_wire::PAYLOAD),
            property_chunk(9),
            media,
            addressed(b"WLBA", crate::cef_activity::CONTROL_BYTES, first),
            addressed(b"WLPT", crate::cef_pointer::BYTES, first),
        ];
        let mut control: Vec<u8> = closed.concat();
        control.extend_from_slice(&cef_ipc::viewport_control(second, viewport, 3));
        for message in &closed {
            assert_eq!(
                address(&ids, &control[..message.len() - 1]).unwrap(),
                None,
                "a partial message of a closed view waits for the rest"
            );
            assert_eq!(
                address(&ids, &control).unwrap(),
                Some(Addressed::Skip(message.len()))
            );
            control.drain(..message.len());
        }
        assert_eq!(
            address(&ids, &control).unwrap(),
            Some(Addressed::View(second, cef_ipc::ViewControl::Viewport)),
            "the open view's message after the skipped ones is intact"
        );
        ids.released(first).unwrap();
        let late = cef_ipc::viewport_control(first, viewport, 4);
        assert_eq!(
            address(&ids, &late).unwrap(),
            Some(Addressed::Skip(late.len())),
            "after its browser is gone the view's late messages are still dropped"
        );
        let unissued = cef_ipc::viewport_control(second.next().unwrap(), viewport, 3);
        assert!(matches!(address(&ids, &unissued), Err(WebError::Limit(_))));
    }

    #[test]
    fn spectrum_reaches_every_open_view_and_seeds_a_new_one() {
        use crate::CefViewId;
        let process = process_state(None);
        let template = template(false);
        let second = CefViewId::FIRST.next().unwrap();
        let open = [CefViewId::FIRST, second]
            .map(|id| build_view(&process, &template, params(id), None).unwrap());
        let mut levels = [0.0; 128];
        levels[3] = 0.5;
        let control = crate::audio::spectrum_control(
            &levels,
            7,
            Duration::from_nanos(crate::audio::monotonic_nanos() + 200_000_000),
            crate::AudioState::Running,
            true,
        );
        assert_eq!(spectrum_levels(&control[..27]).unwrap().map(|_| ()), None);
        let delivered = spectrum_levels(&control).unwrap().unwrap();
        assert!(delivered.available);
        let mut latest = None;
        offer_spectrum(&mut latest, open.iter().map(|view| &**view), delivered);
        for view in &open {
            let bridge = view.spectrum.lock().unwrap();
            assert_eq!(
                (bridge.generation, bridge.levels),
                (7, levels),
                "{:?}",
                view.id
            );
            assert!(bridge.dirty);
        }
        let third = build_view(
            &process,
            &template,
            params(second.next().unwrap()),
            latest.as_ref(),
        )
        .unwrap();
        let bridge = third.spectrum.lock().unwrap();
        assert_eq!(
            (bridge.generation, bridge.levels, bridge.available),
            (7, levels, delivered.available),
            "a view created later starts from the latest levels"
        );
    }

    /// Feeds `left`/`right` to the audio packet callback of `view`, as CEF does.
    fn feed_packet(view: &Arc<View>, left: &[f32], right: &[f32]) {
        // SAFETY: CEF POD handler has nullable callbacks; only its live size/root
        // and View are consulted by the directly invoked callback below.
        let mut handler: cef_audio_handler_t = unsafe { mem::zeroed() };
        handler.base.size = mem::size_of::<cef_audio_handler_t>();
        let object = object(handler, Arc::clone(view));
        let mut channels = [left.as_ptr(), right.as_ptr()];
        // SAFETY: local handler root and two borrowed channels of `left.len()` frames
        // remain live; null browser transfers no reference, as Ref allows.
        unsafe {
            audio_packet(
                object.cast(),
                ptr::null_mut(),
                channels.as_mut_ptr(),
                left.len() as i32,
                0,
            );
            drop(Box::from_raw(object));
        }
    }

    #[test]
    fn only_the_sounding_view_feeds_pcm() {
        use crate::CefViewId;
        let process = process_state(None);
        let silent = template(false).roots(
            &build_view(&process, &template(false), params(CefViewId::FIRST), None).unwrap(),
        );
        // SAFETY: the client root is alive while `silent` owns its reference.
        let handler = unsafe { (*silent.client).api.get_audio_handler };
        assert!(handler.is_none(), "without local audio no view has it");
        assert!(silent.try_release().is_none());
        let template = template(true);
        let first = build_view(&process, &template, params(CefViewId::FIRST), None).unwrap();
        let second = build_view(
            &process,
            &template,
            params(CefViewId::FIRST.next().unwrap()),
            None,
        )
        .unwrap();
        for view in [&first, &second] {
            let roots = template.roots(view);
            // SAFETY: the client root is alive while `roots` owns its reference.
            let handler = unsafe { (*roots.client).api.get_audio_handler };
            assert!(handler.is_some(), "{:?} has the audio handler", view.id);
            assert!(roots.try_release().is_none());
        }

        let mut pcm = crate::cef_pcm_wire::PcmSender::new();
        assert_eq!(activity_epoch(&second, &mut pcm).unwrap(), 0);
        assert_eq!(
            process.audio.generation.load(Ordering::Acquire),
            0,
            "a view that does not sound leaves the process PCM epoch alone"
        );
        assert_eq!(activity_epoch(&first, &mut pcm).unwrap(), 1);
        for view in [&first, &second] {
            view.audio_stream.store(true, Ordering::Release);
        }
        feed_packet(&second, &[0.5; 4], &[0.5; 4]);
        assert_eq!(process.audio.frames.load(Ordering::Acquire), 0);
        assert!(process.audio.mailbox.pop().unwrap().is_none());
        assert_eq!(
            process.audio.fault.load(Ordering::Acquire),
            0,
            "a packet of a view that does not sound is no fault"
        );
        feed_packet(&first, &[0.25; 4], &[0.25; 4]);
        assert_eq!(process.audio.frames.load(Ordering::Acquire), 4);
        let block = process.audio.mailbox.pop().unwrap().unwrap();
        assert_eq!((block.generation, block.samples.len()), (1, 8));
        process.audio.mailbox.recycle(block).unwrap();
        assert_eq!(process.audio.fault.load(Ordering::Acquire), 0);

        // CEF ends the stream of a browser it destroyed with an error: the closed
        // view's stream ends; an error of an open view is a fault.
        let stream_error = |view: &Arc<View>| {
            // SAFETY: CEF POD handler has nullable callbacks; only its live size/root
            // and View are consulted by the directly invoked callback below.
            let mut handler: cef_audio_handler_t = unsafe { mem::zeroed() };
            handler.base.size = mem::size_of::<cef_audio_handler_t>();
            let object = object(handler, Arc::clone(view));
            // SAFETY: local handler root; null browser and message transfer nothing.
            unsafe {
                audio_error(object.cast(), ptr::null_mut(), ptr::null());
                drop(Box::from_raw(object));
            }
        };
        first.closed.store(true, Ordering::Release);
        stream_error(&first);
        assert!(!first.audio_stream.load(Ordering::Acquire));
        assert_eq!(process.audio.fault.load(Ordering::Acquire), 0);
        stream_error(&second);
        assert_eq!(
            process.audio.fault.load(Ordering::Acquire),
            PcmFault::NativeError.code()
        );
    }

    /// The loop that moves the sound to the host got no CPU for longer than the queue
    /// holds. The page keeps its browser: the old sound is dropped, and the next epoch
    /// goes on live from its beginning.
    #[test]
    fn sound_the_loop_fell_behind_is_dropped_and_goes_on_live() {
        let process = process_state(None);
        let view = build_view(
            &process,
            &template(true),
            params(crate::CefViewId::FIRST),
            None,
        )
        .unwrap();
        let audio = &process.audio;
        let old = audio.reset_epoch().unwrap();
        view.audio_stream.store(true, Ordering::Release);
        let mut pcm = crate::cef_pcm_wire::PcmSender::new();
        feed_packet(&view, &[0.5; 1024], &[0.5; 1024]);
        // The sender holds the first block when the loop stalls for ten seconds.
        pcm.tick(&audio.mailbox, &mut FullPipe).unwrap();
        for _ in 0..480 {
            feed_packet(&view, &[0.5; 1024], &[0.5; 1024]);
        }
        assert_eq!(audio.fault.load(Ordering::Acquire), 0, "no fault");
        assert_eq!(
            audio.generation.load(Ordering::Acquire),
            old + 1,
            "one stall is one break"
        );
        assert_eq!(audio.lost.load(Ordering::Relaxed), 481 * 1024);

        let mut written = Vec::new();
        pcm.tick(&audio.mailbox, &mut written).unwrap();
        assert!(written.is_empty(), "old sound is not sent after the stall");
        feed_packet(&view, &[0.25; 480], &[0.25; 480]);
        pcm.tick(&audio.mailbox, &mut written).unwrap();
        let first = crate::cef_ipc::Header::decode(written[..64].try_into().unwrap()).unwrap();
        assert_eq!(
            (first.generation, first.sequence, first.nanos, first.height),
            (old + 1, 0, 0, 480)
        );
        assert_eq!(written[64..68], 0.25f32.to_le_bytes(), "the live block");
        assert_eq!(audio.lost.load(Ordering::Relaxed), 481 * 1024);
    }

    #[test]
    fn a_count_is_reported_when_it_grew_and_not_more_often_than_every_ten_seconds() {
        let start = Instant::now();
        let after = |seconds| start + Duration::from_secs(seconds);
        let total = AtomicU64::new(0);
        let mut report = CountReport::default();
        assert_eq!(report.due(&total, start), None, "nothing to report");
        total.store(5, Ordering::Relaxed);
        assert_eq!(report.due(&total, start), Some(5));
        total.store(9, Ordering::Relaxed);
        assert_eq!(report.due(&total, after(9)), None, "too soon");
        assert_eq!(report.due(&total, after(10)), Some(9));
        assert_eq!(report.due(&total, after(60)), None, "nothing new");
    }

    /// A pipe that never takes a byte.
    struct FullPipe;
    impl Write for FullPipe {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(ErrorKind::WouldBlock.into())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn sound_move_clears_pcm_and_starts_a_new_epoch_under_the_audio_edge() {
        let process = process_state(None);
        let second = crate::CefViewId::FIRST.next().unwrap();
        let audio = &process.audio;
        let old = audio.reset_epoch().unwrap();
        audio
            .mailbox
            .push_planar(&[0.5; 2], &[0.5; 2], Duration::ZERO, old)
            .unwrap()
            .queued();
        audio.frames.store(2, Ordering::Release);
        let mut pcm = crate::cef_pcm_wire::PcmSender::new();
        pcm.tick(&audio.mailbox, &mut FullPipe).unwrap();

        let edge = audio.edge.lock().unwrap();
        let moving = Arc::clone(&process);
        let mover = std::thread::spawn(move || {
            let epoch = moving.audio.move_to(second, &mut pcm);
            (epoch, pcm)
        });
        std::thread::sleep(Duration::from_millis(50));
        assert!(
            audio.sounds(crate::CefViewId::FIRST)
                && audio.generation.load(Ordering::Acquire) == old
                && audio.frames.load(Ordering::Acquire) == 2,
            "the move waits for the audio edge"
        );
        drop(edge);
        let (epoch, mut pcm) = mover.join().unwrap();
        let epoch = epoch.unwrap();
        assert_eq!(epoch, old + 1);
        assert!(audio.sounds(second) && !audio.sounds(crate::CefViewId::FIRST));
        assert_eq!(audio.frames.load(Ordering::Acquire), 0);
        // The block the sender held went back to the pool: the new epoch has every
        // buffer of it.
        for packet in 0..16u64 {
            audio
                .mailbox
                .push_planar(
                    &[0.25; 2],
                    &[0.25; 2],
                    crate::audio::pcm_timestamp(packet * 2),
                    epoch,
                )
                .unwrap_or_else(|fault| panic!("packet {packet}: {fault:?}"))
                .queued();
        }
        let mut written = Vec::new();
        pcm.tick(&audio.mailbox, &mut written).unwrap();
        let first = crate::cef_ipc::Header::decode(written[..64].try_into().unwrap()).unwrap();
        assert_eq!(
            (first.generation, first.sequence, first.nanos),
            (epoch, 0, 0),
            "the sender starts the new epoch from its beginning"
        );
    }

    #[test]
    fn sound_move_to_a_closing_sounding_or_unissued_view_is_a_protocol_violation() {
        use crate::{CefViewId, cef_ipc::sound_view};
        let process = process_state(None);
        let first = CefViewId::FIRST;
        let second = first.next().unwrap();
        let third = second.next().unwrap();
        let fourth = third.next().unwrap();
        let mut ids = cef_ipc::ViewIds::launched();
        ids.create(second).unwrap();
        ids.create(third).unwrap();
        ids.close(third).unwrap();
        let admit = |ids: &cef_ipc::ViewIds, view, local_audio| {
            admit_sound_move(ids, local_audio, &process.audio, &sound_view(view))
        };
        assert_eq!(admit(&ids, second, true).unwrap(), Some(second));
        assert_eq!(
            admit_sound_move(&ids, true, &process.audio, &sound_view(second)[..7]).unwrap(),
            None,
            "a partial control waits for the rest"
        );
        assert!(
            admit(&ids, first, true).is_err(),
            "the first view already sounds"
        );
        assert!(
            admit(&ids, third, true).is_err(),
            "a closing view cannot sound"
        );
        assert!(
            admit(&ids, fourth, true).is_err(),
            "an unissued view cannot sound"
        );
        assert!(
            admit(&ids, second, false).is_err(),
            "no sound without local audio"
        );
        ids.released(third).unwrap();
        assert!(
            admit(&ids, third, true).is_err(),
            "a closed view cannot sound"
        );
        process
            .audio
            .move_to(second, &mut crate::cef_pcm_wire::PcmSender::new())
            .unwrap();
        assert!(
            admit(&ids, second, true).is_err(),
            "the second view sounds now"
        );
        assert_eq!(admit(&ids, first, true).unwrap(), Some(first));
    }

    #[test]
    fn retired_roots_release_once_cef_holds_no_reference() {
        let process = process_state(None);
        let view = build_view(
            &process,
            &template(false),
            params(crate::CefViewId::FIRST),
            None,
        )
        .unwrap();
        let weak = Arc::downgrade(&view);
        let roots = template(false).roots(&view);
        drop(view);
        let life = roots.life.cast::<cef_base_ref_counted_t>();
        // SAFETY: the root is alive while `roots` owns its reference; this stands for
        // the reference CEF keeps until it destroys a closed browser.
        unsafe { add_ref::<cef_life_span_handler_t>(life) };
        let roots = roots
            .try_release()
            .expect("a root CEF still references stays");
        assert!(weak.upgrade().is_some(), "the roots keep the view alive");
        // SAFETY: drops exactly the reference added above; `roots` keeps its own.
        assert_eq!(unsafe { release::<cef_life_span_handler_t>(life) }, 0);
        assert!(roots.try_release().is_none());
        assert!(
            weak.upgrade().is_none(),
            "released roots destroy the view state exactly once"
        );
        drop(process);
    }

    /// A page already shown: every debt of it is its own.
    fn shown_state() -> Arc<View> {
        let view = state();
        {
            let mut ready = view.readiness.lock().unwrap();
            *ready = Readiness::new(1);
            show(&mut ready, Duration::ZERO, 1);
        }
        view.activation.lock().unwrap().context(None);
        assert_eq!(page_now(&view, None), Page::Shown(Owed::default()));
        view
    }
    fn show(ready: &mut Readiness, now: Duration, sequence: u64) {
        ready.main_loaded();
        ready.loading(false);
        let request = ready.request(now, sequence - 1).unwrap();
        ready.answered(request.id);
        ready.captured(request.id);
        assert!(ready.draw_queued(request.revision, sequence));
        assert!(ready.published(sequence));
    }
    /// Answers every step of the pause or return `ticket` as the browser does.
    fn finish(view: &View, ticket: super::super::activity_ipc::Ticket) {
        use super::super::activity_ipc::Proof;
        let mut activity = view.activity.lock().unwrap();
        for id in 1..50 {
            if activity.needs_command() {
                let command = activity.command(id).unwrap();
                let result = if command.contains("queryObjects") {
                    r#"{"objects":{"objectId":"a"}}"#
                } else if command.contains("awaitPromise") {
                    r#"{"result":{"value":true}}"#
                } else {
                    r#"{"result":{"objectId":"o"}}"#
                };
                activity.result(id, true, result.as_bytes()).unwrap();
            }
            activity.take_visibility();
            if activity.barrier().is_some() {
                activity.proof_observed(ticket, Proof::Matched, 11).unwrap();
            }
            if activity.done().is_some() {
                return activity.published();
            }
        }
        panic!("{}", activity.progress());
    }
    /// The second from the start of the debt in which the page is given up.
    fn given_up(view: &View, mut each_second: impl FnMut(u64)) -> Option<(u64, Debt)> {
        let mut duty = PageDuty::new(None);
        (0..200).find_map(|second| {
            each_second(second);
            let debt = duty.overdue(page_now(view, None), Duration::from_secs(second))?;
            Some((second, debt))
        })
    }

    #[test]
    fn a_pause_before_the_page_is_shown_waits_and_leaves_it_its_one_deadline() {
        let view = state();
        *view.readiness.lock().unwrap() = Readiness::new(1);
        begin_activity_quiescence(&view);
        assert!(!view.activity_gate.load(Ordering::Acquire));
        assert!(!view.activity.lock().unwrap().engaged());
        assert_eq!(page_now(&view, Some(1)), Page::Starting);
        let pause = PendingActivity {
            serial: 1,
            paused: true,
        };
        assert!(!pause.can_dispatch(false, || panic!("a page not shown was asked")));
        assert!(!pause.can_dispatch(true, || false));
        assert!(pause.can_dispatch(true, || true));
        let mut ready = view.readiness.lock().unwrap();
        ready.main_loaded();
        ready.loading(false);
        let tick = Tick {
            activity_engaged: false,
            settings_delivered: true,
            now: Duration::ZERO,
            paint_floor: 0,
        };
        assert!(
            ready.tick(tick).is_some(),
            "the page goes on to its picture"
        );
    }

    #[test]
    fn a_silent_page_is_given_up_though_its_settings_change_every_second() {
        let view = shown_state();
        *view.properties.lock().unwrap() = crate::cef_property_state::Properties::new(1);
        let mut properties = view.properties.lock().unwrap();
        properties.context(Some((1, 2, 1)));
        drop(properties);
        let given_up = given_up(&view, |second| {
            let mut properties = view.properties.lock().unwrap();
            properties
                .accept(second + 1, br#"{"level":{"value":1}}"#)
                .unwrap();
            let now = Duration::from_secs(second);
            let sent = properties.request(now, true, true).unwrap();
            assert_eq!(sent.is_some(), second == 0, "one request at a time");
        });
        assert_eq!(given_up, Some((30, Debt::Properties)));
    }

    #[test]
    fn a_silent_page_is_given_up_though_its_size_changes_every_second() {
        let view = shown_state();
        let given_up = given_up(&view, |second| {
            let now = Duration::from_secs(second);
            let mut ready = view.readiness.lock().unwrap();
            ready.resize(second + 2, now, false);
            ready.request(now, 1).expect("another capture is asked for");
        });
        assert_eq!(given_up, Some((30, Debt::Picture)));
    }

    #[test]
    fn a_slow_page_that_goes_on_answering_is_not_given_up() {
        let view = shown_state();
        *view.properties.lock().unwrap() = crate::cef_property_state::Properties::new(1);
        view.properties.lock().unwrap().context(Some((1, 2, 1)));
        // Each value takes the page 20 s, and the next one waits for it.
        let mut sent = None;
        let answering = given_up(&view, |second| {
            let mut properties = view.properties.lock().unwrap();
            properties
                .accept(second + 1, br#"{"level":{"value":1}}"#)
                .unwrap();
            let now = Duration::from_secs(second);
            if second % 20 == 19
                && let Some(ticket) = sent.take()
            {
                let outcome = crate::cef_general::Outcome::Applied;
                assert!(properties.acknowledge(ticket, outcome, now).unwrap());
            }
            if let Some(delivery) = properties.request(now, true, true).unwrap() {
                sent = Some(delivery.ticket);
            }
        });
        assert_eq!(answering, None);

        // Each size is replaced before its picture is there, and the picture comes after
        // one more size, or after several.
        for behind in 1..5 {
            let view = shown_state();
            let mut asked = std::collections::VecDeque::new();
            let drawing = given_up(&view, |second| {
                let now = Duration::from_secs(second);
                let mut ready = view.readiness.lock().unwrap();
                ready.resize(second + 2, now, false);
                asked.push_back(ready.request(now, 1).unwrap().id);
                if asked.len() > behind {
                    ready.answered(asked.pop_front().unwrap());
                }
            });
            assert_eq!(drawing, None, "{behind} sizes behind");
        }

        // The picture comes in time, and the next size before a Draw.
        let view = shown_state();
        let drawing = given_up(&view, |second| {
            let now = Duration::from_secs(second);
            let mut ready = view.readiness.lock().unwrap();
            ready.resize(second + 2, now, false);
            let id = ready.request(now, 1).unwrap().id;
            ready.answered(id);
            ready.captured(id);
            assert!(ready.waiting_for_draw());
        });
        assert_eq!(drawing, None);
    }

    #[test]
    fn a_new_size_in_a_pause_is_owed_from_the_return() {
        let view = shown_state();
        let ticket = |serial, paused| super::super::activity_ipc::Ticket {
            context: 1,
            process: 2,
            document: 1,
            serial,
            paused,
        };
        view.activity
            .lock()
            .unwrap()
            .request(ticket(1, true))
            .unwrap();
        view.readiness
            .lock()
            .unwrap()
            .resize(2, Duration::ZERO, true);
        let change = Page::Shown(Owed {
            change: Some(1),
            ..Owed::default()
        });
        assert_eq!(page_now(&view, Some(1)), change, "only the pause itself");
        finish(&view, ticket(1, true));
        assert_eq!(page_now(&view, None), Page::Paused);
        view.activity
            .lock()
            .unwrap()
            .request(ticket(2, false))
            .unwrap();
        finish(&view, ticket(2, false));
        let picture = Page::Shown(Owed {
            picture: Some(1),
            ..Owed::default()
        });
        assert_eq!(page_now(&view, None), picture);
    }

    #[test]
    fn pause_blocks_new_general_dispatch_but_preserves_inflight_ack_deadline() {
        use crate::cef_general::Outcome;
        let view = state();
        view.general.lock().unwrap().context(Some((1, 2, 1)));
        begin_activity_quiescence(&view);
        assert!(
            general_request(&view, true, Duration::ZERO)
                .unwrap()
                .is_none()
        );
        view.activity_gate.store(true, Ordering::Release);
        let first = general_request(&view, true, Duration::ZERO)
            .unwrap()
            .unwrap();
        begin_activity_quiescence(&view);
        assert!(!view.general.lock().unwrap().quiescent());
        assert!(
            general_request(&view, true, Duration::from_secs(1))
                .unwrap()
                .is_none()
        );
        assert!(
            view.general
                .lock()
                .unwrap()
                .acknowledge(first, Outcome::NoListener, Duration::from_secs(1))
                .unwrap()
        );
        assert!(view.general.lock().unwrap().quiescent());
        assert!(
            general_request(&view, true, Duration::from_secs(2))
                .unwrap()
                .is_none(),
            "no frozen NoListener retry"
        );
        view.activity_gate.store(true, Ordering::Release);
        let retry = general_request(&view, true, Duration::from_secs(2))
            .unwrap()
            .unwrap();
        assert!(retry.attempt > first.attempt);
        begin_activity_quiescence(&view);
        assert_eq!(
            view.general.lock().unwrap().owes(),
            Some(1),
            "a closed gate waives no answer"
        );
    }

    #[test]
    fn pause_keeps_admitted_activation_until_actual_publication_settles() {
        let view = state();
        let request = {
            let mut capture = view.activation.lock().unwrap();
            capture.context(Some((1, 2, 1)));
            capture.outcome(
                crate::cef_general::Ticket {
                    context: 1,
                    process: 2,
                    document: 1,
                    fps: 30,
                    attempt: 1,
                },
                crate::cef_general::Outcome::NoListener,
            );
            let request = capture
                .begin(
                    3,
                    super::super::activation::View {
                        generation: 1,
                        document: 1,
                        properties: 1,
                    },
                    4,
                )
                .unwrap();
            capture.captured(request.id);
            assert!(capture.queued(request, 6));
            request
        };
        view.pool.lock().unwrap().pending = Some(Paint {
            header: Header {
                kind: crate::cef_ipc::Kind::Frame,
                generation: 1,
                sequence: 6,
                nanos: 77,
                width: 1,
                height: 1,
                payload: 4,
            },
            pixels: Pixels::Cpu(vec![1, 2, 3, 255]),
            force_cutoff: 1,
            document: 1,
            properties: 1,
            ready_barrier: false,
            activation: request.kind,
        });
        begin_activity_quiescence(&view);
        assert!(!view.activity_gate.load(Ordering::Acquire));
        assert!(
            !view.activation.lock().unwrap().quiescent(),
            "pause request is not publication proof"
        );
        let (paint, _) = view.pool.lock().unwrap().take_publication().unwrap();
        assert_eq!((paint.header.sequence, paint.activation), (6, request.kind));
        assert!(
            !view.activation.lock().unwrap().quiescent(),
            "taking is not publication proof"
        );
        activation_published(&view, 5).unwrap();
        assert!(
            !view.activation.lock().unwrap().quiescent(),
            "wrong sequence cannot settle"
        );
        activation_published(&view, 6).unwrap();
        assert!(view.activation.lock().unwrap().quiescent());
    }

    #[test]
    fn qualifying_publication_reissues_held_pixels_as_new_ordinary_full_ordinal() {
        let view = state();
        view.sequence.store(8, Ordering::Relaxed);
        let ticket = crate::cef_general::Ticket {
            context: 1,
            process: 2,
            document: 1,
            fps: 30,
            attempt: 1,
        };
        {
            let mut c = view.activation.lock().unwrap();
            c.context(Some((1, 2, 1)));
            c.outcome(ticket, crate::cef_general::Outcome::Applied);
            let r = c
                .begin(
                    1,
                    super::super::activation::View {
                        generation: 1,
                        document: 1,
                        properties: 0,
                    },
                    4,
                )
                .unwrap();
            c.captured(r.id);
            assert!(c.queued(r, 6));
        }
        let paint = Paint {
            header: Header {
                kind: crate::cef_ipc::Kind::Frame,
                generation: 1,
                sequence: 4,
                nanos: 77,
                width: 1,
                height: 1,
                payload: 4,
            },
            pixels: Pixels::Cpu(vec![1, 2, 3, 255]),
            force_cutoff: 1,
            document: 1,
            properties: 0,
            ready_barrier: false,
            activation: 0,
        };
        view.pool.lock().unwrap().held = Some(paint);
        activation_published(&view, 6).unwrap();
        let pool = view.pool.lock().unwrap();
        let ordinary = pool.pending.as_ref().unwrap();
        assert_eq!(ordinary.header.sequence, 9);
        assert_eq!(ordinary.header.nanos, 77);
        assert!(
            matches!(&ordinary.pixels, Pixels::Cpu(bytes) if bytes.as_slice() == [1, 2, 3, 255])
        );
        assert_eq!(ordinary.activation, 0);
        assert_eq!(pool.damage, crate::cef_damage::Damage::Full);
    }

    /// CEF's first report of a view's renderer ending is kept; later reports and
    /// reports during a stop are not.
    #[test]
    fn renderer_termination_is_kept_once_outside_a_stop() {
        for (status, termination) in [
            (
                cef_termination_status_t_TS_ABNORMAL_TERMINATION,
                cef_ipc::RendererTermination::Abnormal,
            ),
            (
                cef_termination_status_t_TS_PROCESS_WAS_KILLED,
                cef_ipc::RendererTermination::Killed,
            ),
            (
                cef_termination_status_t_TS_PROCESS_CRASHED,
                cef_ipc::RendererTermination::Crashed,
            ),
            (
                cef_termination_status_t_TS_PROCESS_OOM,
                cef_ipc::RendererTermination::OutOfMemory,
            ),
            (
                cef_termination_status_t_TS_LAUNCH_FAILED,
                cef_ipc::RendererTermination::LaunchFailed,
            ),
            (
                cef_termination_status_t_TS_INTEGRITY_FAILURE,
                cef_ipc::RendererTermination::IntegrityFailure,
            ),
        ] {
            assert_eq!(
                cef_ipc::RendererTermination::from_cef(status),
                Some(termination)
            );
        }
        assert_eq!(
            cef_ipc::RendererTermination::from_cef(cef_termination_status_t_TS_NUM_VALUES),
            None
        );

        let terminate = |view: &Arc<View>, status| {
            // SAFETY: an all-null request handler table is valid; only its base is set.
            let mut table: cef_request_handler_t = unsafe { mem::zeroed() };
            table.base = base::<cef_request_handler_t>();
            let handler = object(table, Arc::clone(view));
            // SAFETY: the handler root is live; a null browser transfers nothing and
            // the error string is not read.
            unsafe {
                render_process_terminated(handler.cast(), ptr::null_mut(), status, 0, ptr::null());
            }
            // SAFETY: the one root reference created above; never used again.
            let destroyed = unsafe { release::<cef_request_handler_t>(handler.cast()) };
            assert_eq!(destroyed, 1);
        };
        let view = state();
        terminate(&view, cef_termination_status_t_TS_PROCESS_WAS_KILLED);
        terminate(&view, cef_termination_status_t_TS_PROCESS_CRASHED);
        assert_eq!(
            view.renderer_terminated.get(),
            Some(&Some(cef_ipc::RendererTermination::Killed)),
            "the first report stands"
        );
        let stopping = state();
        stopping.process.stopping.store(true, Ordering::Release);
        terminate(&stopping, cef_termination_status_t_TS_PROCESS_CRASHED);
        assert_eq!(
            stopping.renderer_terminated.get(),
            None,
            "a stop ends renderers"
        );
    }
}
