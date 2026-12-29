//! Variant B output: one surface lifetime of a Shared participant, presented
//! inline by the participant's Platform thread.
//!
//! Acquire outside the source lock, then produce and compose under the lock
//! and submit. Release the source lock before native present and the ACK.
//! The final policy check admits the commit before later policy updates, and
//! releases the policy lock before native present, which can block in FIFO.
//! The same platform thread fences the visual, withdraws it, and shuts down
//! the presenter only after present returns. Shutdown detaches the surface
//! from its slot. The participant (the thread, `group.rs`) may attach a new one.
//!
//! [`Member`] holds the member-side state and the managed protocol (visual
//! binding, first present, withdrawal fence, ACK) without any GPU object, so
//! it is tested on its own.
use super::{
    invalid,
    logic::{Budget, Receipt, validate_size},
    measurement,
    single::{FrozenFrame, OutputControl},
    source::{Composed, FrameTime, FrameTiming, SharedSource, SourceCore},
};
use crate::manager::{
    CommitPolicy, CommitPolicyState,
    group_control::{FrameContext, LaneSample, PresentStep},
};
use crate::manager_runtime::group_runtime::PresentConfirmation;
use crate::output_sink::{Acquisition, SurfaceState};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    task::{Wake, Waker},
    time::{Duration, Instant},
};
use wlr_platform::{PresentOutcome, Presenter, StopToken, SurfaceSize};
use wlr_render::{Gpu, RenderError};

pub(super) type GroupControl = crate::manager_runtime::group_runtime::Control;

/// Keeps the simulated output's last submitted image available for readback after shutdown.
#[cfg(all(test, feature = "bench"))]
pub(super) type LastPresented = Arc<Mutex<Option<(Arc<Gpu>, wgpu::Texture)>>>;

static NEXT_LIFETIME: AtomicU64 = AtomicU64::new(1);

/// Wayland supplies deadlines even on routine wakes, before its render window.
const MAX_HELD_COMMIT_LEAD: Duration = Duration::from_millis(100);

/// Allocates a process-unique surface lifetime; a reconnected surface of the
/// same output gets a new one, so its receipts never alias the old surface.
pub(super) fn allocate_lifetime() -> Result<u64, RenderError> {
    NEXT_LIFETIME
        .try_update(Ordering::AcqRel, Ordering::Acquire, |value| {
            value.checked_add(1)
        })
        .map_err(|_| invalid("shared surface lifetime overflow"))
}

/// Member-side state of one output and its managed protocol; no GPU objects.
pub(super) struct Member {
    pub(super) index: usize,
    pub(super) lifetime: u64,
    /// Surface generation; 0 once fenced or retired.
    pub(super) generation: u64,
    control: Option<OutputControl>,
    management: Option<crate::manager::WorkerControl>,
    pub(super) output_stop: StopToken,
    pub(super) measurement: Option<measurement::Output>,
    // Mirrors of source facts, refreshed under the source lock.
    pub(super) ready: bool,
    pub(super) continuous: bool,
    pub(super) demand: u64,
    /// The source generation (a Video's media generation, a managed Web
    /// page's publication generation; `None` for a Scene): an independent
    /// worker prepares again when it changes.
    pub(super) source_generation: Option<u64>,
    /// This output's observed presentation interval (service backstop).
    pub(super) interval: Duration,
    /// (generation, demand) of the last current ACK.
    submitted: Option<(u64, u64)>,
    repaint: bool,
    /// The manager requested a desktop pause of this member.
    pub(super) desktop_paused: bool,
    fenced: bool,
    retired: bool,
    /// Frame context whose first present was already projected to the manager.
    reported: Option<FrameContext>,
    /// Surface-local pointer input of an independent output, cancelled by
    /// this token; `None` passes input through (every group member).
    pointer: Option<StopToken>,
    /// Why this target cannot deliver surface-local input (X11), reported to
    /// the manager once when the output asked for it.
    pointer_unavailable: Option<&'static str>,
    pointer_reported: bool,
}

impl Member {
    /// One surface lifetime of participant `index`; `output_stop` ends the
    /// participant's Platform loop.
    pub(super) fn new(
        index: usize,
        control: Option<OutputControl>,
        management: Option<crate::manager::WorkerControl>,
        measurement: Option<measurement::Output>,
        output_stop: StopToken,
    ) -> Result<Self, RenderError> {
        let lifetime = allocate_lifetime()?;
        if let Some(measurement) = &measurement {
            measurement.generation(lifetime, 1);
        }
        // An independent worker's surface starts a configure sequence.
        if let Some(control) = &control {
            control
                .geometry_changed(None)
                .map_err(|error| invalid(&format!("member configure: {error:#}")))?;
        }
        Ok(Self {
            index,
            lifetime,
            generation: 1,
            control,
            management,
            output_stop,
            measurement,
            ready: false,
            continuous: false,
            demand: 0,
            source_generation: None,
            interval: Duration::ZERO,
            submitted: None,
            repaint: true,
            desktop_paused: false,
            fenced: false,
            retired: false,
            reported: None,
            pointer: None,
            pointer_unavailable: None,
            pointer_reported: false,
        })
    }

    /// Surface-local pointer input (`Some`: cancelled by that token) on a
    /// target that cannot deliver it for `unavailable` reason, if any.
    pub(super) fn with_pointer(
        mut self,
        pointer: Option<StopToken>,
        unavailable: Option<&'static str>,
    ) -> Self {
        self.pointer = pointer;
        self.pointer_unavailable = unavailable;
        self
    }

    /// The pointer event this member passes to its source: none when input
    /// passes through or the surface is fenced, `Some(None)` once the input
    /// was cancelled (the held sample is dropped).
    pub(super) fn pointer_event(
        &self,
        event: wlr_platform::SurfaceInputEvent,
    ) -> Option<Option<wlr_platform::SurfaceInputEvent>> {
        let stop = self.pointer.as_ref().filter(|_| !self.fenced)?;
        Some((!stop.is_stopped()).then_some(event))
    }

    /// The output this member shows on, for a source with several; `None`: it
    /// is the only surface of its process.
    fn output(&self) -> Option<String> {
        match self.control.as_ref()? {
            OutputControl::Group { control, index } => Some(control.member_output(*index)),
            OutputControl::Single(_) => None,
        }
    }

    pub(super) fn identity(&self) -> (u64, u64) {
        (self.lifetime, self.generation)
    }

    fn count(&self, field: fn(&mut measurement::Counters) -> &mut u64) {
        if let Some(measurement) = &self.measurement {
            measurement.count(field);
        }
    }

    /// Reads this member's requested desktop pause; returns whether it changed.
    pub(super) fn observe_policy(&mut self) -> bool {
        let paused = self
            .control
            .as_ref()
            .is_some_and(OutputControl::desktop_paused);
        let was_paused = std::mem::replace(&mut self.desktop_paused, paused);
        if was_paused && !paused {
            self.request_repaint();
        }
        was_paused != paused
    }

    /// This member's own `reduce` cap; the source follows the fastest member.
    pub(super) fn desktop_cap(&self) -> Option<u32> {
        self.control.as_ref().and_then(OutputControl::desktop_cap)
    }

    pub(super) fn bootstrap_candidate(&self) -> bool {
        !self.retired
            && !self.output_stop.is_stopped()
            && self.generation != 0
            && !self.desktop_paused
    }

    /// Presents now; only such members count for the production rule.
    pub(super) fn active(&self) -> bool {
        self.ready && self.bootstrap_candidate()
    }

    pub(super) fn frame_pending(&self) -> bool {
        !self.desktop_paused
            && self.ready
            && (self.continuous || self.submitted != Some((self.generation, self.demand)))
    }

    pub(super) fn presentation_allowed(&self) -> bool {
        self.ready
            && !self.fenced
            && !self.retired
            && !self.desktop_paused
            && self
                .control
                .as_ref()
                .is_none_or(OutputControl::presentation_allowed)
    }

    fn request_repaint(&mut self) {
        // Keep the frame pending until its receipt, even after the platform
        // takes the one-shot request for submission permission.
        self.submitted = None;
        self.repaint = true;
    }

    pub(super) fn take_repaint(&mut self) -> bool {
        if self.fenced {
            return false;
        }
        if self
            .control
            .as_ref()
            .is_some_and(OutputControl::take_submission_request)
        {
            self.request_repaint();
        }
        std::mem::take(&mut self.repaint)
    }

    pub(super) fn check_frame(&self) -> Result<(), RenderError> {
        if self.fenced {
            return Err(invalid("presentation after permanent visual fence"));
        }
        if self.retired {
            return Err(invalid("presentation after output retirement"));
        }
        Ok(())
    }

    pub(super) fn visual_state(
        &mut self,
        binding: wlr_platform::VisualBinding,
    ) -> Result<(), RenderError> {
        if let Some(source) = &self.management
            && !self.pointer_reported
            && self.pointer.is_some()
            && let Some(reason) = self.pointer_unavailable
        {
            self.pointer_reported = true;
            if let Err(error) = source.pointer_unavailable(reason) {
                // Status only: presentation does not depend on the report.
                eprintln!("pointer degradation not reported: {error:#}");
            }
        }
        if let Some(control) = &self.control {
            control
                .visual(binding)
                .map_err(|error| invalid(&format!("member visual: {error:#}")))?;
        }
        if let Some(measurement) = &self.measurement {
            measurement.visual(binding);
        }
        Ok(())
    }

    /// Passes the spacing the platform applies to this output to the manager
    /// status; the group control sends it only when it changed.
    pub(super) fn frame_interval_changed(&self, interval: Duration) {
        if let Some(control) = &self.control
            && let Err(error) = control.frame_interval(interval)
        {
            // Status only: presentation does not depend on the report.
            eprintln!("member applied frame interval not reported: {error:#}");
        }
    }

    /// Passes the frame rate measured on this output to the manager status:
    /// the output's own, not the process's.
    pub(super) fn frame_stats_changed(&self, stats: wlr_platform::FrameStats) {
        if let Some(control) = &self.control
            && let Err(error) = control.frame_stats(stats)
        {
            // Status only: presentation does not depend on the report.
            eprintln!("member measured frame rate not reported: {error:#}");
        }
    }

    /// Passes a step towards the first confirmed frame to the manager, which names
    /// the missing one when it gives up.
    pub(super) fn reached(&self, step: PresentStep) {
        if let Some(control) = &self.control
            && let Err(error) = control.reached(step)
        {
            // Status only: presentation does not depend on the report.
            eprintln!("member step not reported: {error:#}");
        }
    }

    /// Passes the desktop profile of this output's background to the manager
    /// status.
    pub(super) fn desktop_stacking_changed(&self, stacking: wlr_platform::DesktopStacking) {
        if let Some(control) = &self.control
            && let Err(error) = control.desktop_stacking(stacking)
        {
            // Status only: presentation does not depend on the report.
            eprintln!("desktop stacking not reported: {error:#}");
        }
    }

    pub(super) fn take_withdrawal(&mut self) -> Option<wlr_platform::VisualWithdrawalRequest> {
        self.control
            .as_ref()
            .and_then(OutputControl::take_withdrawal)
    }

    /// No frame of this output exists outside its own `present` call, so the
    /// fence holds as soon as it is recorded.
    pub(super) fn fence(
        &mut self,
        request: wlr_platform::VisualWithdrawalRequest,
    ) -> Result<wlr_platform::VisualFence, RenderError> {
        let Some(control) = &self.control else {
            return Ok(wlr_platform::VisualFence::Unsupported);
        };
        if self.retired || self.fenced {
            return Err(invalid("member lifetime already fenced/retired"));
        }
        self.fenced = true;
        self.ready = false;
        self.generation = 0;
        control
            .fenced(request)
            .map_err(|error| invalid(&format!("member fence: {error:#}")))
    }

    pub(super) fn withdrawn(
        &mut self,
        receipt: wlr_platform::VisualWithdrawalReceipt,
    ) -> Result<(), RenderError> {
        let Some(control) = &self.control else {
            return Err(invalid("unmanaged member withdrawal"));
        };
        control
            .withdrawn(receipt)
            .map_err(|error| invalid(&format!("member actual withdrawal: {error:#}")))?;
        // A Shared member ends its loop after the withdrawal receipt. An
        // independent worker stays fenced until the manager stops it.
        if matches!(control, OutputControl::Group { .. }) {
            self.output_stop.stop();
        }
        Ok(())
    }

    /// New surface generation; the next frame repaints without a callback.
    pub(super) fn resized(&mut self) -> Result<(), RenderError> {
        if self.retired || self.fenced {
            return Err(invalid(
                "resize outside an admitted shared surface lifetime",
            ));
        }
        self.generation = self
            .generation
            .checked_add(1)
            .ok_or_else(|| invalid("surface generation overflow"))?;
        self.repaint = true;
        if let Some(measurement) = &self.measurement {
            measurement.generation(self.lifetime, self.generation);
            measurement.count(|counts| &mut counts.generation_changes);
            measurement.invalidate(wlr_platform::measurement::Fault::IdentityChanged);
        }
        Ok(())
    }

    /// An actual size change of the surface (`size`), after [`Self::resized`].
    pub(super) fn geometry_changed(
        &mut self,
        size: wlr_platform::SurfaceSize,
    ) -> Result<(), RenderError> {
        self.control
            .as_ref()
            .map_or(Ok(()), |control| control.geometry_changed(Some(size)))
            .map_err(|error| invalid(&format!("member configure: {error:#}")))
    }

    /// After the source was looked at in `update`: an independent worker
    /// starts a new configure sequence for a changed source and sends its
    /// prepared receipt for the surface of `size` once the source is ready.
    /// Skips preparation while fenced or paused.
    pub(super) fn prepare(&mut self, size: [u32; 2]) -> Result<(), RenderError> {
        let Some(control) = &self.control else {
            return Ok(());
        };
        if self.fenced || self.retired || self.desktop_paused {
            return Ok(());
        }
        control
            .observe_source(self.source_generation)
            .map_err(|error| invalid(&format!("member configure: {error:#}")))?;
        if !self.ready || !control.needs_preparation() {
            return Ok(());
        }
        // The receipt carries the RGBA size of the surface's prepared frame.
        let rgba_bytes = (size[0] as usize)
            .checked_mul(size[1] as usize)
            .and_then(|pixels| pixels.checked_mul(4))
            .ok_or_else(|| invalid("prepared capture size overflow"))?;
        control
            .prepared(size, rgba_bytes)
            .map_err(|error| invalid(&format!("member prepared: {error:#}")))
    }

    pub(super) fn retire(&mut self) {
        self.retired = true;
        self.ready = false;
        self.generation = 0;
        if let Some(measurement) = &self.measurement {
            measurement.retire();
        }
    }

    /// Freezes the managed frame context before native present: `None` when
    /// the manager does not allow this member to send a frame now,
    /// `Some(None)` for an unmanaged output.
    pub(super) fn freeze(&self, lane: LaneSample) -> Option<Option<FrozenFrame>> {
        let Some(control) = &self.control else {
            return Some(None);
        };
        control.freeze(lane).ok().map(Some)
    }

    /// Reports this thread's actual native present of the `frozen` frame to
    /// the manager, first of the two steps after a present. Returns whether
    /// the manager accepted it as the first present of the current
    /// submission identity; an unmanaged or group present is accepted (the
    /// group manager decides on its own).
    pub(super) fn report_present(
        &mut self,
        frozen: Option<FrozenFrame>,
    ) -> Result<bool, RenderError> {
        if self.control.is_some() && frozen.is_none() {
            return Err(invalid(
                "managed native present without a frozen submission",
            ));
        }
        let (Some(control), Some(frozen)) = (&self.control, frozen) else {
            return Ok(true);
        };
        // П5: the projection (snapshot, clone, classify) runs only for the
        // first present of a frame context; the manager deduplicates the rest.
        // An independent worker reports every present: its control decides
        // whether it is the first of the submission identity.
        let context = match frozen {
            FrozenFrame::Group(sent) => {
                control
                    .record_submission(sent)
                    .map_err(|error| invalid(&format!("member submission: {error:#}")))?;
                Some(sent.context)
            }
            FrozenFrame::Single(_) => None,
        };
        if context.is_some() && self.reported == context {
            return Ok(true);
        }
        let accepted = control
            .first_present(frozen, self.management.as_ref())
            .map_err(|error| invalid(&format!("member native receipt: {error:#}")))?;
        self.reported = context;
        Ok(accepted)
    }

    /// The second step after a present of `lane`, once the source saw it:
    /// `current` says whether the source accepted it as the latest receipt;
    /// the present is a fact either way.
    pub(super) fn acknowledge_present(
        &mut self,
        lane: LaneSample,
        current: bool,
    ) -> Result<(), RenderError> {
        if current {
            self.submitted = Some((lane.generation, lane.demand));
        } else {
            self.count(|counts| &mut counts.stale_acks);
        }
        self.confirm()?;
        Ok(())
    }

    /// Acknowledges a confirmed present or schedules a frame for the confirmed
    /// context. Runs on every update; group control checks the exact identity.
    pub(super) fn confirm(&mut self) -> Result<bool, RenderError> {
        let Some(control) = &self.control else {
            return Ok(false);
        };
        if !self.ready || !self.bootstrap_candidate() || self.fenced {
            return Ok(false);
        }
        let result = control
            .confirm_presented(
                (self.lifetime, self.generation, self.demand),
                |confirmation| {
                    if let Some(source) = &self.management {
                        source.shared_presented(confirmation);
                    }
                },
            )
            .map_err(|error| invalid(&format!("confirming current sent frame: {error:#}")))?;
        if result == PresentConfirmation::Repaint {
            self.request_repaint();
        }
        Ok(result == PresentConfirmation::Acknowledged)
    }
}

fn commit_allowed(
    policy: &CommitPolicyState,
    commit: Option<HeldCommit>,
    external_stop: &StopToken,
    output_stop: &StopToken,
) -> bool {
    policy.allows_commit()
        // A tighter cap needs a new deadline measured from the last commit.
        && !commit.is_some_and(|commit| {
            policy
                .cap
                .is_some_and(|cap| commit.desktop_cap.is_none_or(|old| cap < old))
        })
        && !external_stop.is_stopped()
        && !output_stop.is_stopped()
}

fn commit_frame(
    policy: &CommitPolicy,
    commit: Option<HeldCommit>,
    external_stop: &StopToken,
    output_stop: &StopToken,
    present: impl FnOnce(),
) -> PresentOutcome {
    // A policy update after this check is ordered after the commit; the lock is
    // released before the native call, which can block in FIFO.
    if !commit_allowed(&policy.lock(), commit, external_stop, output_stop) {
        return PresentOutcome::Skipped;
    }
    present();
    PresentOutcome::Presented
}

/// Copies member facts into its slot and source facts into the member.
fn exchange(core: &mut SourceCore, member: &mut Member) {
    member.ready = core.ready(member.index) && !member.fenced && !member.retired;
    member.continuous = core.continuous();
    member.demand = core.demand(member.index);
    member.source_generation = core.source_generation(member.index);
    member.interval = core.interval(member.index);
    let active = member.active() && member.presentation_allowed();
    let candidate = member.bootstrap_candidate();
    let slot = core.slot(member.index);
    slot.attached = !member.retired;
    slot.bootstrap_candidate = candidate;
    if slot.active && !active {
        slot.cadence.interrupt();
    }
    slot.active = active;
    core.refresh_owner();
}

/// Detaches this surface from its slot: on `shutdown` (surface lost, closed
/// or the participant ending), or from `Drop` when a panic outside the source
/// lock unwinds through this output. During unwinding a poisoned source is
/// left alone: the group falls anyway (решение `shared/poisoned-lock-panics`) and a second panic
/// would abort. The participant keeps its slot; only leaving it retires.
fn detach(member: &mut Member, source: &SharedSource) -> Result<(), RenderError> {
    if let Some(control) = &member.control {
        control.retiring();
    }
    member.retire();
    let synced = (|| -> Result<bool, RenderError> {
        let mut core = if std::thread::panicking() {
            match source.lock_unless_poisoned() {
                Some(core) => core,
                None => return Ok(false),
            }
        } else {
            source.lock()
        };
        exchange(&mut core, member);
        core.sync_pause(Instant::now())?;
        Ok(true)
    })();
    if let Ok(true) = synced {
        source.signals().leave(member.index);
    }
    let unbound = match (&synced, &member.control) {
        // A poisoned source during unwinding: the group falls anyway.
        (Ok(false), _) | (_, None) => Ok(()),
        (synced, Some(control)) => control.unbound(synced.is_ok()),
    };
    synced?;
    unbound.map_err(|error| invalid(&format!("member lifetime retirement: {error:#}")))
}

/// The platform applied a new spacing to `member`'s output: report it to the
/// manager status and pace the source service to it, as Independent does.
pub(super) fn frame_interval_changed(source: &SharedSource, member: &Member, interval: Duration) {
    member.frame_interval_changed(interval);
    source.lock().set_member_interval(member.index, interval);
}

/// Only the owner bounds its wait by the source interval. Other outputs use
/// the backup deadline returned by `source_service_deadline`. A source without
/// a deadline (paused, nothing left to finish) bounds no wait: only an event
/// wakes the loop.
fn service_wait_interval(
    index: usize,
    owner: usize,
    deadline: Option<Instant>,
    interval: Duration,
) -> Option<Duration> {
    (index == owner && deadline.is_some()).then_some(interval)
}

/// The service owner (fastest active output) wakes for the routine
/// `deadline`; the others one own frame (`own_interval`) later, as a backstop
/// if the owner is blocked. Any participant that finds the deadline passed
/// services it. `None` while the source sleeps.
pub(super) fn member_service_deadline(
    index: usize,
    owner: usize,
    deadline: Option<Instant>,
    own_interval: Duration,
) -> Option<Instant> {
    let deadline = deadline?;
    Some(if index == owner {
        deadline
    } else {
        deadline + own_interval
    })
}

#[derive(Clone, Copy)]
struct HeldCommit {
    at: Instant,
    desktop_cap: Option<u32>,
}

/// Stop interrupts both the platform dispatch and the held frame.
struct StopWake {
    platform: Waker,
    token: StopToken,
    policy: Arc<CommitPolicy>,
}

impl Wake for StopWake {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        // StopToken also wakes when registering a new owner.
        if self.token.is_stopped() {
            self.policy.update(|state| state.stopped = true);
        }
        self.platform.wake_by_ref();
    }
}

/// One surface lifetime of a variant-B Shared participant.
pub(super) struct SharedOutputPresenter {
    member: Member,
    source: Arc<SharedSource>,
    sink: crate::output_sink::OutputSink,
    gpu: Arc<Gpu>,
    images: Option<Arc<crate::image_cache::ImageCache>>,
    config: wgpu::SurfaceConfiguration,
    surface_state: SurfaceState,
    budget: Arc<Mutex<Budget>>,
    external_stop: StopToken,
    wake_source: Option<wlr_platform::PresentationWakeSource>,
    _member_registration: Option<crate::manager_runtime::group_runtime::WakeRegistration>,
    single_registration: Option<Arc<Waker>>,
    _stop_registration: wlr_platform::StopWakeRegistration,
    detached: bool,
    /// The measured-run hooks of an independent output (step 3e).
    probe: Option<measurement::Probe>,
    /// Deadline and policy cap in effect when it was supplied.
    held_commit: Option<HeldCommit>,
    commit_policy: Arc<CommitPolicy>,
    /// The cap last reported to the platform, which paced the next deadline
    /// with it. A held frame compares against this value, not a later read.
    reported_cap: std::cell::Cell<Option<u32>>,
    /// Routine service from this platform iteration, if it ran in update.
    update_service: Option<FrameTime>,
    /// When composition completed for the last `Presented` frame with a commit deadline.
    held_ready: Option<Instant>,
    /// When the last `Presented` frame's native present returned.
    native_completion: Option<Instant>,
    #[cfg(all(test, feature = "bench"))]
    last_presented: Option<LastPresented>,
    /// Delivers a device-loss callback at the offscreen present boundary in tests.
    #[cfg(all(test, feature = "bench"))]
    pub(super) after_sink_present: Option<fn(&Gpu)>,
    /// Lets a policy publisher run before the held frame's eligibility check.
    #[cfg(all(test, feature = "bench"))]
    pub(super) before_hold_check: Option<Box<dyn FnOnce() + Send>>,
    /// Tells the test's policy thread when the wait is about to begin.
    #[cfg(all(test, feature = "bench"))]
    pub(super) hold_wait_started: Option<std::sync::mpsc::SyncSender<()>>,
    /// Counts returns from the hold wait primitive.
    #[cfg(all(test, feature = "bench"))]
    pub(super) hold_wakeups: usize,
}

pub(super) struct Join {
    pub(super) member: Member,
    /// Size of the surface this lifetime starts with.
    pub(super) surface: SurfaceSize,
    pub(super) source: Arc<SharedSource>,
    pub(super) sink: crate::output_sink::OutputSink,
    pub(super) gpu: Arc<Gpu>,
    pub(super) config: wgpu::SurfaceConfiguration,
    pub(super) budget: Arc<Mutex<Budget>>,
    pub(super) external_stop: StopToken,
    /// The measured run of an independent output answers its endpoint and
    /// submission questions on this clock (step 3e); `None` otherwise.
    pub(super) probe_clock: Option<crate::measurement::Clock>,
    /// The cache of the images decoded for the source.
    pub(super) images: Option<Arc<crate::image_cache::ImageCache>>,
    #[cfg(all(test, feature = "bench"))]
    pub(super) last_presented: Option<LastPresented>,
}

impl SharedOutputPresenter {
    pub(super) fn attach(join: Join) -> Result<Self, RenderError> {
        let Join {
            member,
            surface,
            source,
            sink,
            gpu,
            config,
            budget,
            external_stop,
            probe_clock,
            images,
            #[cfg(all(test, feature = "bench"))]
            last_presented,
        } = join;
        let (output_waker, wake_source) = wlr_platform::presentation_wake()
            .map_err(|error| invalid(&format!("output notification: {error}")))?;
        // Routine source notifications only need to wake the platform loop.
        source.signals().join(member.index, output_waker.clone());
        let commit_policy = member.control.as_ref().map_or_else(
            || {
                let policy = Arc::new(CommitPolicy::default());
                policy.update(|state| state.allowed = true);
                policy
            },
            OutputControl::commit_policy,
        );
        // The registration breaks the token's ownership of this waker on drop.
        let stop_registration =
            member
                .output_stop
                .register_waker(Waker::from(Arc::new(StopWake {
                    platform: output_waker.clone(),
                    token: member.output_stop.clone(),
                    policy: Arc::clone(&commit_policy),
                })));
        let member_registration = member
            .control
            .as_ref()
            .map(|control| control.register_waker(output_waker.clone()))
            .transpose()
            .map(Option::flatten)
            .map_err(|error| invalid(&format!("member wake registration: {error:#}")));
        let single_registration = match &member.control {
            Some(OutputControl::Single(control)) => {
                Some(control.register_presentation_waker(output_waker))
            }
            _ => None,
        };
        let mut presenter = Self {
            member,
            source,
            sink,
            gpu,
            images,
            config,
            surface_state: SurfaceState::Configured,
            budget,
            external_stop,
            wake_source: Some(wake_source),
            _member_registration: None,
            single_registration,
            _stop_registration: stop_registration,
            detached: false,
            probe: None,
            held_commit: None,
            commit_policy,
            reported_cap: std::cell::Cell::new(None),
            update_service: None,
            held_ready: None,
            native_completion: None,
            #[cfg(all(test, feature = "bench"))]
            last_presented,
            #[cfg(all(test, feature = "bench"))]
            after_sink_present: None,
            #[cfg(all(test, feature = "bench"))]
            before_hold_check: None,
            #[cfg(all(test, feature = "bench"))]
            hold_wait_started: None,
            #[cfg(all(test, feature = "bench"))]
            hold_wakeups: 0,
        };
        match member_registration {
            Ok(registration) => presenter._member_registration = registration,
            Err(error) => {
                let _ = presenter.shutdown();
                return Err(error);
            }
        }
        let attached = {
            let mut core = presenter.source.lock();
            // Seats a Web participant on the view of its viewport: the first
            // surface on the view the browser opened for it at launch, a
            // returning surface of another size on a view of its own. Scene
            // and Video sources do not follow their surfaces.
            core.surface_size(presenter.member.index, surface)
                .and_then(|()| {
                    exchange(&mut core, &mut presenter.member);
                    core.sync_pause(Instant::now())
                })
        };
        if let Err(error) = attached {
            presenter.final_retirement();
            let _ = presenter.shutdown();
            return Err(error);
        }
        Ok(match probe_clock {
            Some(clock) => presenter.with_probe(clock),
            None => presenter,
        })
    }

    /// Serves a picture request of the manager for this output. The
    /// composition and the copy are submitted here; a thread reads, encodes
    /// and writes them. Without a drawn frame the request waits for one. A
    /// refusal concerns the picture alone, never the wallpaper.
    fn serve_still(&mut self) {
        let Some(control) = self.member.management.clone() else {
            return;
        };
        if control.stills().owes_nothing() {
            return;
        }
        let Some(request) = control.stills().take(self.member.output().as_deref()) else {
            return;
        };
        let size = [self.config.width, self.config.height];
        let composed = self.source.lock().still(self.member.index, &self.gpu, size);
        let id = request.id;
        let refused = match composed {
            Ok(None) => return control.stills().put_back(request),
            Ok(Some(still)) => {
                let gpu = Arc::clone(&self.gpu);
                let saving = control.stills().save(still, request, gpu, control.clone());
                match saving {
                    Ok(()) => return,
                    Err(error) => error.into(),
                }
            }
            Err(error) => error.into(),
        };
        control.still_outcome(id, &Err(refused));
    }

    fn skip(&self, outcome: PresentOutcome) -> Result<PresentOutcome, RenderError> {
        if outcome == PresentOutcome::Skipped {
            self.member.count(|counts| &mut counts.dropped);
        }
        Ok(outcome)
    }

    fn skip_commit(&mut self) -> Result<PresentOutcome, RenderError> {
        if self.member.observe_policy() {
            // Apply the source pause even if the next update finds the source busy.
            self.source.signals().mark_stale(self.member.index);
        }
        self.member.request_repaint();
        self.skip(PresentOutcome::Skipped)
    }

    fn wait_for_commit(&mut self, commit: HeldCommit) -> bool {
        #[cfg(all(test, feature = "bench"))]
        if let Some(probe) = self.before_hold_check.take() {
            probe();
        }
        // The condvar releases the same lock that publishes policy changes.
        let mut policy = self.commit_policy.lock();
        loop {
            if !commit_allowed(
                &policy,
                Some(commit),
                &self.external_stop,
                &self.member.output_stop,
            ) {
                return false;
            }
            let remaining = commit.at.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return true;
            }
            #[cfg(all(test, feature = "bench"))]
            if let Some(started) = self.hold_wait_started.take() {
                started
                    .try_send(())
                    .expect("hold policy test notification failed");
            }
            policy = self.commit_policy.wait(policy, remaining);
            #[cfg(all(test, feature = "bench"))]
            {
                self.hold_wakeups += 1;
            }
        }
    }

    /// The image most recently submitted to the simulated output.
    #[cfg(all(test, feature = "bench"))]
    pub(super) fn presented_frame(&self) -> Option<wgpu::Texture> {
        self.sink.presented()
    }

    /// Answers the measured run of an independent output on `clock`
    /// (`Presenter::capture_measurement_endpoint`, `measurement_submission`).
    fn with_probe(mut self, clock: crate::measurement::Clock) -> Self {
        let mut probe = measurement::Probe::new(clock);
        // A Scene without scripts has an identity before its first frame.
        // Video binds its identity to the first uploaded frame.
        let source = probe
            .renderer_generation()
            .ok_or(wlr_platform::measurement::Fault::GenerationOverflow)
            .and_then(|renderer| {
                self.source
                    .lock()
                    .measurement_source(renderer, self.member.index)
            })
            .map(|(source, _)| source);
        probe.observed(source);
        self.probe = Some(probe);
        self
    }
}

impl Presenter for SharedOutputPresenter {
    type Error = RenderError;

    fn capture_measurement_endpoint(
        &mut self,
        _phase: wlr_platform::measurement::Phase,
        native: wlr_platform::measurement::NativeCounters,
    ) -> Result<wlr_platform::measurement::CapturedEndpoint, wlr_platform::measurement::Fault> {
        let probe = self
            .probe
            .as_ref()
            .ok_or(wlr_platform::measurement::Fault::CaptureFailed)?;
        let (source, index) = (&self.source, self.member.index);
        probe.endpoint(native, |renderer| {
            source.lock().measurement_source(renderer, index)
        })
    }
    fn measurement_submission(&self) -> Option<wlr_platform::MeasurementSubmission> {
        self.probe.as_ref().and_then(measurement::Probe::submission)
    }
    fn hold_commit(&mut self, commit_at: Option<Instant>) -> bool {
        // The simulated sink honors the same deadline when one is supplied.
        if self.held_commit.map(|commit| commit.at) != commit_at {
            self.update_service = None;
        }
        self.held_commit = commit_at.map(|at| HeldCommit {
            at,
            desktop_cap: self.reported_cap.get(),
        });
        true
    }
    /// When a presented frame with a commit deadline became ready, before any wait.
    fn last_ready_time(&self) -> Option<Instant> {
        self.held_ready
    }
    /// Native completion of a presented frame with a commit deadline.
    /// Returning `None` for an unheld frame preserves start-to-start pacing.
    fn last_submission_time(&self) -> Option<Instant> {
        self.held_ready.and(self.native_completion)
    }
    /// Native completion of any presented frame, for desktop tracing.
    fn diagnostic_native_completion(&self) -> Option<Instant> {
        self.native_completion
    }
    fn take_wake_source(&mut self) -> Option<wlr_platform::PresentationWakeSource> {
        self.wake_source.take()
    }
    fn visual_state(&mut self, binding: wlr_platform::VisualBinding) -> Result<(), RenderError> {
        self.held_ready = None;
        self.native_completion = None;
        if let Some(probe) = &mut self.probe {
            probe.visual(binding);
        }
        self.member.visual_state(binding)?;
        // A (re)bound surface of a ready source is prepared at once, not at
        // the next routine service.
        self.source.lock().announce_prepared()
    }
    fn take_visual_withdrawal_request(&mut self) -> Option<wlr_platform::VisualWithdrawalRequest> {
        self.member.take_withdrawal()
    }
    fn fence_visual(
        &mut self,
        request: wlr_platform::VisualWithdrawalRequest,
    ) -> Result<wlr_platform::VisualFence, RenderError> {
        self.held_ready = None;
        self.native_completion = None;
        let fence = self.member.fence(request)?;
        let mut core = self.source.lock();
        exchange(&mut core, &mut self.member);
        Ok(fence)
    }
    fn visual_withdrawn(
        &mut self,
        receipt: wlr_platform::VisualWithdrawalReceipt,
    ) -> Result<(), RenderError> {
        self.member.withdrawn(receipt)
    }
    fn resize(&mut self, surface: SurfaceSize) -> Result<(), RenderError> {
        if self.surface_state == SurfaceState::Lost {
            return Ok(());
        }
        let size = [surface.physical.width, surface.physical.height];
        if size.contains(&0) {
            return Ok(());
        }
        validate_size(size)?;
        self.budget
            .lock()
            .expect("GPU reservation poisoned")
            .reserve(self.member.index, size)?;
        self.member.resized()?;
        self.held_ready = None;
        self.native_completion = None;
        let changed = [self.config.width, self.config.height] != size;
        [self.config.width, self.config.height] = size;
        let state = self
            .surface_state
            .reconfigure(|| self.sink.configure(&self.gpu, &self.config))?;
        if state == SurfaceState::Lost {
            return Ok(());
        }
        let mut core = self.source.lock();
        core.slot(self.member.index).cadence.interrupt();
        core.surface_size(self.member.index, surface)?;
        exchange(&mut core, &mut self.member);
        drop(core);
        if changed {
            self.member.geometry_changed(surface)?;
        }
        Ok(())
    }
    fn replace_surface(
        &mut self,
        target: Arc<wlr_platform::NativeTarget>,
    ) -> Result<bool, RenderError> {
        // The member keeps its lifetime: for the source and the manager this is
        // the same output with the same picture.
        self.sink = crate::output_sink::OutputSink::create(&self.gpu, target.into())?;
        self.surface_state = SurfaceState::Configured;
        self.member.request_repaint();
        Ok(true)
    }
    fn frame_pending(&self) -> bool {
        // Surface loss must reach present even without pending content.
        self.surface_state == SurfaceState::Lost || self.member.frame_pending()
    }
    fn presentation_allowed(&self) -> bool {
        self.surface_state == SurfaceState::Lost || self.member.presentation_allowed()
    }
    fn take_submission_request(&mut self) -> bool {
        self.surface_state == SurfaceState::Lost || self.member.take_repaint()
    }
    fn surface_input(&mut self, event: wlr_platform::SurfaceInputEvent) -> Result<(), RenderError> {
        match self.member.pointer_event(event) {
            Some(event) => self.source.lock().surface_input(self.member.index, event),
            None => Ok(()),
        }
    }
    fn presentation_cap(&self) -> Option<u32> {
        let cap = self.member.desktop_cap();
        self.reported_cap.set(cap);
        cap
    }
    fn frame_interval_changed(&mut self, interval: Duration) {
        frame_interval_changed(&self.source, &self.member, interval);
    }
    fn frame_requested(&mut self) {
        self.member.reached(PresentStep::Requested);
    }
    fn frame_stats_changed(&mut self, stats: wlr_platform::FrameStats) {
        self.member.frame_stats_changed(stats);
    }
    fn desktop_stacking_changed(&mut self, stacking: wlr_platform::DesktopStacking) {
        self.member.desktop_stacking_changed(stacking);
    }
    fn update_interval(&self) -> Option<Duration> {
        let signals = self.source.signals();
        service_wait_interval(
            self.member.index,
            signals.owner(),
            signals.next_service(),
            signals.service_interval(),
        )
    }
    fn source_service_deadline(&self) -> Option<Instant> {
        member_service_deadline(
            self.member.index,
            self.source.signals().owner(),
            self.source.next_service(),
            self.member.interval,
        )
    }
    fn update(&mut self, _: Duration) -> Result<(), RenderError> {
        self.update_service = None;
        self.gpu.ensure_device_available()?;
        self.member.count(|counts| &mut counts.platform_updates);
        if self.external_stop.is_stopped() {
            self.member.output_stop.stop();
        }
        if self.surface_state == SurfaceState::Lost {
            return Ok(());
        }
        self.serve_still();
        let policy_changed = self.member.observe_policy();
        // A busy source is being serviced or composed by another participant,
        // so a routine update skips it. It waits instead when this loop woke
        // for the service deadline or a requested service (a preparation
        // ended), when the source changed since this participant last looked
        // (stale), or when its own policy changed.
        let stale = self.source.signals().take_stale(self.member.index);
        let requested = self.source.signals().take_service_request();
        let due = self
            .source_service_deadline()
            .is_some_and(|deadline| Instant::now() >= deadline);
        let core = if due || stale || policy_changed || requested {
            Some(self.source.lock())
        } else {
            self.source.try_lock()
        };
        if let Some(mut core) = core {
            exchange(&mut core, &mut self.member);
            let now = Instant::now();
            core.sync_pause(now)?;
            let applied = core.apply_properties(&self.gpu, self.member.index)?;
            let serviced = requested || core.service_due(now);
            if serviced {
                // Far from the render window, script and audio service use real time.
                let commit_at = self
                    .held_commit
                    .map(|commit| commit.at)
                    .filter(|at| at.saturating_duration_since(now) <= MAX_HELD_COMMIT_LEAD);
                self.update_service = core.service(now, commit_at, self.member.index)?;
                core.sync_pause(now)?;
            }
            if applied || serviced {
                // Only a service or a property change alters what the first
                // exchange mirrored.
                exchange(&mut core, &mut self.member);
            }
            core.check()?;
        }
        self.member
            .prepare([self.config.width, self.config.height])?;
        if self.member.active() {
            self.member.reached(PresentStep::Picture);
        }
        self.member.confirm()?;
        Ok(())
    }
    fn present(&mut self, _: Duration) -> Result<PresentOutcome, RenderError> {
        // An observation belongs only to this call and the current surface.
        self.held_ready = None;
        self.native_completion = None;
        let held_commit = self.held_commit.take();
        let update_service = self.update_service.take();
        let commit_at = held_commit.map(|commit| commit.at);
        self.member.count(|counts| &mut counts.proxy_attempts);
        if let Some(outcome) = self.surface_state.loss_outcome() {
            self.member.count(|counts| &mut counts.surface_lost);
            return Ok(outcome);
        }
        self.member.check_frame()?;
        // No acquire for a frame this member would not compose. The source's
        // own readiness and pause are rechecked under the lock below.
        if !self.member.active() {
            return Ok(PresentOutcome::Skipped);
        }
        self.member.count(|counts| &mut counts.acquire_attempts);
        let timing = self.member.measurement.as_ref().map(|measurement| {
            measurement.begin_stage(None, None, self.member.lifetime, self.member.generation)
        });
        let acquired = self.sink.acquire(&self.gpu);
        if let (Some(measurement), Some(timing)) = (&self.member.measurement, timing) {
            measurement.end_stage(measurement::OutputStage::Acquire, timing);
        }
        match acquired? {
            Acquisition::Ready => {}
            Acquisition::Timeout => {
                self.member.count(|counts| &mut counts.timeouts);
                return Ok(PresentOutcome::Skipped);
            }
            Acquisition::Occluded => {
                self.member.count(|counts| &mut counts.occluded);
                return Ok(PresentOutcome::Skipped);
            }
            Acquisition::Lost => {
                self.member.count(|counts| &mut counts.surface_lost);
                return Ok(PresentOutcome::SurfaceLost);
            }
            Acquisition::Outdated => {
                self.member.count(|counts| &mut counts.outdated);
                if let Some(measurement) = &self.member.measurement {
                    measurement.invalidate(wlr_platform::measurement::Fault::IdentityChanged);
                }
                let state = self
                    .surface_state
                    .reconfigure(|| self.sink.configure(&self.gpu, &self.config))?;
                if let Some(outcome) = state.loss_outcome() {
                    self.member.count(|counts| &mut counts.surface_lost);
                    return Ok(outcome);
                }
                self.member.repaint = true;
                return Ok(PresentOutcome::Skipped);
            }
            Acquisition::Failed(error) => {
                return Err(RenderError::Initialization(format!(
                    "surface acquire: {error}"
                )));
            }
        }
        self.member.reached(PresentStep::Target);
        let identity = self.member.identity();
        let composed = {
            let mut core = self.source.lock();
            core.check()?;
            let now = Instant::now();
            exchange(&mut core, &mut self.member);
            let frame_time =
                core.frame_time_after_acquire(now, commit_at, self.member.index, update_service)?;
            // Services follow productions: a frame that reuses the current
            // publication leaves the service to the frame that produced it.
            let timing = if core.reusable(self.member.index, identity, now) {
                FrameTiming::Reuse
            } else {
                let interval = core.interval(self.member.index);
                let serviced = core.service_before_frame(
                    frame_time,
                    interval,
                    self.member.index,
                    update_service,
                )?;
                if serviced {
                    exchange(&mut core, &mut self.member);
                }
                FrameTiming::Produce {
                    time: frame_time,
                    serviced,
                }
            };
            if !core.ready(self.member.index) || core.paused() || !self.member.active() {
                None
            } else {
                let composed = core.compose(
                    self.member.index,
                    &self.gpu,
                    self.sink.texture(),
                    identity,
                    timing,
                    self.member.measurement.as_ref(),
                )?;
                let held_ready = commit_at.map(|_| Instant::now());
                // Measure the frame composed now. A rejected import yields no sample.
                if composed.is_some()
                    && let Some(probe) = &mut self.probe
                {
                    let source = probe
                        .renderer_generation()
                        .ok_or(wlr_platform::measurement::Fault::GenerationOverflow)
                        .and_then(|renderer| core.measurement_source(renderer, self.member.index))
                        .map(|(source, _)| source);
                    probe.observed(source);
                }
                composed.map(|composed| (composed, held_ready))
            }
        };
        let Some((
            Composed {
                publication,
                produced_at,
                demand,
                is_scene,
                measured,
            },
            held_ready,
        )) = composed
        else {
            // The sink keeps the acquired image for the next frame.
            return self.skip(PresentOutcome::Skipped);
        };
        self.member.reached(PresentStep::Drawn);
        self.member.count(|counts| &mut counts.queue_submissions);
        self.member.count(|counts| &mut counts.compositions);
        let receipt = Receipt {
            lifetime: identity.0,
            generation: identity.1,
            demand,
            publication,
            measurement_source: measured,
        };
        let lane = LaneSample {
            lifetime: identity.0,
            generation: identity.1,
            demand,
            publication: publication.render_sample(),
        };
        // The source lock is released.
        if let Some(commit) = held_commit
            && !self.wait_for_commit(commit)
        {
            return self.skip_commit();
        }
        let Some(frozen) = self.member.freeze(lane) else {
            // The manager no longer allows this member to send this frame.
            return self.skip(PresentOutcome::Skipped);
        };
        let timing = self.member.measurement.as_ref().map(|measurement| {
            measurement.begin_stage(
                measured,
                Some(publication.render_sample()),
                identity.0,
                identity.1,
            )
        });
        let outcome = commit_frame(
            &self.commit_policy,
            held_commit,
            &self.external_stop,
            &self.member.output_stop,
            || self.sink.present(&self.gpu.queue, produced_at),
        );
        if outcome == PresentOutcome::Skipped {
            return self.skip_commit();
        }
        let completed = Instant::now();
        self.member.reached(PresentStep::Committed);
        #[cfg(all(test, feature = "bench"))]
        if let Some(after_present) = self.after_sink_present {
            after_present(&self.gpu);
        }
        self.gpu.ensure_device_available()?;
        if let Some(probe) = &mut self.probe {
            probe.submitted();
        }
        if let (Some(measurement), Some(timing)) = (&self.member.measurement, timing) {
            measurement.presented(measured, publication, identity.0, identity.1, timing);
        }
        if is_scene {
            wlr_content::load_trace::first_present(completed);
        }
        let accepted = self.member.report_present(frozen)?;
        let current = {
            let mut core = self.source.lock();
            let current =
                core.presented(self.member.index, receipt, identity, completed, accepted)?;
            exchange(&mut core, &mut self.member);
            current
        };
        self.member.acknowledge_present(lane, current)?;
        // The frame is out and the source lock released. Parking or a kill may
        // come at any time, so what the load made for later processes is stored
        // now, not on exit.
        self.gpu.store_pipelines();
        if let Some(images) = &self.images {
            images.store_waiting();
        }
        // A request that came before the first frame has one now.
        self.serve_still();
        self.held_ready = held_ready;
        self.native_completion = Some(completed);
        Ok(PresentOutcome::Presented)
    }
    fn final_retirement(&mut self) {
        if let Some(control) = &self.member.control {
            control.final_retirement();
        }
    }
    fn shutdown(&mut self) -> Result<(), RenderError> {
        if std::mem::replace(&mut self.detached, true) {
            return Ok(());
        }
        #[cfg(all(test, feature = "bench"))]
        if let Some(last) = &self.last_presented
            && let Some(frame) = self.presented_frame()
        {
            *last.lock().expect("last simulated frame poisoned") =
                Some((Arc::clone(&self.gpu), frame));
        }
        self._member_registration.take();
        self.single_registration.take();
        detach(&mut self.member, &self.source)
    }
}

impl Drop for SharedOutputPresenter {
    /// Platform always shuts a presenter down; only a panic outside the source
    /// lock reaches here with the surface still attached.
    fn drop(&mut self) {
        if !std::mem::replace(&mut self.detached, true) {
            self.final_retirement();
            let _ = detach(&mut self.member, &self.source);
        }
    }
}

#[cfg(test)]
#[path = "single_tests.rs"]
mod single_tests;
#[cfg(test)]
#[path = "output_tests.rs"]
pub(super) mod tests;
#[cfg(all(test, target_os = "linux"))]
pub(crate) use tests::StaticGroupMember;
