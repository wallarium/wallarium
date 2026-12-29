//! Single-output presentation lifecycle shared by the native backends: options,
//! the `Presenter` contract, errors and the backend-neutral loop steps. On Linux
//! the backend (Wayland or X11) is chosen at run time from the environment
//! (`crate::backend`); each lives in its own submodule. The AppKit loop is in
//! `platform_macos.rs`.

use std::{
    error::Error,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
    task::Waker,
    time::{Duration, Instant},
};

use crate::measurement::{
    CapturedEndpoint, Fault, MeasurementIdentity, MonotonicStamp, NativeCounters, Phase,
};
#[cfg(target_os = "linux")]
use crate::measurement::{Control, Probe, ProbePacket};

use crate::{
    NativeTarget, PointerPolicy, SurfaceInputEvent, VisualBinding, VisualFence,
    VisualWithdrawalReceipt, VisualWithdrawalRequest, schedule::Schedule,
    surface_input::SurfaceInputState,
};

/// Physical GPU buffer dimensions, measured in pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PhysicalSize {
    /// Buffer width in pixels.
    pub width: u32,
    /// Buffer height in pixels.
    pub height: u32,
}

/// Compositor logical geometry and its independently rounded native buffer extent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SurfaceSize {
    /// Actual GPU surface buffer size, rounded to nearest compositor pixel.
    pub physical: PhysicalSize,
    /// Authoring/layout size in compositor logical units.
    pub css_size: [u32; 2],
    /// Compositor preferred scale in units of1/120.
    pub scale120: u32,
}

/// Selects an ordinary preview window or a background surface role.
#[derive(Clone, Debug)]
pub enum OutputMode {
    /// Creates an ordinary window (xdg window or X11 window); its requested
    /// size is in logical units.
    Preview {
        /// Initial logical width.
        width: u32,
        /// Initial logical height.
        height: u32,
    },
    /// Covers one explicitly named output: a background layer surface on
    /// Wayland (on GNOME a window its extension keeps on the desktop), a `_NET_WM_WINDOW_TYPE_DESKTOP` window on X11.
    Background {
        /// Platform output name: the Wayland output or RandR output, such as `eDP-1`.
        output: String,
    },
}

/// Thread-safe cancellation for a controlling owner. `stop` sets the flag and
/// wakes the registered owner and the running platform loop through a mutex,
/// so it must be called outside a signal handler. A signal handler may only
/// store the external atomic supplied to `from_shared_flag`; such a bare store
/// wakes nobody, so its owner relays it to `stop`.
#[derive(Clone, Debug, Default)]
pub struct StopToken {
    flag: Arc<AtomicBool>,
    /// The controlling owner's notification (`register_waker`).
    wake: Arc<Mutex<Option<StopWakeSlot>>>,
    /// The platform loop's dispatch wake (`register_loop_waker`): an owner
    /// and the loop it runs are woken independently.
    loop_wake: Arc<Mutex<Option<StopWakeSlot>>>,
}

#[derive(Debug)]
struct StopWakeSlot {
    owner: Arc<()>,
    waker: Arc<Waker>,
}

/// Removes only its own StopToken or SurfaceHold notification when its owner retires.
#[derive(Debug)]
#[must_use = "keep the registration alive while its event owner is running"]
pub struct StopWakeRegistration {
    slot: Weak<Mutex<Option<StopWakeSlot>>>,
    owner: Arc<()>,
}
impl Drop for StopWakeRegistration {
    fn drop(&mut self) {
        if let Some(slot) = self.slot.upgrade() {
            let old = {
                let mut slot = slot.lock().expect("Stop wake poisoned");
                if slot
                    .as_ref()
                    .is_some_and(|slot| Arc::ptr_eq(&slot.owner, &self.owner))
                {
                    slot.take()
                } else {
                    None
                }
            };
            // A Waker's destructor may re-enter registration. Never drop it while
            // holding the mailbox lock, including stale-guard replacement.
            drop(old);
        }
    }
}

impl StopToken {
    /// Shares an external cancellation flag with the presentation loop.
    ///
    /// The controller must only set the flag; resetting cancellation while a run
    /// is active would permit playback to continue after a stop request. A bare
    /// store wakes no sleeping loop: the controller relays it to [`Self::stop`]
    /// from an ordinary thread.
    pub fn from_shared_flag(flag: Arc<AtomicBool>) -> Self {
        Self {
            flag,
            wake: Arc::new(Mutex::new(None)),
            loop_wake: Arc::new(Mutex::new(None)),
        }
    }

    /// The flag itself, for blocking work that polls it instead of being woken.
    pub fn shared_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.flag)
    }

    /// Requests teardown: wakes the registered owner and the sleeping platform
    /// loop, which then retires at once. Initial registry negotiation and a
    /// blocked renderer or graphics driver cannot be interrupted here.
    pub fn stop(&self) {
        self.flag.store(true, Ordering::Release);
        let wakers = [&self.wake, &self.loop_wake].map(|slot| {
            slot.lock()
                .expect("Stop wake poisoned")
                .as_ref()
                .map(|slot| Arc::clone(&slot.waker))
        });
        // Outside the locks: a waker may re-enter registration.
        for wake in wakers.into_iter().flatten() {
            wake.wake_by_ref();
        }
    }
    /// Registers this token's single event owner until the guard is dropped.
    /// A replacement retires the previous owner; a stale guard cannot remove it.
    pub fn register_waker(&self, wake: Waker) -> StopWakeRegistration {
        let (registration, changed) = register_stop_wake(&self.wake, wake);
        if let Some(wake) = changed {
            wake.wake_by_ref(); // Includes an already-requested stop, without same-owner spin.
        }
        registration
    }
    /// Registers the running platform loop's dispatch wake until the guard is
    /// dropped, independent of the owner's [`Self::register_waker`]. Not woken
    /// on registration: the loop reads the flag before every sleep.
    pub(crate) fn register_loop_waker(&self, wake: Waker) -> StopWakeRegistration {
        register_stop_wake(&self.loop_wake, wake).0
    }
    /// Reports whether cancellation has been requested.
    pub fn is_stopped(&self) -> bool {
        self.flag.load(Ordering::Acquire)
    }
}

/// Installs `wake` in `slot`, retiring its previous holder; returns the new
/// waker when it differs from the replaced one.
fn register_stop_wake(
    slot: &Arc<Mutex<Option<StopWakeSlot>>>,
    wake: Waker,
) -> (StopWakeRegistration, Option<Arc<Waker>>) {
    let owner = Arc::new(());
    let wake = Arc::new(wake);
    let old = slot
        .lock()
        .expect("Stop wake poisoned")
        .replace(StopWakeSlot {
            owner: Arc::clone(&owner),
            waker: Arc::clone(&wake),
        });
    let changed = old.as_ref().is_none_or(|old| !old.waker.will_wake(&wake));
    // A Waker's destructor may re-enter registration: dropped outside the lock.
    drop(old);
    (
        StopWakeRegistration {
            slot: Arc::downgrade(slot),
            owner,
        },
        changed.then_some(wake),
    )
}

/// Lets [`StopToken::stop`] and [`SurfaceHold`] changes from any thread end
/// this loop's dispatch sleep: both ping one source of the loop whose callback
/// does nothing, since the loop reads both tokens on every iteration.
#[cfg(target_os = "linux")]
pub(crate) fn wake_loop_on_control<S>(
    options: &RunOptions,
    handle: &smithay_client_toolkit::reexports::calloop::LoopHandle<'_, S>,
) -> std::io::Result<[StopWakeRegistration; 2]> {
    let (waker, source) = crate::presentation_wake()?;
    handle
        .insert_source(source.0, |(), &mut (), _: &mut S| {})
        .map_err(|error| std::io::Error::other(error.error))?;
    Ok([
        options.stop.register_loop_waker(waker.clone()),
        options.hold.register_loop_waker(waker),
    ])
}

/// Thread-safe command to keep the run's native surface withdrawn while the
/// process stays alive (parking, decision `manager/output-change-parked-processes`).
///
/// While held, the loop retires the presenter, unmaps and destroys the surface
/// role, confirms with a compositor round trip and then creates no target: with
/// nothing to present it sleeps until release, stop or the run deadline.
/// Release recreates the surface through the ordinary path (a new configure,
/// then the factory). Only Wayland and the `sim` loop can hold; X11 and AppKit
/// answer [`HoldReceipt::Unsupported`] and keep showing.
#[derive(Clone, Debug, Default)]
pub struct SurfaceHold {
    phase: Arc<Mutex<HoldPhase>>,
    /// The platform loop's dispatch wake, as [`StopToken`]'s loop slot.
    loop_wake: Arc<Mutex<Option<StopWakeSlot>>>,
}

#[derive(Debug, Default)]
enum HoldPhase {
    #[default]
    Released,
    /// Held; the loop has not confirmed the withdrawal yet.
    Requested {
        receipt: Waker,
    },
    Withdrawn,
    Refused,
}

/// The loop's answer to [`SurfaceHold::hold`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HoldReceipt {
    /// No surface exists, the compositor has processed the destruction of the
    /// last one, and none is created until release.
    Withdrawn,
    /// This backend cannot hold its surface; it stays shown and the hold is void.
    Unsupported,
}

impl SurfaceHold {
    /// Requests the withdrawal; `receipt` is woken once [`Self::receipt`] has
    /// the answer, at once when the surface is already held withdrawn.
    pub fn hold(&self, receipt: Waker) {
        let mut phase = self.phase.lock().expect("surface hold poisoned");
        if matches!(*phase, HoldPhase::Withdrawn) {
            drop(phase);
            receipt.wake();
            return;
        }
        // A Waker's destructor may re-enter: the replaced phase drops unlocked.
        let old = std::mem::replace(&mut *phase, HoldPhase::Requested { receipt });
        drop(phase);
        drop(old);
        self.wake_loop();
    }
    /// Ends the hold; the loop recreates the surface. A pending receipt is dropped unwoken.
    pub fn release(&self) {
        let old = std::mem::take(&mut *self.phase.lock().expect("surface hold poisoned"));
        if matches!(old, HoldPhase::Requested { .. } | HoldPhase::Withdrawn) {
            drop(old);
            self.wake_loop();
        }
    }
    /// The answer to the current hold; `None` while it is pending or released.
    pub fn receipt(&self) -> Option<HoldReceipt> {
        match *self.phase.lock().expect("surface hold poisoned") {
            HoldPhase::Withdrawn => Some(HoldReceipt::Withdrawn),
            HoldPhase::Refused => Some(HoldReceipt::Unsupported),
            HoldPhase::Released | HoldPhase::Requested { .. } => None,
        }
    }
    /// Whether the loop must keep (or get) its surface withdrawn.
    pub(crate) fn held(&self) -> bool {
        matches!(
            *self.phase.lock().expect("surface hold poisoned"),
            HoldPhase::Requested { .. } | HoldPhase::Withdrawn
        )
    }
    /// The loop has no surface and the compositor processed the last destruction.
    pub(crate) fn confirm(&self) {
        self.answer(HoldPhase::Withdrawn);
    }
    /// This loop cannot hold its surface.
    pub(crate) fn refuse(&self) {
        self.answer(HoldPhase::Refused);
    }
    fn answer(&self, answer: HoldPhase) {
        let old = {
            let mut phase = self.phase.lock().expect("surface hold poisoned");
            if !matches!(*phase, HoldPhase::Requested { .. }) {
                return;
            }
            std::mem::replace(&mut *phase, answer)
        };
        if let HoldPhase::Requested { receipt } = old {
            receipt.wake();
        }
    }
    fn wake_loop(&self) {
        let wake = self
            .loop_wake
            .lock()
            .expect("surface hold wake poisoned")
            .as_ref()
            .map(|slot| Arc::clone(&slot.waker));
        if let Some(wake) = wake {
            wake.wake_by_ref();
        }
    }
    /// Registers the running platform loop's dispatch wake until the guard is
    /// dropped. Not woken on registration: the loop reads the hold every iteration.
    pub(crate) fn register_loop_waker(&self, wake: Waker) -> StopWakeRegistration {
        register_stop_wake(&self.loop_wake, wake).0
    }
}

/// Admission settings for a bounded presentation or continuous background.
#[derive(Clone, Debug)]
pub struct RunOptions {
    /// Explicit host policy; Passthrough preserves click-through behavior.
    pub pointer_policy: PointerPolicy,
    /// Native surface role and selected output.
    pub mode: OutputMode,
    /// Maximum run duration, including initial configure negotiation.
    /// None is continuous and permitted only for background surfaces.
    /// Registry setup and synchronous renderer/driver calls are not preemptible.
    pub duration: Option<Duration>,
    /// Maximum frame rate; accepted range is 1 through 240.
    pub max_fps: u32,
    /// How `max_fps` maps onto the output refresh rate.
    pub fps_mode: FpsMode,
    /// Optional external cancellation, independent of frame callbacks.
    pub stop: StopToken,
    /// Keeps the native surface withdrawn while held ([`SurfaceHold`]).
    pub hold: SurfaceHold,
    /// The compositor's own IPC, where the session has one: a background asks it
    /// which other backgrounds are above it. Only Wayland uses it.
    pub compositor_ipc: Option<crate::desktop::LayoutEndpoint>,
}

pub use wlr_control::fps::{FpsMode, RefreshDivisor};

/// Whether a frame was actually submitted to the presentation engine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PresentOutcome {
    /// A buffer was submitted and presented; this is not compositor display feedback.
    Presented,
    /// An asynchronous request remains in flight; no native submission is acknowledged.
    /// Poll on the existing source service cadence without acquisition-failure backoff.
    Pending,
    /// The frame was skipped before native submission. When presentation is allowed,
    /// retry without awaiting a new frame callback.
    Skipped,
    /// The native surface was lost; wait briefly for a corresponding output removal.
    SurfaceLost,
}

/// Cached identity and actual clock reading of one successful queue.present.
#[derive(Clone, Copy, Debug)]
pub struct MeasurementSubmission {
    /// Actual kernel CLOCK_MONOTONIC reading associated with that submission.
    pub stamp: MonotonicStamp,
    /// Identity of the submitted source, not a later source/control observation.
    pub identity: MeasurementIdentity,
}

#[cfg(target_os = "linux")]
/// Optional host-owned evidence session; it has no product lifecycle authority.
#[derive(Debug)]
pub struct MeasurementSession {
    probe: Probe,
    control: Control,
    counters: NativeCounters,
    binding: Option<VisualBinding>,
    retirement_confirmed: bool,
    run_started: bool,
}

#[cfg(target_os = "linux")]
impl MeasurementSession {
    /// Takes the already bounded probe and dedicated connected control socket.
    pub fn new(probe: Probe, control: Control) -> Self {
        Self {
            probe,
            control,
            counters: NativeCounters::default(),
            binding: None,
            retirement_confirmed: false,
            run_started: false,
        }
    }

    /// Consumes evidence only after platform retirement; an unsuccessful run cannot certify it.
    /// The caller supplies an actual kernel reading after run_with_measurement returns.
    pub fn finish(self, retired_at: Option<MonotonicStamp>) -> ProbePacket {
        self.probe.finish(if self.retirement_confirmed {
            retired_at
        } else {
            None
        })
    }
}

#[cfg(target_os = "linux")]
struct MeasurementRun<'a> {
    session: &'a mut MeasurementSession,
    clock: &'a mut dyn FnMut() -> Result<MonotonicStamp, Fault>,
}

#[cfg(target_os = "linux")]
impl MeasurementRun<'_> {
    fn increment(&mut self, field: fn(&mut NativeCounters) -> &mut u64) {
        let counter = field(&mut self.session.counters);
        if let Some(next) = counter.checked_add(1) {
            *counter = next;
        } else {
            self.session.probe.invalidate(Fault::CounterOverflow);
        }
    }

    fn poll<R: Presenter>(
        &mut self,
        renderer: Option<&mut R>,
        binding: Option<VisualBinding>,
        unavailable: bool,
    ) {
        if unavailable {
            self.session.probe.invalidate(Fault::IdentityChanged);
        }
        if let Some(previous) = self.session.binding
            && binding != Some(previous)
        {
            self.session.probe.invalidate(Fault::IdentityChanged);
        } else if self.session.binding.is_none() {
            self.session.binding = binding;
        }
        let now = match (self.clock)() {
            Ok(now) => now,
            Err(fault) => {
                self.session.probe.invalidate(fault);
                return;
            }
        };
        let counters = self.session.counters;
        self.session
            .control
            .poll(&mut self.session.probe, now, |phase| {
                let endpoint = renderer
                    .ok_or(Fault::CaptureFailed)?
                    .capture_measurement_endpoint(phase, counters)?;
                validate_measurement_endpoint(&endpoint, counters, binding)?;
                Ok(endpoint)
            });
    }

    fn submitted<R: Presenter>(
        &mut self,
        renderer: &R,
        binding: Option<VisualBinding>,
        bracket: Result<crate::measurement::ReadBracket, Fault>,
    ) {
        self.increment(|c| &mut c.successful_submissions);
        let result = (|| {
            let record = renderer
                .measurement_submission()
                .ok_or(Fault::CaptureFailed)?;
            let bracket = bracket?;
            validate_submission_stamp(record.stamp, bracket)?;
            let completed = bracket.after();
            if Some(record.identity.visual) != binding {
                return Err(Fault::IdentityChanged);
            }
            Ok((completed, record.identity))
        })();
        match result {
            Ok((stamp, identity)) => self.session.probe.record_submission(stamp, identity),
            Err(fault) => self.session.probe.invalidate(fault),
        }
    }
}

#[cfg(target_os = "linux")]
fn validate_submission_stamp(
    stamp: MonotonicStamp,
    bracket: crate::measurement::ReadBracket,
) -> Result<(), Fault> {
    if stamp.domain() != bracket.before().domain() {
        return Err(Fault::ClockDomain);
    }
    if stamp.ns() < bracket.before().ns() || stamp.ns() > bracket.after().ns() {
        return Err(Fault::TimeOrder);
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn validate_measurement_endpoint(
    endpoint: &CapturedEndpoint,
    native: NativeCounters,
    binding: Option<VisualBinding>,
) -> Result<(), Fault> {
    if Some(endpoint.identity().visual) != binding {
        return Err(Fault::IdentityChanged);
    }
    let actual = endpoint.counters();
    if actual.attempts != native.attempts
        || actual.successful_submissions != native.successful_submissions
        || actual.updates != native.updates
    {
        return Err(Fault::CountMismatch);
    }
    // Source uploads belong to the presenter; the other fields belong to this loop.
    Ok(())
}

/// Owns the GPU surface and draws frames on the platform event-loop thread.
pub trait Presenter {
    /// Error raised by initialization-independent GPU work.
    type Error: Error + Send + Sync + 'static;
    /// Captures an endpoint only at the ordinary control boundary, outside acquired frames.
    /// The hook brackets the complete read using actual kernel clock readings.
    /// Preserve the supplied loop counters; supply source_uploads from the source owner.
    /// # Errors
    /// Capture failure invalidates evidence only, leaving product shutdown unchanged.
    fn capture_measurement_endpoint(
        &mut self,
        _phase: Phase,
        _native: NativeCounters,
    ) -> Result<CapturedEndpoint, Fault> {
        Err(Fault::CaptureFailed)
    }
    /// Returns the cached actual successful submission record, never a fresh source guess.
    fn measurement_submission(&self) -> Option<MeasurementSubmission> {
        None
    }
    /// Reconfigures the surface; no acquired frame may survive this call.
    ///
    /// # Errors
    /// Returns an error when this geometry cannot be rendered safely.
    fn resize(&mut self, size: SurfaceSize) -> Result<(), Self::Error>;
    /// Reports an always-on visual identity, independent of pointer policy.
    /// # Errors
    /// An identity-consumer failure terminates the run through normal shutdown.
    fn visual_state(&mut self, _binding: VisualBinding) -> Result<(), Self::Error> {
        Ok(())
    }
    /// Takes one opaque nonzero request bound to the last delivered visual state.
    fn take_visual_withdrawal_request(&mut self) -> Option<VisualWithdrawalRequest> {
        None
    }
    /// Permanently fences this presenter's native visual side effects.
    ///
    /// Fenced explicitly certifies Vulkan/Wayland synchronous queue.present has
    /// returned, no acquired frames survive, and no other thread/callback can
    /// acquire, present, reconfigure or recreate this visual. Source/control
    /// update may continue; neither Surface nor native target is dropped here.
    /// See Vulkan WSI Wayland: attach/damage/commit must occur within
    /// vkQueuePresentKHR, never after it returns. Unsupported cannot yield a receipt.
    /// Answer Fenced only on a target whose
    /// [`NativeTarget::confirms_visual_withdrawal`] is true (the guarantee is
    /// Wayland's); the X11 backend never issues a receipt, whatever the answer.
    /// # Errors
    /// A fence failure retains ordinary fallible shutdown and cannot acknowledge withdrawal.
    fn fence_visual(
        &mut self,
        _request: VisualWithdrawalRequest,
    ) -> Result<VisualFence, Self::Error> {
        Ok(VisualFence::Unsupported)
    }
    /// Receives only matching same-connection sync following the null-buffer commit.
    /// This is protocol ordering, not physical scanout or observed A/V timing proof.
    /// # Errors
    /// Delivery failure terminates the run; full shutdown remains independently required.
    fn visual_withdrawn(&mut self, _receipt: VisualWithdrawalReceipt) -> Result<(), Self::Error> {
        Ok(())
    }
    /// Moves the presentation to another native surface of the same visual: the
    /// output, the size and the visual identity stay, and so do the source and
    /// every receipt. [`Self::resize`] follows and configures it, then a frame
    /// is due. The old surface keeps its last picture until that frame is drawn.
    ///
    /// Only asked of a presenter whose [`Self::presentation_allowed`] is true,
    /// where a compositor orders surfaces by age (decision
    /// `platform/layer-order-held-by-display-process`). False: this presenter
    /// cannot move and goes on with the old surface.
    /// # Errors
    /// Failure terminates the run.
    fn replace_surface(&mut self, _target: Arc<NativeTarget>) -> Result<bool, Self::Error> {
        Ok(false)
    }
    /// Allows native presentation while source updates continue independently.
    ///
    /// A closed gate prepares the configured surface without submitting a frame.
    /// Opening it does not guarantee compositor display or background stacking.
    fn presentation_allowed(&self) -> bool {
        true
    }
    /// Reports runnable content or an explicit repaint invalidation without consuming it.
    /// A clean presenter continues to receive update/service callbacks. Returning
    /// false suppresses acquisition and frame callbacks, not source work.
    fn frame_pending(&self) -> bool {
        true
    }

    /// Consumes one application-authorized request for a fresh submission.
    ///
    /// Called only after a successful update while the surface and presentation gate
    /// are open. A request grants frame permission without bypassing FPS or retry
    /// deadlines; it does not report a submission or compositor display feedback.
    fn take_submission_request(&mut self) -> bool {
        false
    }
    /// Delivers bounded surface-local input before source update, on this thread.
    /// Geometry is delivered independently of presentation permission.
    ///
    /// # Errors
    /// Input failure terminates this run and retains ordinary fallible shutdown.
    fn surface_input(&mut self, _event: SurfaceInputEvent) -> Result<(), Self::Error> {
        Ok(())
    }
    /// Presents one frame at monotonic elapsed time since the run started.
    ///
    /// # Errors
    /// Returns an error on a rendering or unrecoverable surface failure.
    fn present(&mut self, elapsed: Duration) -> Result<PresentOutcome, Self::Error>;
    /// Supplies the earliest native submission time for the next frame.
    /// Returning true allows acquisition/composition as soon as compositor permission
    /// exists, before this deadline. Such a presenter must enforce the supplied
    /// deadline on its native lane, keep at most one frame in flight, and report
    /// Presented only after actual native success. Retry backoff still gates work.
    /// False preserves synchronous start-to-start pacing and needs no extra state.
    fn submission_deadline(&mut self, _not_before: Instant) -> bool {
        false
    }
    /// Supplies the commit deadline for the next synchronous present attempt.
    ///
    /// Returning `true` allows [`Self::present`] to render before `commit_at`.
    /// If the frame is ready early, `present` waits until that instant before the
    /// native present call. The platform has already subtracted the time that call
    /// usually blocks before its commit. During the wait it may hold one acquired swapchain image
    /// and must hold no shared locks. A late frame commits as soon as it is ready.
    /// If the presentation gate closes or the cap tightens during the wait,
    /// return [`PresentOutcome::Skipped`].
    /// `None` clears the deadline. The platform supplies it before [`Self::update`]
    /// and may call this more than once per loop iteration. The last value applies
    /// to the next [`Self::present`].
    ///
    /// After [`PresentOutcome::Presented`] for a frame with an accepted deadline,
    /// report both [`Self::last_ready_time`] and [`Self::last_submission_time`].
    /// Capture the submission time immediately after the native present call.
    /// Returning `false` leaves the existing attempt timing in effect. This
    /// contract is independent of asynchronous [`Self::submission_deadline`].
    fn hold_commit(&mut self, _commit_at: Option<Instant>) -> bool {
        false
    }
    /// When the most recent [`PresentOutcome::Presented`] frame became ready for
    /// native commit, before any wait imposed by [`Self::hold_commit`].
    /// Presenters that opt into holding report this stamp for the same frame and
    /// surface generation as [`Self::last_submission_time`]. The default is `None`.
    fn last_ready_time(&self) -> Option<Instant> {
        None
    }
    /// Actual native completion time for the most recent [`PresentOutcome::Presented`] result.
    ///
    /// Asynchronous presenters provide the time captured on the native lane,
    /// before delivery of the receipt. Synchronous presenters provide a stamp
    /// only for a frame governed by a deadline accepted via [`Self::hold_commit`],
    /// captured immediately after the native present call. The stamp must belong
    /// to this surface generation and this result.
    ///
    /// A submission stamp anchors pacing at the commit and makes ordinary
    /// synchronous pacing commit-to-commit. Return `None` for unheld synchronous
    /// frames to preserve start-to-start pacing.
    fn last_submission_time(&self) -> Option<Instant> {
        None
    }
    /// Takes this lifetime's optional asynchronous service source exactly once.
    /// Returning None leaves ordinary presentation without a notification FD.
    fn take_wake_source(&mut self) -> Option<crate::PresentationWakeSource> {
        None
    }
    /// Called only after Platform registered this lifetime's wake source.
    /// True explicitly guarantees every queued native result and terminal failure
    /// signals that source, allowing Pending polling to use a 100ms health fallback.
    /// A generic service notifier does not imply this contract. Default keeps 4ms.
    fn native_receipt_wake_registered(&mut self) -> bool {
        false
    }
    /// Reports a real queued native receipt, independent of a generic control
    /// wake. Only this fact may make an existing Pending poll immediately due.
    fn submission_receipt_ready(&self) -> bool {
        false
    }
    /// Read-only diagnostic stamp for this actual `Presented` result.
    /// Queried only by opt-in desktop tracing. Unlike `last_submission_time`,
    /// this observation never supplies a frame cap or changes scheduling.
    fn diagnostic_native_completion(&self) -> Option<Instant> {
        None
    }
    /// Announces that the upcoming shutdown ends the run, with no replacement surface.
    fn final_retirement(&mut self) {}
    /// Stops and reaps owned sources before native surface retirement.
    ///
    /// # Errors
    /// Returns teardown failures; the run reports them even when presentation succeeded.
    fn shutdown(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
    /// The nominal spacing of presented frames changed: `1 / max_fps` in
    /// [`FpsMode::Cap`] without a known refresh, otherwise n refresh periods.
    /// Called once the presenter exists and again whenever the output refresh
    /// changes. Sources may pace themselves by it; scheduling does not depend on it.
    fn frame_interval_changed(&mut self, _interval: Duration) {}
    /// The compositor asks for the next frame of this surface. X11 has no such request:
    /// there it follows every submitted frame.
    fn frame_requested(&mut self) {}
    /// The measured frame rate of this surface moved (decision
    /// `protocol/status-frame-stats`): reported after its first second, then
    /// only on a move beyond the threshold and at most once per 5 s. Status
    /// only: presentation does not depend on it.
    fn frame_stats_changed(&mut self, _stats: crate::FrameStats) {}
    /// The desktop profile of the background window changed (X11 only: which
    /// desktop manager it is docked against, the rule and whether it holds;
    /// [`crate::DesktopStacking::warnings`] names covered icons). Called once
    /// the presenter exists and again on every change. Status only:
    /// presentation does not depend on it.
    fn desktop_stacking_changed(&mut self, _stacking: crate::DesktopStacking) {}
    /// A temporary presentation cap in frames per second from a host power
    /// policy (for example, an output covered by windows). It is a plain cap
    /// on top of `max_fps`/`fps_mode`: the spacing becomes at least `1 / cap`.
    /// Read every loop iteration; lifting it allows the next frame at once
    /// instead of waiting out the capped interval. Clocks are not affected.
    fn presentation_cap(&self) -> Option<u32> {
        None
    }
    /// Longest dispatch sleep while this presenter has source work to poll.
    /// `None` (the default) bounds no sleep: the loop then sleeps until an
    /// event, a deadline or a frame.
    fn update_interval(&self) -> Option<Duration> {
        None
    }
    /// Earliest owned source service or preparation deadline, independent of
    /// compositor permission and native receipt polling. `None` sets no
    /// deadline; this hook grants no submission permission.
    fn source_service_deadline(&self) -> Option<Instant> {
        None
    }
    /// Services owned sources independently of compositor frame permission.
    ///
    /// Called on every loop iteration. The loop wakes only for a native or
    /// presenter-wake event, a frame, `source_service_deadline` or
    /// `update_interval`: there is no periodic call. A presenter with work in
    /// progress and no wake source for its end must declare a deadline.
    /// No GPU surface acquisition or presentation is implied.
    ///
    /// # Errors
    /// Returns source failures; the platform still runs fallible shutdown.
    fn update(&mut self, _elapsed: Duration) -> Result<(), Self::Error> {
        Ok(())
    }
}

// A closed gate retains the presenter's request. Only permission is granted:
// next_frame still enforces the existing maximum rate and acquisition backoff.
pub(crate) fn admit_submission_request<R: Presenter>(
    renderer: &mut R,
    schedule: &mut Schedule,
    closed: bool,
) {
    if !closed && renderer.presentation_allowed() && renderer.take_submission_request() {
        schedule.permission = true;
    }
}

/// Reason a finite native presentation run ended successfully.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopReason {
    /// The configured duration elapsed.
    Deadline,
    /// The controller requested cancellation.
    Requested,
    /// The compositor closed the surface or removed its selected output.
    Closed,
}

/// Measurements of submitted presentations, without claiming display feedback.
#[derive(Clone, Copy, Debug)]
pub struct RunReport {
    /// Number of successful presenter calls, not proof of compositor display.
    pub frames_presented: u64,
    /// Measured wall-clock duration.
    pub elapsed: Duration,
    /// Reason the loop stopped.
    pub reason: StopReason,
}

/// Native integration failures retain the failing stage in their message.
#[derive(Debug, thiserror::Error)]
pub enum PlatformError {
    /// Options were rejected before opening a native surface.
    #[error("invalid presentation options: {0}")]
    InvalidOptions(&'static str),
    /// Wayland setup or presentation failed.
    #[cfg(target_os = "linux")]
    #[error("Wayland {stage}: {message}")]
    Wayland {
        /// Failing operation.
        stage: &'static str,
        /// Underlying diagnostic.
        message: String,
    },
    /// The Wayland socket was unavailable or its connection was lost.
    #[error("Wayland {stage}: {message}")]
    WaylandCompositorLost {
        /// Failing operation.
        stage: &'static str,
        /// Underlying diagnostic.
        message: String,
    },
    /// GNOME cannot show the background: too old, or the extension is absent
    /// (decision `platform/gnome-desktop-window-and-extension`).
    #[cfg(target_os = "linux")]
    #[error(transparent)]
    Gnome(#[from] crate::GnomeRefusal),
    /// The X server lacks a required extension, refused a request or
    /// disconnected; `stage` names the failing operation (decision `platform/x11-wayland-one-binary-runtime-choice`).
    #[cfg(target_os = "linux")]
    #[error("X11 {stage}: {message}")]
    X11 {
        /// Failing operation.
        stage: &'static str,
        /// Underlying diagnostic.
        message: String,
    },
    /// A specifically requested output was not found.
    #[error("output {0:?} is not available")]
    OutputUnavailable(String),
    /// A logical size or scale would exceed the finite presentation limit.
    #[error("surface geometry is outside the supported 1..=16384 pixel extent")]
    Geometry,
    /// The renderer rejected initialization, resize, or presentation.
    #[error("presenter {stage}: {message}")]
    Presenter {
        /// Failing operation.
        stage: &'static str,
        /// Underlying diagnostic.
        message: String,
    },
    /// Presentation failed and its owned source also failed during teardown.
    #[error("{primary}; additionally, presenter shutdown: {cleanup}")]
    Cleanup {
        /// Original failure, retained as the primary error source.
        #[source]
        primary: Box<PlatformError>,
        /// Secondary teardown failure.
        cleanup: String,
    },
    /// AppKit refused an operation or a precondition (main thread, macOS 14
    /// display link) is missing; `stage` names the failing operation
    /// (decision `platform/macos-backend-cfg-modules`).
    #[cfg(target_os = "macos")]
    #[error("AppKit {stage}: {message}")]
    AppKit {
        /// Failing operation.
        stage: &'static str,
        /// Underlying diagnostic.
        message: String,
    },
    /// No presentation backend for this OS (decision `platform/cfg-module-boundary`).
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    #[error("presentation: no platform backend for this OS")]
    Unsupported,
}

pub(crate) fn presenter(stage: &'static str, error: impl std::fmt::Display) -> PlatformError {
    PlatformError::Presenter {
        stage,
        message: error.to_string(),
    }
}

/// Stops and drops an owned presenter before its factory is invoked again.
///
/// This is also the production output-removal and final-retirement path.
/// # Errors
/// Propagates fallible source shutdown; callers must not recreate after failure.
pub fn retire_presenter<R: Presenter>(renderer: &mut Option<R>) -> Result<(), PlatformError> {
    let Some(mut retired) = renderer.take() else {
        return Ok(());
    };
    retired
        .shutdown()
        .map_err(|error| presenter("shutdown", error))
}

/// Factory ownership result; only a confirmed pre-source stale surface can retry.
#[derive(Debug)]
pub enum FactoryError<E> {
    /// Content, policy, device creation or unconfirmed cleanup failure.
    Fatal(E),
    /// No source was consumed and every already-launched source retired successfully.
    /// Platform must additionally confirm close/removal of this exact surface/output attempt.
    CleanSurfaceCancelled(E),
}
impl<E: std::fmt::Display> std::fmt::Display for FactoryError<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Fatal(error) | Self::CleanSurfaceCancelled(error) => error.fmt(f),
        }
    }
}
impl<E: Error + 'static> Error for FactoryError<E> {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(match self {
            Self::Fatal(error) | Self::CleanSurfaceCancelled(error) => error,
        })
    }
}
impl<E> From<E> for FactoryError<E> {
    fn from(error: E) -> Self {
        Self::Fatal(error)
    }
}
#[derive(Debug, PartialEq, Eq)]
enum FactoryOutcome {
    Installed,
    WaitForOutput,
}
fn initialize_presenter<R, E: std::fmt::Display>(
    renderer: &mut Option<R>,
    factory: impl FnOnce() -> Result<R, FactoryError<E>>,
    on_clean_surface: impl FnOnce(PlatformError) -> Result<FactoryOutcome, PlatformError>,
) -> Result<FactoryOutcome, PlatformError> {
    match factory() {
        Ok(prepared) => {
            *renderer = Some(prepared);
            Ok(FactoryOutcome::Installed)
        }
        Err(FactoryError::CleanSurfaceCancelled(error)) => {
            on_clean_surface(presenter("initialize", error))
        }
        Err(FactoryError::Fatal(error)) => Err(presenter("initialize", error)),
    }
}

/// What a clean pre-source surface cancel leads to, in every backend.
#[derive(Debug, PartialEq, Eq)]
enum CleanCancelAction {
    /// The factory error is final.
    Fail,
    /// Keep the error and wait for the close/removal of this surface and output.
    AwaitConfirmation,
}

/// Only a worker that recovers closed backgrounds and whose surface sits on a
/// known output can wait for that output's removal; everything else fails at once.
fn clean_cancel_action(recover_close: bool, output_selected: bool) -> CleanCancelAction {
    if recover_close && output_selected {
        CleanCancelAction::AwaitConfirmation
    } else {
        CleanCancelAction::Fail
    }
}

/// Retires the presenter before its native surface goes away and forgets the
/// frame spacing it was told: the next presenter learns it anew, even if unchanged.
fn detach_presenter<R: Presenter>(
    renderer: &mut Option<R>,
    notified_interval: &mut Option<Duration>,
) -> Result<(), PlatformError> {
    retire_presenter(renderer)?;
    *notified_interval = None;
    Ok(())
}

pub(crate) fn finish_presenter<R: Presenter, T>(
    renderer: &mut Option<R>,
    result: Result<T, PlatformError>,
) -> Result<T, PlatformError> {
    if let Some(renderer) = renderer.as_mut() {
        renderer.final_retirement();
    }
    match (result, retire_presenter(renderer)) {
        (result, Ok(())) => result,
        (Ok(_), Err(cleanup)) => Err(cleanup),
        (Err(primary), Err(cleanup)) => Err(PlatformError::Cleanup {
            primary: Box::new(primary),
            cleanup: cleanup.to_string(),
        }),
    }
}

/// Runs one surface until its optional deadline, cancellation, or compositor close.
/// Continuous backgrounds retain this connection while their named output is absent.
///
/// The factory receives an owned native lease after the first configure. It must
/// return a presenter owning its GPU surface. The presenter is dropped before the
/// platform releases the native role. The factory may run again after reconnection.
/// Factory errors remain fatal except an explicitly clean pre-source surface cancel
/// followed by confirmed close/removal of the same surface/output lifetime.
/// Confirmation waits at most one second with cancellable bounded dispatch.
/// Cleanup errors never retry.
/// No keyboard objects are bound. Pointer objects require explicit SurfaceLocal policy.
/// `WLR_DESKTOP_TRACE` enables bounded event-loop diagnostics after setup succeeds;
/// setup failures are outside that trace scope. It does not change scheduling.
///
/// # Errors
/// Rejects invalid options, missing bounded-mode output/protocols, invalid geometry, disconnect,
/// or renderer failures. A deadline before initial configure is an explicit error.
pub fn run<R, E>(
    options: RunOptions,
    factory: impl FnMut(Arc<NativeTarget>, SurfaceSize) -> Result<R, FactoryError<E>>,
) -> Result<RunReport, PlatformError>
where
    R: Presenter,
    E: Error + Send + Sync + 'static,
{
    run_inner(options, factory, None)
}

#[cfg(target_os = "linux")]
/// Runs the same lifecycle with optional host-owned bounded measurement evidence.
/// The clock provider must return real CLOCK_MONOTONIC readings and their kernel domain.
/// Measurement failure never requests product shutdown or replaces product errors.
/// # Errors
/// Returns the same lifecycle and cleanup errors as run.
pub fn run_with_measurement<R, E>(
    options: RunOptions,
    factory: impl FnMut(Arc<NativeTarget>, SurfaceSize) -> Result<R, FactoryError<E>>,
    measurement: &mut MeasurementSession,
    clock: &mut dyn FnMut() -> Result<MonotonicStamp, Fault>,
) -> Result<RunReport, PlatformError>
where
    R: Presenter,
    E: Error + Send + Sync + 'static,
{
    if measurement.run_started {
        measurement.probe.invalidate(Fault::RequestOrder);
    }
    measurement.run_started = true;
    measurement.retirement_confirmed = false;
    let result = run_inner(
        options,
        factory,
        Some(MeasurementRun {
            session: measurement,
            clock,
        }),
    );
    // run_inner has finished fallible presenter shutdown and dropped its native owners.
    measurement.retirement_confirmed = result.is_ok();
    result
}

#[cfg(target_os = "linux")]
#[path = "platform_wayland.rs"]
mod wayland;
#[cfg(target_os = "linux")]
#[path = "platform_x11.rs"]
mod x11;

/// Both backends live in one Linux binary, so the choice is made here at run
/// time (decision `platform/x11-wayland-one-binary-runtime-choice`), never by `#[cfg]`. Wayland keeps priority: an X11
/// session is used only without any Wayland display in the environment.
#[cfg(target_os = "linux")]
fn run_inner<R, E>(
    options: RunOptions,
    factory: impl FnMut(Arc<NativeTarget>, SurfaceSize) -> Result<R, FactoryError<E>>,
    measurement: Option<MeasurementRun<'_>>,
) -> Result<RunReport, PlatformError>
where
    R: Presenter,
    E: Error + Send + Sync + 'static,
{
    match crate::backend::Backend::from_env() {
        crate::backend::Backend::Wayland => wayland::run_inner(options, factory, measurement),
        crate::backend::Backend::X11 => x11::run_inner(options, factory, measurement),
    }
}

#[cfg(target_os = "macos")]
#[path = "platform_macos.rs"]
mod macos;

/// The AppKit backend (decision `platform/macos-backend-cfg-modules`); measured runs are Linux-only
/// (decision `platform/measured-runs-wayland-only`).
#[cfg(target_os = "macos")]
fn run_inner<R, E>(
    options: RunOptions,
    factory: impl FnMut(Arc<NativeTarget>, SurfaceSize) -> Result<R, FactoryError<E>>,
    _measurement: Option<std::convert::Infallible>,
) -> Result<RunReport, PlatformError>
where
    R: Presenter,
    E: Error + Send + Sync + 'static,
{
    macos::run_inner(options, factory)
}

/// No presentation backend for this OS: options are still validated, then
/// Unsupported before any factory call (decision `platform/cfg-module-boundary`).
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn run_inner<R, E>(
    options: RunOptions,
    _factory: impl FnMut(Arc<NativeTarget>, SurfaceSize) -> Result<R, FactoryError<E>>,
    _measurement: Option<std::convert::Infallible>,
) -> Result<RunReport, PlatformError>
where
    R: Presenter,
    E: Error + Send + Sync + 'static,
{
    validate_options(&options)?;
    Err(PlatformError::Unsupported)
}

fn runnable_frame<R: Presenter>(renderer: &R, visible: bool) -> bool {
    visible && renderer.presentation_allowed() && renderer.frame_pending()
}

// Frame policy shared by the Wayland loop and the synthetic `sim` loop. Each
// helper is one verbatim step of `run_inner`; native protocol work stays there.

/// Pacing from the output refresh: whole refreshes `n - 1/2` periods apart
/// with the n-period present floor, or an exact cap on an absolute grid
/// (decisions `power/frame-callback-at-deadline`,
/// `power/cap-divisor-upper-bound-floor`, `power/cap-exact-average`), under the
/// host cap `cap` (decision `power/reduce-is-display-cap`). Wayland, AppKit
/// (its display link plays the frame callback) and the sim use it.
pub(crate) fn apply_rate(
    schedule: &mut Schedule,
    options: &RunOptions,
    refresh_mhz: Option<u32>,
    cap: Option<u32>,
) {
    schedule.set_period(crate::schedule::refresh_period(refresh_mhz));
    schedule.set_pacing(crate::schedule::pacing(
        options.max_fps,
        options.fps_mode,
        refresh_mhz,
        cap,
    ));
}

/// Drops the presenter's wake registration (`remove` unregisters it from the
/// event loop); nothing durable waits on it any more.
pub(crate) fn forget_presenter_wake<T>(
    registration: &mut Option<T>,
    remove: impl FnOnce(T),
    schedule: &mut Schedule,
    presenter_wake: &mut bool,
) {
    if let Some(token) = registration.take() {
        remove(token);
    }
    schedule.durable_receipt_wake = false;
    *presenter_wake = false;
}

/// After this lifetime's wake source is registered, only a presenter that
/// explicitly guarantees native receipts on it gets the 100ms Pending health
/// fallback; one with a generic notifier keeps the 4ms poll.
pub(crate) fn admit_receipt_wake<R: Presenter>(renderer: Option<&mut R>, schedule: &mut Schedule) {
    schedule.durable_receipt_wake = renderer.is_some_and(Presenter::native_receipt_wake_registered);
}

/// Applies the presenter's early-preparation choice and a queued native receipt.
pub(crate) fn prepare_attempt<R: Presenter>(
    renderer: Option<&mut R>,
    schedule: &mut Schedule,
    presenter_wake: bool,
) {
    let Some(renderer) = renderer else {
        schedule.early_preparation = false;
        return;
    };
    schedule.early_preparation = renderer.submission_deadline(schedule.next_frame);
    if presenter_wake && renderer.submission_receipt_ready() {
        schedule.receipt_ready(Instant::now());
    }
}

/// Whether one present attempt is due now on a visible, unfenced surface.
pub(crate) fn attempt_due<R: Presenter>(
    renderer: &R,
    schedule: &Schedule,
    visible: bool,
    now: Instant,
) -> bool {
    visible && runnable_frame(renderer, true) && schedule.ready(now)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AttemptCompletion {
    /// Actual submission: request a frame callback and count the frame.
    Presented,
    /// Retry by schedule without a callback request.
    Retry,
    /// The native surface was lost; no schedule change.
    SurfaceLost,
}

/// Charges one attempt's outcome to the schedule using the actual native anchor.
pub(crate) fn complete_attempt<R: Presenter>(
    renderer: &R,
    schedule: &mut Schedule,
    outcome: PresentOutcome,
    present_started: Instant,
) -> AttemptCompletion {
    if outcome == PresentOutcome::SurfaceLost {
        return AttemptCompletion::SurfaceLost;
    }
    let returned = Instant::now();
    let presented = outcome == PresentOutcome::Presented;
    let native_commit = presented.then(|| renderer.last_submission_time()).flatten();
    let (started, completed) = match schedule.commit_deadline() {
        Some(deadline) if presented && schedule.holds_commit() => {
            // The hold ended at the deadline, or at once for a frame ready later.
            // The native present took the rest. A presenter that omitted its
            // stamps counts as released and committed on return.
            let commit = native_commit.unwrap_or(returned);
            let ready = renderer.last_ready_time().unwrap_or(commit);
            (ready.max(deadline).min(commit), commit)
        }
        _ => (native_commit.unwrap_or(present_started), returned),
    };
    if schedule.completed(started, completed, outcome) {
        AttemptCompletion::Presented
    } else {
        AttemptCompletion::Retry
    }
}

pub(crate) struct LoopWait {
    /// `None`: nothing is due, the loop sleeps until an event.
    pub(crate) wait: Option<Duration>,
    pub(crate) allowed: bool,
    pub(crate) at: Instant,
}

/// Dispatch sleep until the earliest run/source/presentation deadline or extra
/// loop-owned deadline (pending initialization, close retry,
/// frame-rate report); `None` when none is set.
pub(crate) fn loop_wait<R: Presenter>(
    renderer: Option<&R>,
    schedule: &Schedule,
    deadline: Option<Instant>,
    visible: bool,
    extra: impl IntoIterator<Item = Option<Instant>>,
) -> LoopWait {
    let mut remaining = dispatch_timeout(
        deadline,
        Instant::now(),
        renderer.and_then(Presenter::update_interval),
    );
    remaining = source_service_wait(
        remaining,
        renderer.and_then(Presenter::source_service_deadline),
        Instant::now(),
    );
    for extra in extra.into_iter().flatten() {
        remaining = earliest(remaining, extra.saturating_duration_since(Instant::now()));
    }
    let allowed = renderer.is_some_and(|renderer| runnable_frame(renderer, visible));
    let at = Instant::now();
    LoopWait {
        wait: presentation_wait(schedule, allowed, at, remaining),
        allowed,
        at,
    }
}

/// The shorter of an optional sleep bound and `limit`.
fn earliest(remaining: Option<Duration>, limit: Duration) -> Option<Duration> {
    Some(remaining.map_or(limit, |remaining| remaining.min(limit)))
}

fn source_service_wait(
    remaining: Option<Duration>,
    deadline: Option<Instant>,
    now: Instant,
) -> Option<Duration> {
    deadline.map_or(remaining, |deadline| {
        earliest(remaining, deadline.saturating_duration_since(now))
    })
}

// A due frame must not turn a prepared, unactivated surface into a busy loop.
fn presentation_wait(
    schedule: &Schedule,
    allowed: bool,
    now: Instant,
    remaining: Option<Duration>,
) -> Option<Duration> {
    if allowed && schedule.permission {
        Some(schedule.wait(now, remaining.unwrap_or(Duration::MAX)))
    } else {
        remaining
    }
}

/// The run deadline and the presenter's polling interval; no other bound.
fn dispatch_timeout(
    deadline: Option<Instant>,
    now: Instant,
    source_interval: Option<Duration>,
) -> Option<Duration> {
    let run = deadline.map(|deadline| deadline.saturating_duration_since(now));
    run.into_iter().chain(source_interval).min()
}

fn deliver_surface_input<R: Presenter>(
    input: &mut SurfaceInputState,
    renderer: Option<&mut R>,
    stop: &StopToken,
) -> Result<(), PlatformError> {
    let Some(renderer) = renderer else {
        return Ok(());
    };
    while !stop.is_stopped() {
        let Some(event) = input.pop() else {
            break;
        };
        renderer
            .surface_input(event)
            .map_err(|error| presenter("surface input", error))?;
    }
    Ok(())
}

pub(crate) fn validate_options(options: &RunOptions) -> Result<(), PlatformError> {
    if options.duration.is_some_and(|duration| duration.is_zero()) {
        return Err(PlatformError::InvalidOptions("duration must be nonzero"));
    }
    if options.duration.is_none() && !matches!(options.mode, OutputMode::Background { .. }) {
        return Err(PlatformError::InvalidOptions(
            "continuous mode requires a background surface",
        ));
    }
    if !(1..=240).contains(&options.max_fps) {
        return Err(PlatformError::InvalidOptions(
            "maximum FPS must be within 1..=240",
        ));
    }
    if let OutputMode::Preview { width, height } = options.mode {
        physical_size((width, height), 120)?;
    }
    Ok(())
}

pub(crate) fn physical_size(
    logical: (u32, u32),
    scale120: u32,
) -> Result<PhysicalSize, PlatformError> {
    let scale = |dimension: u32| {
        let pixels = (u64::from(dimension) * u64::from(scale120) + 60) / 120;
        if dimension == 0 || dimension > 16384 || !(1..=16384).contains(&pixels) {
            Err(PlatformError::Geometry)
        } else {
            Ok(pixels as u32)
        }
    };
    Ok(PhysicalSize {
        width: scale(logical.0)?,
        height: scale(logical.1)?,
    })
}

#[cfg(test)]
mod tests {
    use super::wayland::{
        clean_surface_confirmation, close_retry_ready, surface_accepts_configure,
        trace_cleanup_failed,
    };
    use super::*;
    use crate::schedule::Backend;
    use crate::visual::VisualLifecycle;

    struct FailingShutdown;
    impl Presenter for FailingShutdown {
        type Error = std::io::Error;
        fn resize(&mut self, _: SurfaceSize) -> Result<(), Self::Error> {
            Ok(())
        }
        fn present(&mut self, _: Duration) -> Result<PresentOutcome, Self::Error> {
            Err(std::io::Error::other("primary render failure"))
        }
        fn shutdown(&mut self) -> Result<(), Self::Error> {
            Err(std::io::Error::other("decoder reap failed"))
        }
        fn update(&mut self, _: Duration) -> Result<(), Self::Error> {
            Err(std::io::Error::other("primary source update failure"))
        }
    }
    #[test]
    fn only_an_explicit_native_receipt_contract_slows_pending_polling() {
        struct Native;
        impl Presenter for Native {
            type Error = std::io::Error;
            fn resize(&mut self, _: SurfaceSize) -> Result<(), Self::Error> {
                Ok(())
            }
            fn present(&mut self, _: Duration) -> Result<PresentOutcome, Self::Error> {
                Ok(PresentOutcome::Pending)
            }
            fn native_receipt_wake_registered(&mut self) -> bool {
                true
            }
        }
        let now = Instant::now();
        let pending_poll = |admit: &dyn Fn(&mut Schedule)| {
            let mut schedule = Schedule::new(now, 60, Backend::Feedback);
            // A previous lifetime's opt-in never carries over.
            schedule.durable_receipt_wake = true;
            admit(&mut schedule);
            schedule.completed(now, now, PresentOutcome::Pending);
            schedule.wait(now, Duration::from_secs(1))
        };
        let fast = Duration::from_millis(4);
        assert_eq!(
            pending_poll(&|schedule| admit_receipt_wake(Some(&mut FailingShutdown), schedule)),
            fast,
            "a presenter with only a registered wake source keeps the 4ms poll"
        );
        assert_eq!(
            pending_poll(&|schedule| admit_receipt_wake(None::<&mut Native>, schedule)),
            fast
        );
        assert_eq!(
            pending_poll(&|schedule| admit_receipt_wake(Some(&mut Native), schedule)),
            Duration::from_millis(100)
        );
    }

    #[test]
    fn local_source_deadline_defaults_none_and_never_grants_frame_permission() {
        let now = Instant::now();
        assert_eq!(FailingShutdown.source_service_deadline(), None);
        assert_eq!(FailingShutdown.update_interval(), None);
        let remaining = Some(Duration::from_millis(100));
        assert_eq!(source_service_wait(remaining, None, now), remaining);
        assert_eq!(
            source_service_wait(None, None, now),
            None,
            "no deadline, no bound"
        );
        let due = now + Duration::from_millis(4);
        assert_eq!(
            source_service_wait(None, Some(due), now),
            Some(Duration::from_millis(4))
        );
        let wait = source_service_wait(remaining, Some(due), now);
        assert_eq!(wait, Some(Duration::from_millis(4)));
        let mut schedule = Schedule::new(now, 60, Backend::Feedback);
        schedule.permission = false;
        let cap = schedule.next_frame;
        assert_eq!(presentation_wait(&schedule, false, now, wait), wait);
        assert_eq!(schedule.next_frame, cap);
        assert!(!schedule.permission);
        assert!(!schedule.ready(now));
        assert_eq!(
            source_service_wait(remaining, Some(due), due),
            Some(Duration::ZERO)
        );
        assert_eq!(
            source_service_wait(Some(Duration::from_millis(2)), Some(due), now),
            Some(Duration::from_millis(2)),
            "run/visual/other earlier deadlines remain earlier"
        );
    }

    #[test]
    fn desktop_trace_distinguishes_run_failure_from_cleanup_failure() {
        let mut renderer: Option<FailingShutdown> = None;
        let primary = finish_presenter::<_, ()>(
            &mut renderer,
            Err(presenter("frame", "primary render failure")),
        );
        assert!(primary.is_err());
        assert!(!trace_cleanup_failed(true, &primary));

        let mut renderer = Some(FailingShutdown);
        let shutdown = finish_presenter(&mut renderer, Ok(()));
        assert!(trace_cleanup_failed(false, &shutdown));
        assert!(renderer.is_none());

        let mut renderer = Some(FailingShutdown);
        let both = finish_presenter::<_, ()>(
            &mut renderer,
            Err(presenter("update", "primary update failure")),
        );
        assert!(trace_cleanup_failed(true, &both));
        assert!(matches!(both, Err(PlatformError::Cleanup { .. })));
        assert!(renderer.is_none());

        assert!(!trace_cleanup_failed(false, &Ok(())));
    }

    struct InputPresenter {
        received: Vec<SurfaceInputEvent>,
    }
    impl Presenter for InputPresenter {
        type Error = std::io::Error;
        fn resize(&mut self, _: SurfaceSize) -> Result<(), Self::Error> {
            Ok(())
        }
        fn presentation_allowed(&self) -> bool {
            false
        }
        fn present(&mut self, _: Duration) -> Result<PresentOutcome, Self::Error> {
            panic!("input delivery must not present")
        }
        fn surface_input(&mut self, event: SurfaceInputEvent) -> Result<(), Self::Error> {
            self.received.push(event);
            Ok(())
        }
    }
    #[test]
    fn pointer_delivery_is_independent_of_presentation_gate_and_honors_stop() {
        let mut input = SurfaceInputState::new(PointerPolicy::SurfaceLocal);
        input.new_target().unwrap();
        input
            .set_geometry(SurfaceSize {
                physical: PhysicalSize {
                    width: 876,
                    height: 629,
                },
                css_size: [701, 503],
                scale120: 150,
            })
            .unwrap();
        assert!(input.select_seat(7));
        input.enter(7, [700.5, 502.25]);
        let mut renderer = InputPresenter {
            received: Vec::new(),
        };
        let stopped = StopToken::default();
        stopped.stop();
        deliver_surface_input(&mut input, Some(&mut renderer), &stopped).unwrap();
        assert!(
            renderer.received.is_empty(),
            "Stop takes priority over queued input"
        );
        let active = StopToken::default();
        deliver_surface_input(&mut input, Some(&mut renderer), &active).unwrap();
        assert_eq!(renderer.received.len(), 2);
        assert!(matches!(
            renderer.received[0],
            SurfaceInputEvent::Geometry(_)
        ));
        assert!(matches!(
            renderer.received[1],
            SurfaceInputEvent::Pointer(_)
        ));
    }

    struct SubmissionPresenter {
        allowed: bool,
        request: bool,
        confirm_on_update: bool,
        consumed: usize,
        frames: usize,
        outcome: PresentOutcome,
    }
    impl Presenter for SubmissionPresenter {
        type Error = std::io::Error;
        fn resize(&mut self, _: SurfaceSize) -> Result<(), Self::Error> {
            Ok(())
        }
        fn presentation_allowed(&self) -> bool {
            self.allowed
        }
        fn take_submission_request(&mut self) -> bool {
            let requested = std::mem::take(&mut self.request);
            self.consumed += usize::from(requested);
            requested
        }
        fn update(&mut self, _: Duration) -> Result<(), Self::Error> {
            if std::mem::take(&mut self.confirm_on_update) {
                self.request = true;
            }
            Ok(())
        }
        fn present(&mut self, _: Duration) -> Result<PresentOutcome, Self::Error> {
            self.frames += usize::from(self.outcome == PresentOutcome::Presented);
            Ok(self.outcome)
        }
    }

    #[test]
    fn unheld_synchronous_present_keeps_start_to_start_cap() {
        let interval = Duration::from_secs_f64(1.0 / 30.0);
        let work = Duration::from_millis(8);
        // Backdate the attempt to model completed presenter work without sleeping.
        let started = Instant::now() - work;
        let mut schedule = Schedule::new(started, 30, Backend::Timer);
        schedule.set_pacing(crate::schedule::pacing(30, FpsMode::Cap, None, None));
        let mut renderer = SubmissionPresenter {
            allowed: true,
            request: false,
            confirm_on_update: false,
            consumed: 0,
            frames: 0,
            outcome: PresentOutcome::Presented,
        };

        assert_eq!(schedule.commit_deadline(), None);
        prepare_attempt(Some(&mut renderer), &mut schedule, false);
        assert!(attempt_due(&renderer, &schedule, true, started));
        let outcome = renderer.present(Duration::ZERO).unwrap();
        assert_eq!(renderer.last_submission_time(), None);
        assert_eq!(
            complete_attempt(&renderer, &mut schedule, outcome, started),
            AttemptCompletion::Presented,
        );
        schedule.permission = true; // X11 restores permission immediately.

        let next = started + interval;
        assert_eq!(
            schedule.next_frame, next,
            "present work is inside the interval"
        );
        assert!(!attempt_due(
            &renderer,
            &schedule,
            true,
            next - Duration::from_nanos(1)
        ));
        assert!(attempt_due(&renderer, &schedule, true, next));
    }

    /// A held frame whose native present blocked before the commit.
    struct BlockingPresenter {
        ready: Instant,
        committed: Instant,
    }
    impl Presenter for BlockingPresenter {
        type Error = std::io::Error;
        fn resize(&mut self, _: SurfaceSize) -> Result<(), Self::Error> {
            Ok(())
        }
        fn present(&mut self, _: Duration) -> Result<PresentOutcome, Self::Error> {
            Ok(PresentOutcome::Presented)
        }
        fn last_ready_time(&self) -> Option<Instant> {
            Some(self.ready)
        }
        fn last_submission_time(&self) -> Option<Instant> {
            Some(self.committed)
        }
    }

    #[test]
    fn held_present_that_blocks_keeps_the_commit_interval() {
        let refresh_mhz = Some(180_000);
        let period = crate::schedule::refresh_period(refresh_mhz).unwrap();
        let blocked = Duration::from_millis(5);
        // Far enough back that every commit precedes the return stamp.
        let start = Instant::now() - Duration::from_secs(1);
        let mut schedule = Schedule::new(start, 60, Backend::Feedback);
        schedule.set_period(Some(period));
        schedule.set_pacing(crate::schedule::pacing(60, FpsMode::Cap, refresh_mhz, None));
        schedule.held_commit = true;
        let mut commits = Vec::new();
        for _ in 0..20 {
            let release = schedule.commit_deadline().unwrap();
            let renderer = BlockingPresenter {
                ready: release - Duration::from_millis(1),
                committed: release + blocked,
            };
            assert_eq!(
                complete_attempt(&renderer, &mut schedule, PresentOutcome::Presented, release),
                AttemptCompletion::Presented,
            );
            commits.push(renderer.committed);
        }
        for pair in commits[10..].windows(2) {
            assert_eq!(pair[1] - pair[0], period * 3);
        }
    }

    #[test]
    fn one_shot_submission_survives_closed_gate_without_callback_or_rate_bypass() {
        for fps in [20, 240] {
            let started = Instant::now();
            let interval = Duration::from_secs_f64(1.0 / f64::from(fps));
            let mut schedule = Schedule::new(started, fps, Backend::Feedback);
            let mut renderer = SubmissionPresenter {
                allowed: true,
                request: false,
                confirm_on_update: false,
                consumed: 0,
                frames: 0,
                outcome: PresentOutcome::Presented,
            };
            assert!(schedule.ready(started));
            let outcome = renderer.present(Duration::ZERO).unwrap();
            schedule.completed(started, started, outcome);
            // No compositor callback follows this first submission.
            admit_submission_request(&mut renderer, &mut schedule, false);
            assert!(!schedule.ready(started + Duration::from_secs(1)));

            renderer.allowed = false;
            renderer.confirm_on_update = true;
            renderer.update(Duration::from_millis(1)).unwrap();
            admit_submission_request(&mut renderer, &mut schedule, false);
            assert!(
                renderer.request,
                "closed presentation gate retains confirmation"
            );
            assert_eq!(renderer.consumed, 0);
            renderer.allowed = true;
            admit_submission_request(&mut renderer, &mut schedule, true);
            assert!(
                renderer.request,
                "closed surface must not consume confirmation"
            );
            assert_eq!(renderer.frames, 1, "a request is not a presentation");

            admit_submission_request(&mut renderer, &mut schedule, false);
            assert_eq!(renderer.consumed, 1);
            assert!(!renderer.request);
            assert!(!schedule.ready(started + interval - Duration::from_nanos(1)));
            assert!(schedule.ready(started + interval));
            // Repeated confirmations coalesce into the same permission, never a queue.
            renderer.confirm_on_update = true;
            renderer.update(interval).unwrap();
            admit_submission_request(&mut renderer, &mut schedule, false);
            assert_eq!(schedule.next_frame, started + interval);
            let outcome = renderer.present(interval).unwrap();
            schedule.completed(started + interval, started + interval, outcome);
            admit_submission_request(&mut renderer, &mut schedule, false);
            assert!(!schedule.ready(started + Duration::from_secs(2)));
            assert_eq!(renderer.frames, 2, "one fresh submission, no queued burst");

            renderer.confirm_on_update = true;
            renderer.update(interval * 2).unwrap();
            admit_submission_request(&mut renderer, &mut schedule, false);
            renderer.outcome = PresentOutcome::Skipped;
            let attempt = started + interval * 2;
            assert!(schedule.ready(attempt));
            let outcome = renderer.present(interval * 2).unwrap();
            let completed = attempt + Duration::from_millis(7);
            assert!(!schedule.completed(attempt, completed, outcome));
            let retry = completed + interval.max(Duration::from_millis(16));
            renderer.confirm_on_update = true;
            renderer.update(interval * 2).unwrap();
            admit_submission_request(&mut renderer, &mut schedule, false);
            assert_eq!(
                schedule.next_frame, retry,
                "request retains Skipped backoff"
            );
            assert!(!schedule.ready(retry - Duration::from_nanos(1)));
            assert!(schedule.ready(retry));
            assert_eq!(renderer.frames, 2, "Skipped did not submit a frame");
        }
    }

    #[test]
    fn closed_presentation_gate_waits_and_reopens_without_losing_permission() {
        let started = Instant::now();
        let mut schedule = Schedule::new(started, 30, Backend::Feedback);
        let remaining = Some(Duration::from_millis(100));
        let activation = started + Duration::from_secs(2);
        assert_eq!(
            presentation_wait(&schedule, false, activation, remaining),
            remaining
        );
        assert!(
            schedule.ready(activation),
            "closed gate must preserve frame permission"
        );
        assert_eq!(
            presentation_wait(&schedule, true, activation, remaining),
            Some(Duration::ZERO)
        );
        assert_eq!(
            presentation_wait(&schedule, true, activation, None),
            Some(Duration::ZERO),
            "a due frame bounds an otherwise unbounded sleep"
        );
        schedule.completed(activation, activation, PresentOutcome::Skipped);
        assert_eq!(
            presentation_wait(&schedule, false, activation, remaining),
            remaining
        );
        assert!(
            presentation_wait(&schedule, true, activation, remaining) > Some(Duration::ZERO),
            "activation must preserve failed-acquisition backoff"
        );
        assert!(schedule.ready(activation + Duration::from_millis(100)));
    }

    #[test]
    fn audio_dispatch_caps_are_independent_of_frame_permission_and_honor_deadlines() {
        let now = Instant::now();
        assert_eq!(dispatch_timeout(None, now, None), None, "no ceiling");
        assert_eq!(
            dispatch_timeout(None, now, Some(Duration::from_millis(34))),
            Some(Duration::from_millis(34))
        );
        assert_eq!(
            dispatch_timeout(None, now, Some(Duration::from_secs(5))),
            Some(Duration::from_secs(5)),
            "a long interval is kept, not cut to a ceiling"
        );
        assert_eq!(
            dispatch_timeout(Some(now + Duration::from_secs(7)), now, None),
            Some(Duration::from_secs(7))
        );
        assert_eq!(
            dispatch_timeout(
                Some(now + Duration::from_millis(3)),
                now,
                Some(Duration::from_millis(8))
            ),
            Some(Duration::from_millis(3))
        );
        assert_eq!(
            dispatch_timeout(
                Some(now + Duration::from_millis(12)),
                now,
                Some(Duration::from_millis(34))
            ),
            Some(Duration::from_millis(12))
        );
        assert_eq!(
            dispatch_timeout(Some(now), now, Some(Duration::from_millis(34))),
            Some(Duration::ZERO)
        );
    }
    #[test]
    fn layer_close_before_registry_remove_waits_then_admits_only_new_generation() {
        let now = Instant::now();
        let mut retry = None;
        assert!(!close_retry_ready(&mut retry, now));
        let original_deadline = retry;
        // Close before global_remove is authoritative for this exact lifetime.
        assert!(clean_surface_confirmation(true, true, true, false));
        assert!(!surface_accepts_configure(true, false));
        // Duplicate close/configure storms cannot restart the timer or retry.
        for millis in [0, 10, 100, 250, 500, 999] {
            assert!(!close_retry_ready(
                &mut retry,
                now + Duration::from_millis(millis)
            ));
            assert_eq!(retry, original_deadline);
            assert!(!surface_accepts_configure(true, false));
        }
        assert!(close_retry_ready(&mut retry, now + Duration::from_secs(1)));
        // Existing clear_target/new_target path resets flags and advances the
        // visual generation; late close/removal from old proxies cannot confirm it.
        assert!(surface_accepts_configure(false, false));
        let mut visual = VisualLifecycle::new().unwrap();
        let size = SurfaceSize {
            physical: physical_size((16, 8), 120).unwrap(),
            css_size: [16, 8],
            scale120: 120,
        };
        visual.new_target().unwrap();
        let old = visual.geometry(size).unwrap().unwrap();
        visual.new_target().unwrap();
        let replacement = visual.geometry(size).unwrap().unwrap();
        assert_eq!(old.connection_generation, replacement.connection_generation);
        assert!(replacement.surface_generation > old.surface_generation);
        assert!(!clean_surface_confirmation(false, true, true, false));
        assert!(!clean_surface_confirmation(true, false, false, true));
        assert!(!surface_accepts_configure(false, true));
        retry = None;
        assert!(!close_retry_ready(&mut retry, now + Duration::from_secs(1)));
        assert!(!close_retry_ready(
            &mut retry,
            now + Duration::from_millis(1999)
        ));
        assert!(close_retry_ready(&mut retry, now + Duration::from_secs(2)));
    }

    #[test]
    fn clean_cancel_waits_only_when_recovering_a_surface_on_a_known_output() {
        use CleanCancelAction::{AwaitConfirmation, Fail};
        for (recover, output, action) in [
            (true, true, AwaitConfirmation),
            (true, false, Fail),
            (false, true, Fail),
            (false, false, Fail),
        ] {
            assert_eq!(
                clean_cancel_action(recover, output),
                action,
                "recover_layer_close={recover} output_selected={output}"
            );
        }
        // While waiting there is no renderer permission: the due schedule cannot
        // create zero waits.
        let now = Instant::now();
        let schedule = Schedule::new(now, 60, Backend::Feedback);
        for millis in [0, 100, 500, 900] {
            let at = now + Duration::from_millis(millis);
            let wait = presentation_wait(&schedule, false, at, dispatch_timeout(None, at, None));
            assert_eq!(wait, None);
        }
    }

    #[test]
    fn detach_presenter_retires_and_forgets_the_notified_spacing() {
        let mut renderer = Some(FailingShutdown);
        let mut notified = Some(Duration::from_millis(16));
        assert!(detach_presenter(&mut renderer, &mut notified).is_err());
        assert!(
            renderer.is_none(),
            "a failed shutdown still drops the presenter"
        );
        let mut renderer: Option<FailingShutdown> = None;
        detach_presenter(&mut renderer, &mut notified).unwrap();
        assert_eq!(notified, None, "the next presenter learns the spacing anew");
    }

    #[test]
    fn clean_surface_marker_reaches_the_decision_with_its_original_error() {
        let mut renderer: Option<FailingShutdown> = None;
        let mut decisions = 0;
        let result = initialize_presenter(
            &mut renderer,
            || {
                Err(FactoryError::CleanSurfaceCancelled(std::io::Error::other(
                    "original stale surface",
                )))
            },
            |error| {
                decisions += 1;
                Err(error)
            },
        );
        assert_eq!(decisions, 1);
        assert!(renderer.is_none());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("original stale surface")
        );
        for reason in [
            "content rejected",
            "native cleanup failed",
            "request_device failed",
        ] {
            let mut renderer: Option<FailingShutdown> = None;
            let mut confirmations = 0;
            let result = initialize_presenter(
                &mut renderer,
                || Err(FactoryError::Fatal(std::io::Error::other(reason))),
                |_| {
                    confirmations += 1;
                    Ok(FactoryOutcome::WaitForOutput)
                },
            );
            assert!(result.unwrap_err().to_string().contains(reason));
            assert_eq!(
                confirmations, 0,
                "fatal factory failure cannot enter removal/retry path"
            );
            assert!(renderer.is_none());
        }
    }
    #[test]
    fn factory_cleanup_failure_is_fatal_even_when_output_disappears_during_factory() {
        let mut renderer: Option<FailingShutdown> = None;
        let mut output_removed = false;
        let mut calls = 0;
        let result = initialize_presenter(
            &mut renderer,
            || {
                calls += 1;
                output_removed = true; // Registry removal concurrent with initialization.
                Err(FactoryError::Fatal(std::io::Error::other(
                    "CEF initialization; native retirement failed",
                )))
            },
            |_| Ok(FactoryOutcome::WaitForOutput),
        );
        assert!(output_removed);
        assert_eq!(calls, 1, "a failed factory must not be retried");
        assert!(renderer.is_none());
        let error = result.unwrap_err();
        assert!(matches!(
            error,
            PlatformError::Presenter {
                stage: "initialize",
                ..
            }
        ));
        assert!(error.to_string().contains("native retirement failed"));
    }
    #[test]
    fn explicit_retirement_reports_cleanup_failure_and_preserves_primary_error() {
        let mut renderer = Some(FailingShutdown);
        let error = finish_presenter(&mut renderer, Ok(())).unwrap_err();
        assert!(error.to_string().contains("decoder reap failed"));
        assert!(
            renderer.is_none(),
            "renderer retired even when shutdown failed"
        );
        let mut renderer = Some(FailingShutdown);
        let primary = renderer
            .as_mut()
            .unwrap()
            .present(Duration::ZERO)
            .unwrap_err();
        let error =
            finish_presenter::<_, ()>(&mut renderer, Err(presenter("frame", primary))).unwrap_err();
        let PlatformError::Cleanup { primary, cleanup } = &error else {
            panic!("both failures must survive")
        };
        assert!(primary.to_string().contains("primary render failure"));
        assert!(cleanup.contains("decoder reap failed"));
        assert!(error.to_string().contains("primary render failure"));
        assert!(renderer.is_none());
        let mut renderer = Some(FailingShutdown);
        let primary = renderer
            .as_mut()
            .unwrap()
            .update(Duration::ZERO)
            .unwrap_err();
        let error = finish_presenter::<_, ()>(&mut renderer, Err(presenter("update", primary)))
            .unwrap_err();
        assert!(error.to_string().contains("primary source update failure"));
        assert!(error.to_string().contains("decoder reap failed"));
        assert!(
            renderer.is_none(),
            "update failure also shuts down the owned source"
        );
    }

    #[test]
    fn final_retirement_precedes_shutdown_only_at_run_end() {
        struct RecordingPresenter<'a>(&'a mut Vec<&'static str>);

        impl Presenter for RecordingPresenter<'_> {
            type Error = std::convert::Infallible;

            fn resize(&mut self, _: SurfaceSize) -> Result<(), Self::Error> {
                Ok(())
            }

            fn present(&mut self, _: Duration) -> Result<PresentOutcome, Self::Error> {
                Ok(PresentOutcome::Skipped)
            }

            fn final_retirement(&mut self) {
                self.0.push("final_retirement");
            }

            fn shutdown(&mut self) -> Result<(), Self::Error> {
                self.0.push("shutdown");
                Ok(())
            }
        }

        for result in [Err(presenter("update", "source failed")), Ok(())] {
            let expected_ok = result.is_ok();
            let mut calls = Vec::new();
            let finished = finish_presenter(&mut Some(RecordingPresenter(&mut calls)), result);
            assert_eq!(finished.is_ok(), expected_ok);
            assert_eq!(calls, ["final_retirement", "shutdown"]);
        }

        let mut calls = Vec::new();
        let mut notified = Some(Duration::from_millis(16));
        detach_presenter(&mut Some(RecordingPresenter(&mut calls)), &mut notified).unwrap();
        assert_eq!(calls, ["shutdown"]);
    }

    #[test]
    fn fractional_output_uses_physical_pixels_once() {
        assert_eq!(
            physical_size((2304, 1440), 150).unwrap(),
            PhysicalSize {
                width: 2880,
                height: 1800
            }
        );
        assert_eq!(
            physical_size((2560, 1440), 120).unwrap(),
            PhysicalSize {
                width: 2560,
                height: 1440
            }
        );
    }

    #[test]
    fn invalid_geometry_rejected_before_native_allocation() {
        for (size, scale) in [
            ((0, 1), 120),
            ((1, 1), 0),
            ((u32::MAX, u32::MAX), u32::MAX),
            ((16384, 1), 240),
        ] {
            assert!(
                physical_size(size, scale).is_err(),
                "size {size:?}, scale {scale}"
            );
        }
    }

    #[derive(Default)]
    struct CountStopWake(std::sync::atomic::AtomicUsize);
    impl std::task::Wake for CountStopWake {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::AcqRel);
        }
        fn wake_by_ref(self: &Arc<Self>) {
            self.0.fetch_add(1, Ordering::AcqRel);
        }
    }
    #[test]
    fn surface_hold_answers_once_per_request_and_release_voids_it() {
        let hold = SurfaceHold::default();
        let woken = Arc::new(CountStopWake::default());
        let loop_woken = Arc::new(CountStopWake::default());
        let _loop = hold.register_loop_waker(Waker::from(Arc::clone(&loop_woken)));
        let count = |wake: &Arc<CountStopWake>| wake.0.load(Ordering::Acquire);

        hold.hold(Waker::from(Arc::clone(&woken)));
        assert!(hold.held());
        assert_eq!(
            (hold.receipt(), count(&woken), count(&loop_woken)),
            (None, 0, 1)
        );
        hold.confirm();
        hold.confirm();
        assert_eq!(hold.receipt(), Some(HoldReceipt::Withdrawn));
        assert_eq!(count(&woken), 1, "one receipt per request");
        // Already withdrawn: answered at once, the loop has nothing to do.
        hold.hold(Waker::from(Arc::clone(&woken)));
        assert_eq!((count(&woken), count(&loop_woken)), (2, 1));

        hold.release();
        assert!(!hold.held());
        assert_eq!((hold.receipt(), count(&loop_woken)), (None, 2));
        hold.confirm();
        assert_eq!(hold.receipt(), None, "a released hold is never confirmed");

        hold.hold(Waker::from(Arc::clone(&woken)));
        hold.refuse();
        assert!(!hold.held(), "a refused hold keeps the surface shown");
        assert_eq!(
            (hold.receipt(), count(&woken)),
            (Some(HoldReceipt::Unsupported), 3)
        );
        hold.release();
        assert_eq!(
            count(&loop_woken),
            3,
            "a refused hold has nothing to release"
        );
    }

    #[test]
    fn event_driven_stop_registration_is_single_owner_generation_safe_and_retires() {
        let stop = StopToken::default();
        let first = Arc::new(CountStopWake::default());
        let second = Arc::new(CountStopWake::default());
        let old = stop.register_waker(Waker::from(Arc::clone(&first)));
        let same = stop.register_waker(Waker::from(Arc::clone(&first)));
        assert_eq!(
            first.0.load(Ordering::Acquire),
            1,
            "same target replacement does not ping-spin"
        );
        drop(old);
        stop.clone().stop();
        assert_eq!(
            first.0.load(Ordering::Acquire),
            2,
            "stale guard cannot unregister its replacement"
        );
        let current = stop.register_waker(Waker::from(Arc::clone(&second)));
        drop(same);
        stop.stop();
        assert_eq!(
            second.0.load(Ordering::Acquire),
            2,
            "new owner observes an already-requested stop"
        );
        assert_eq!(first.0.load(Ordering::Acquire), 2);
        drop(current);
        stop.stop();
        assert_eq!(
            second.0.load(Ordering::Acquire),
            2,
            "retired owner is released across StopToken clones"
        );
        let ordinary = StopToken::default();
        assert!(
            ordinary.wake.lock().expect("slot").is_none(),
            "ordinary path registers no notifier"
        );
    }

    #[test]
    fn stop_wakes_the_loop_and_the_owner_independently() {
        let stop = StopToken::default();
        let owner = Arc::new(CountStopWake::default());
        let looped = Arc::new(CountStopWake::default());
        let _owner = stop.register_waker(Waker::from(Arc::clone(&owner)));
        let registration = stop.register_loop_waker(Waker::from(Arc::clone(&looped)));
        assert_eq!(
            owner.0.load(Ordering::Acquire),
            1,
            "owner registration wakes"
        );
        assert_eq!(
            looped.0.load(Ordering::Acquire),
            0,
            "the loop reads the flag itself before it sleeps"
        );
        let from = stop.clone();
        std::thread::spawn(move || from.stop())
            .join()
            .expect("stop thread");
        assert_eq!(owner.0.load(Ordering::Acquire), 2);
        assert_eq!(looped.0.load(Ordering::Acquire), 1, "stop wakes the loop");
        drop(registration);
        stop.stop();
        assert_eq!(owner.0.load(Ordering::Acquire), 3);
        assert_eq!(
            looped.0.load(Ordering::Acquire),
            1,
            "a retired loop is not woken"
        );
    }

    #[test]
    fn loop_without_deadlines_sleeps_without_timeout() {
        let now = Instant::now();
        let schedule = Schedule::new(now, 60, Backend::Feedback);
        let idle = loop_wait(None::<&FailingShutdown>, &schedule, None, false, []);
        assert_eq!(idle.wait, None, "no presenter, no deadline: no timeout");
        let idle = loop_wait(Some(&FailingShutdown), &schedule, None, false, [None]);
        assert_eq!(idle.wait, None, "a presenter without deadlines adds none");
        let bounded = loop_wait(
            Some(&FailingShutdown),
            &schedule,
            Some(now + Duration::from_secs(60)),
            false,
            [Some(now + Duration::from_secs(30))],
        );
        assert!(
            bounded
                .wait
                .is_some_and(|wait| wait <= Duration::from_secs(30)),
            "{:?}",
            bounded.wait
        );
    }

    #[test]
    fn event_driven_stop_replacement_drops_displaced_waker_outside_lock() {
        struct Reenter {
            stop: StopToken,
            dropped: Arc<AtomicBool>,
        }
        // A custom destructor is the fixture: Waker::noop cannot re-enter the slot.
        #[allow(clippy::manual_noop_waker)]
        impl std::task::Wake for Reenter {
            fn wake(self: Arc<Self>) {}
        }
        impl Drop for Reenter {
            fn drop(&mut self) {
                assert!(
                    self.stop.wake.try_lock().is_ok(),
                    "Waker destructor may re-enter registration"
                );
                self.dropped.store(true, Ordering::Release);
            }
        }
        let stop = StopToken::default();
        let dropped = Arc::new(AtomicBool::new(false));
        let old = stop.register_waker(Waker::from(Arc::new(Reenter {
            stop: stop.clone(),
            dropped: Arc::clone(&dropped),
        })));
        let _current = stop.register_waker(Waker::from(Arc::new(CountStopWake::default())));
        assert!(dropped.load(Ordering::Acquire));
        drop(old);
    }

    #[test]
    fn cancellation_is_shared_and_idempotent() {
        let owner = StopToken::default();
        let controller = owner.clone();
        assert!(!owner.is_stopped());
        controller.stop();
        controller.stop();
        assert!(owner.is_stopped());
    }
}

#[cfg(test)]
#[path = "measurement_platform_tests.rs"]
mod measurement_platform_tests;

#[cfg(test)]
mod source_cadence_tests {
    use super::*;
    use crate::schedule::Backend;
    struct Source {
        pending: bool,
        updates: u32,
        submits: u32,
    }
    impl Presenter for Source {
        type Error = std::io::Error;
        fn resize(&mut self, _: SurfaceSize) -> Result<(), Self::Error> {
            Ok(())
        }
        fn frame_pending(&self) -> bool {
            self.pending
        }
        fn update(&mut self, _: Duration) -> Result<(), Self::Error> {
            self.updates += 1;
            Ok(())
        }
        fn present(&mut self, _: Duration) -> Result<PresentOutcome, Self::Error> {
            assert!(self.pending);
            self.pending = false;
            self.submits += 1;
            Ok(PresentOutcome::Presented)
        }
    }
    #[test]
    fn source_ten_cap_fifteen_has_ten_submits_and_clean_service_never_spins() {
        let now = Instant::now();
        let mut schedule = Schedule::new(now, 15, Backend::Feedback);
        let mut source = Source {
            pending: false,
            updates: 0,
            submits: 0,
        };
        for tick in 0..1000_u64 {
            let elapsed = Duration::from_millis(tick);
            let at = now + elapsed;
            if tick % 100 == 0 {
                source.pending = true;
            }
            source.update(elapsed).unwrap();
            if runnable_frame(&source, true) && schedule.ready(at) {
                let outcome = source.present(elapsed).unwrap();
                assert!(schedule.completed(at, at, outcome));
                schedule.permission = true; // available compositor callback
            }
            if !source.pending {
                assert_eq!(
                    presentation_wait(
                        &schedule,
                        runnable_frame(&source, true),
                        at,
                        Some(Duration::from_millis(2))
                    ),
                    Some(Duration::from_millis(2))
                );
            }
        }
        assert_eq!(source.submits, 10);
        assert_eq!(
            source.updates, 1000,
            "source service is independent of successful submit"
        );
        assert!(!runnable_frame(&source, false));
    }
    #[test]
    fn healthy_180_cap_has_no_sixty_fps_or_acquisition_retry_floor() {
        let now = Instant::now();
        let mut schedule = Schedule::new(now, 180, Backend::Feedback);
        let step = Duration::from_secs_f64(1.0 / 180.0);
        let mut source = Source {
            pending: true,
            updates: 0,
            submits: 0,
        };
        for tick in 0..180_u32 {
            let elapsed = step * tick;
            let at = now + elapsed;
            source.pending = true;
            assert!(runnable_frame(&source, true) && schedule.ready(at));
            let outcome = source.present(elapsed).unwrap();
            schedule.completed(at, at, outcome);
            schedule.permission = true;
            assert!(!schedule.ready(at + step - Duration::from_nanos(1)));
        }
        assert_eq!(source.submits, 180);
    }
}
