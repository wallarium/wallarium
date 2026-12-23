//! Independent Scene, Video and Web use the Shared host with one output and
//! the independent worker's manager protocol.
//!
//! [`OutputControl`] is the manager protocol a
//! [`super::output::SharedOutputPresenter`] member speaks: the group control
//! of its member index, or the independent worker's own control. Concrete
//! enum, not a trait (decision `shared/offscreen-bench-output-sink`).
//! The `Group` variant addresses outputs by group index. The `Single` variant
//! speaks the independent worker protocol through the [`worker`] functions
//! (decision `shared/single-output-worker-protocol`).
#[cfg(all(test, target_os = "linux"))]
pub(crate) use super::output::StaticGroupMember;
use super::{
    OutputSpec, group, invalid, logic::Budget, output::GroupControl, producer::GroupStart,
};
use crate::pipeline_store::OpenStore;
use crate::{
    manager::{
        CommitPolicy, WorkerControl,
        group_control::{ExpectedGroup, LaneSample, MemberEvent, Message, SentFrame},
    },
    manager_runtime::group_runtime::PresentConfirmation,
    output_sink::Backend,
};
use anyhow::{Result, anyhow};
use std::{
    sync::{Arc, Mutex},
    task::Waker,
    time::{Duration, Instant},
};
use wlr_platform::{OutputMode, PointerPolicy, RunReport, StopToken};
use wlr_render::RenderError;

/// The manager protocol of one Shared member surface.
pub(crate) enum OutputControl {
    /// Member `index` of a manager-owned Shared group.
    Group {
        control: Arc<GroupControl>,
        index: usize,
    },
    /// The independent worker's control for this surface.
    Single(SingleControl),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FrozenFrame {
    Group(SentFrame),
    Single((u64, u64)),
}

/// The independent worker's protocol for one surface lifetime (decision
/// `shared/single-output-worker-protocol`).
pub(crate) struct SingleControl {
    control: WorkerControl,
    /// The source is a Scene on a fence-capable surface
    /// ([`worker::scene_fence_capable`]), so this output offers the
    /// no-late-attach withdrawal fence.
    scene_fence_capable: bool,
    state: Mutex<SingleState>,
}

#[derive(Default)]
struct SingleState {
    /// Last binding the platform delivered to this surface: restated with
    /// every new configure sequence (decision `manager/worker-visual-state-per-configure`).
    bound: Option<wlr_platform::VisualBinding>,
    /// Source identity the current configure sequence was prepared for.
    source: Option<Option<u64>>,
    request: worker::SubmissionRequest,
}

impl SingleControl {
    pub(crate) fn new(control: WorkerControl, scene_fence_capable: bool) -> Self {
        Self {
            control,
            scene_fence_capable,
            state: Mutex::new(SingleState::default()),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, SingleState> {
        // Every critical section only assigns plain values; a panic inside
        // one leaves nothing half-updated, but the thread is lost anyway.
        self.state.lock().expect("single output state poisoned")
    }

    pub(super) fn register_presentation_waker(&self, waker: Waker) -> Arc<Waker> {
        self.control.register_presentation_waker(waker)
    }

    fn supported(&self) -> bool {
        worker::fence_supported(&self.control, self.scene_fence_capable)
    }

    fn visual(&self, binding: wlr_platform::VisualBinding) -> Result<()> {
        self.state().bound = Some(binding);
        self.control.visual_state(binding, self.supported())
    }

    fn geometry_changed(&self, size: Option<wlr_platform::SurfaceSize>) -> Result<()> {
        let bound = self.state().bound;
        self.control
            .geometry_changed(worker::restated(bound, size, self.supported()))
            .map(drop)
    }

    fn observe_source(&self, source_generation: Option<u64>) -> Result<()> {
        let changed = worker::source_changed(&mut self.state().source, source_generation);
        if changed {
            self.geometry_changed(None)?;
        }
        Ok(())
    }

    fn take_submission_request(&self) -> bool {
        self.state().request.take(Some(&self.control))
    }

    fn fenced(
        &self,
        request: wlr_platform::VisualWithdrawalRequest,
    ) -> Result<wlr_platform::VisualFence> {
        worker::fence(&self.control, request, self.scene_fence_capable)
    }
}

impl OutputControl {
    pub(super) fn commit_policy(&self) -> Arc<CommitPolicy> {
        match self {
            Self::Group { control, index } => control.commit_policy(*index),
            Self::Single(single) => Arc::clone(single.control.commit_policy()),
        }
    }

    /// Registers the group member's command waker for the surface lifetime.
    pub(crate) fn register_waker(
        &self,
        waker: Waker,
    ) -> Result<Option<crate::manager_runtime::group_runtime::WakeRegistration>> {
        match self {
            Self::Group { control, index } => {
                control.register_member_waker(*index, waker).map(Some)
            }
            Self::Single(_) => Ok(None),
        }
    }

    /// The manager requested a desktop pause of this output.
    pub(crate) fn desktop_paused(&self) -> bool {
        match self {
            Self::Group { control, index } => control.member_desktop_paused(*index),
            Self::Single(single) => single.control.desktop_paused(),
        }
    }

    /// This output's own `reduce` cap.
    pub(crate) fn desktop_cap(&self) -> Option<u32> {
        match self {
            Self::Group { control, index } => control.member_desktop_cap(*index),
            Self::Single(single) => single.control.desktop_cap(),
        }
    }

    /// The manager allows this output to present.
    pub(crate) fn presentation_allowed(&self) -> bool {
        match self {
            Self::Group { control, index } => control.allowed(*index),
            Self::Single(single) => single.control.presentation_allowed(),
        }
    }

    /// The surface's visual binding (re)delivered by the platform.
    pub(crate) fn visual(&self, binding: wlr_platform::VisualBinding) -> Result<()> {
        match self {
            Self::Group { control, index } => control.visual(*index, binding),
            Self::Single(single) => single.visual(binding),
        }
    }

    /// The spacing the platform applies to this output (status only).
    pub(crate) fn frame_interval(&self, interval: Duration) -> Result<()> {
        match self {
            Self::Group { control, index } => control.frame_interval(*index, interval),
            Self::Single(single) => single.control.frame_interval(interval),
        }
    }

    /// The measured frame rate of this output moved (status only).
    pub(crate) fn frame_stats(&self, stats: wlr_platform::FrameStats) -> Result<()> {
        match self {
            Self::Group { control, index } => control.frame_stats(*index, stats),
            Self::Single(single) => single.control.frame_stats(stats),
        }
    }

    /// The X11 desktop profile of this output's background (status only).
    /// The group protocol carries no desktop profile, so `Group` does nothing.
    pub(crate) fn desktop_stacking(&self, stacking: wlr_platform::DesktopStacking) -> Result<()> {
        match self {
            Self::Group { .. } => Ok(()),
            Self::Single(single) => single.control.desktop_stacking(stacking),
        }
    }

    /// A new configure sequence of the surface: at attach (`None`) and after
    /// an actual size change (`Some`). The group protocol has no such step
    /// (the member's surface generation carries it), so `Group` does nothing,
    /// as before. A single output restates its delivered binding while it
    /// still describes the new geometry.
    pub(crate) fn geometry_changed(&self, size: Option<wlr_platform::SurfaceSize>) -> Result<()> {
        match self {
            Self::Group { .. } => Ok(()),
            Self::Single(single) => single.geometry_changed(size),
        }
    }

    /// The source identity the next preparation is for (`None`: a Scene;
    /// a Video's media generation or a Web page's publication generation).
    /// A change, the first observation included, starts a new configure
    /// sequence for an independent worker; a group source announces its own
    /// preparation.
    pub(crate) fn observe_source(&self, source_generation: Option<u64>) -> Result<()> {
        match self {
            Self::Group { .. } => Ok(()),
            Self::Single(single) => single.observe_source(source_generation),
        }
    }

    /// Whether the current sequence still waits for a prepared receipt. The
    /// group source announces preparation per slot itself
    /// (`SourceCore::announce_prepared`), so `Group` never asks.
    pub(crate) fn needs_preparation(&self) -> bool {
        match self {
            Self::Group { .. } => false,
            Self::Single(single) => single.control.needs_preparation(),
        }
    }

    /// The source is prepared for this output's surface of `size` with
    /// `rgba_bytes` of prepared capture. `Group` ignores the receipt values:
    /// the group protocol carries none.
    pub(crate) fn prepared(&self, size: [u32; 2], rgba_bytes: usize) -> Result<()> {
        match self {
            Self::Group { control, index } => control.prepared(*index),
            Self::Single(single) => single.control.prepared(size[0], size[1], rgba_bytes),
        }
    }

    /// The manager identity of the next submission (`(sequence,
    /// confirmation)` of an independent worker). A group member is identified
    /// by its frozen frame context instead, so `Group` has none.
    #[cfg(test)]
    pub(crate) fn submission_identity(&self) -> Option<(u64, u64)> {
        match self {
            Self::Group { .. } => None,
            Self::Single(single) => Some(single.control.submission_identity()),
        }
    }

    /// A new submission identity asks for one frame (activation, a new
    /// confirmation), once per identity for an independent worker. Group
    /// confirmation requests go through [`Self::confirm_presented`].
    pub(crate) fn take_submission_request(&self) -> bool {
        match self {
            Self::Group { .. } => false,
            Self::Single(single) => single.take_submission_request(),
        }
    }

    /// A pending visual withdrawal request of this output.
    pub(crate) fn take_withdrawal(&self) -> Option<wlr_platform::VisualWithdrawalRequest> {
        match self {
            Self::Group { control, index } => control.take_withdrawal(*index),
            Self::Single(single) => single.control.take_visual_withdrawal(),
        }
    }

    /// Records the permanent fence of this output's frames and says whether
    /// it is the supported no-late-attach fence.
    pub(crate) fn fenced(
        &self,
        request: wlr_platform::VisualWithdrawalRequest,
    ) -> Result<wlr_platform::VisualFence> {
        match self {
            Self::Group { control, index } => control
                .fenced(*index, request)
                .map(|()| wlr_platform::VisualFence::Fenced),
            Self::Single(single) => single.fenced(request),
        }
    }

    /// The compositor's receipt of the withdrawn surface.
    pub(crate) fn withdrawn(&self, receipt: wlr_platform::VisualWithdrawalReceipt) -> Result<()> {
        match self {
            Self::Group { control, index } => control.withdrawn(*index, receipt),
            Self::Single(single) => single.control.visual_withdrawn(receipt),
        }
    }

    /// Marks the end of an independent worker's presentation run.
    pub(super) fn final_retirement(&self) {
        if let Self::Single(single) = self {
            single.control.mark_run_ending();
        }
    }

    /// The surface lifetime starts ending: an independent worker stops
    /// presenting before its source lets the surface go.
    pub(crate) fn retiring(&self) {
        match self {
            Self::Group { .. } => {}
            Self::Single(single) => single.control.native_retiring(),
        }
    }

    /// The surface lifetime ended (`clean`: detached without error); the
    /// slot stays with the participant. A group hears only a clean end, as
    /// before.
    pub(crate) fn unbound(&self, clean: bool) -> Result<()> {
        match self {
            Self::Group { control, index } => {
                if clean {
                    control.unbound(*index)
                } else {
                    Ok(())
                }
            }
            Self::Single(single) => single.control.native_retired(clean),
        }
    }

    /// Captures the submission identity before native present. An error means
    /// the manager does not admit this frame. Cancellation can drop the sample.
    pub(super) fn freeze(&self, lane: LaneSample) -> Result<FrozenFrame> {
        match self {
            Self::Group { control, index } => {
                let context = control.frame_context(*index)?;
                Ok(FrozenFrame::Group(SentFrame { context, lane }))
            }
            Self::Single(single) => Ok(FrozenFrame::Single(single.control.submission_identity())),
        }
    }

    /// Publishes the group lane only after the sink accepted the native frame.
    pub(super) fn record_submission(&self, sent: SentFrame) -> Result<()> {
        let Self::Group { control, index } = self else {
            unreachable!("only group frames carry a frame context");
        };
        control.record_submission(*index, sent)
    }

    /// Projects this thread's native present of `lane` onto the member
    /// address as its first present; `source` hears the confirmation. A
    /// single output reports its frozen submission identity and returns
    /// whether the manager accepted it as the first present of the current
    /// identity; a group present is accepted (the group manager decides).
    pub(super) fn first_present(
        &self,
        frozen: FrozenFrame,
        source: Option<&WorkerControl>,
    ) -> Result<bool> {
        let (control, index, lane) = match (self, frozen) {
            (Self::Group { control, index }, FrozenFrame::Group(sent)) => {
                (control, index, sent.lane)
            }
            (Self::Single(single), FrozenFrame::Single(sent)) => {
                return single.control.first_present_submitted(sent);
            }
            _ => unreachable!("submission identity must match the output that froze it"),
        };
        let mut expected = control.snapshot(*index)?;
        // Matching historical present is independent of any still
        // unconfirmed visual retirement request.
        expected.withdrawal = None;
        let message = super::managed_control::presented_inline(lane, &expected)?;
        let members = [expected];
        ExpectedGroup::new(members[0].address.group, &members)?.validate(&message)?;
        if let Message::Member {
            event: MemberEvent::FirstPresent(sent),
            ..
        } = &message
            && let Some(source) = source
        {
            source.shared_presented(sent.context.confirmation);
        }
        control.present_message(message)?;
        Ok(true)
    }

    /// Confirms the current sent frame `(lifetime, generation, demand)` once
    /// the manager confirmed it; `confirm_source` hears the confirmation. An
    /// independent worker has no such message: its manager confirms by a new
    /// submission identity ([`Self::take_submission_request`]).
    pub(crate) fn confirm_presented(
        &self,
        identity: (u64, u64, u64),
        confirm_source: impl FnOnce(u64),
    ) -> Result<PresentConfirmation> {
        match self {
            Self::Group { control, index } => {
                control.confirm_presented(*index, identity, confirm_source)
            }
            Self::Single(_) => Ok(PresentConfirmation::Idle),
        }
    }
}

/// The manager protocol of an independent worker's output, spoken by
/// [`OutputControl::Single`].
pub(super) mod worker {
    use crate::manager::WorkerControl;

    /// Whether a managed output offers the no-late-attach withdrawal fence.
    /// The control identifies a managed worker, including one without hosted sound.
    pub(crate) fn fence_supported(_control: &WorkerControl, scene_fence_capable: bool) -> bool {
        withdrawal_fence(scene_fence_capable) == wlr_platform::VisualFence::Fenced
    }

    /// The visual fence a managed Scene on a fence-capable surface may claim.
    pub(super) fn withdrawal_fence(scene_fence_capable: bool) -> wlr_platform::VisualFence {
        if scene_fence_capable {
            wlr_platform::VisualFence::Fenced
        } else {
            wlr_platform::VisualFence::Unsupported
        }
    }

    /// The source is a Scene and the surface is fence-capable (decided where
    /// the surface is created: `output_sink::visual_fence_capable`, the
    /// platform confirms withdrawal and the adapter presents through Vulkan WSI).
    pub(crate) fn scene_fence_capable(scene: bool, fence_capable: bool) -> bool {
        scene && fence_capable
    }

    /// The binding a new configure sequence restates (decision
    /// `manager/worker-visual-state-per-configure`): the delivered one while
    /// it still describes `size` (`None`: unchanged geometry). A changed size
    /// gets a new binding from the platform instead.
    pub(crate) fn restated(
        bound: Option<wlr_platform::VisualBinding>,
        size: Option<wlr_platform::SurfaceSize>,
        supported: bool,
    ) -> Option<(wlr_platform::VisualBinding, bool)> {
        bound
            .filter(|binding| size.is_none_or(|size| binding.size == size))
            .map(|binding| (binding, supported))
    }

    /// Records the permanent fence; the fence is supported only per
    /// [`fence_supported`].
    pub(crate) fn fence(
        control: &WorkerControl,
        request: wlr_platform::VisualWithdrawalRequest,
        scene_fence_capable: bool,
    ) -> anyhow::Result<wlr_platform::VisualFence> {
        control.visual_fenced(request)?;
        Ok(withdrawal_fence(scene_fence_capable))
    }

    /// Whether the source generation `current` differs from the one last
    /// `seen` (the first observation included); records it.
    pub(crate) fn source_changed(seen: &mut Option<Option<u64>>, current: Option<u64>) -> bool {
        if *seen == Some(current) {
            return false;
        }
        *seen = Some(current);
        true
    }

    /// One scheduling request per managed submission identity. This is
    /// never a submit ACK.
    #[derive(Default)]
    pub(crate) struct SubmissionRequest(Option<(u64, u64)>);

    impl SubmissionRequest {
        /// Platform consumes this only after update, with a live surface and
        /// open gate; it preserves the native present -> confirmation ->
        /// audio-permission fence. A stopping worker asks for nothing.
        pub(crate) fn take(&mut self, control: Option<&WorkerControl>) -> bool {
            self.take_identity(
                control
                    .filter(|control| !control.stop_token().is_stopped())
                    .map(WorkerControl::submission_identity),
            )
        }

        pub(super) fn take_identity(&mut self, identity: Option<(u64, u64)>) -> bool {
            let Some(identity) = identity else {
                return false;
            };
            if self.0 == Some(identity) {
                return false;
            }
            self.0 = Some(identity);
            true
        }
    }
}

/// How an independent output takes input and paces itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MemberOptions {
    pub(crate) pointer_policy: PointerPolicy,
    pub(crate) fps_mode: wlr_platform::FpsMode,
    pub(crate) max_fps: u32,
}

/// How the source clock starts ([`super::clock::SourceClock::new`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ClockPolicy {
    /// Hold local visual time at zero until the manager allows sound
    /// (`audio_allowed`), then run it from the first allowed sample, as a
    /// managed independent Scene or Video starts. A group never holds.
    pub(crate) hold_until_audio: bool,
    /// The picture runs on this clock, so the manager hears its rate
    /// (`playback-rate`). A Web page runs on the browser's own time.
    pub(crate) reports_rate: bool,
}

impl ClockPolicy {
    pub(crate) const GROUP: Self = Self {
        hold_until_audio: false,
        reports_rate: true,
    };

    fn independent(managed: bool, media_clock: bool) -> Self {
        Self {
            hold_until_audio: managed,
            reports_rate: media_clock,
        }
    }
}

/// The display process's GPU on the adapter the process policy chose before any
/// surface. Every surface — an independent output, each member of a group, a
/// reconnected surface — must admit this adapter. The device may still be opening:
/// a surface is admitted without it, and [`Self::gpu`] waits.
pub(crate) struct Adapter(Mutex<Device>);

enum Device {
    Opening(EarlyGpu),
    Open(Arc<wlr_render::Gpu>),
    Failed(String),
}

/// The GPU a display command hands to its display host. A command that loads
/// its content first starts opening it on a thread meanwhile
/// ([`EarlyGpu::start`]): the GPU depends on neither the scene nor a surface,
/// so startup waits for the longer of the two, not their sum.
#[must_use = "the display takes its GPU from this value"]
pub(crate) struct EarlyGpu {
    /// Opening on its own thread; `None`: opened when the display asks for it.
    opening: Option<std::thread::JoinHandle<Result<Arc<wlr_render::Gpu>, RenderError>>>,
    pipelines: OpenStore,
}

impl EarlyGpu {
    /// Starts opening the process GPU on its own thread, its compiled pipelines
    /// kept in the store `pipelines` opens. Without a thread the GPU opens when
    /// the display asks for it.
    pub(crate) fn start(pipelines: OpenStore) -> Self {
        wlr_content::load_trace::mark("gpu-open-begin");
        Self {
            opening: std::thread::Builder::new()
                .name("process-gpu".into())
                .spawn(move || open_process_gpu(pipelines))
                .ok(),
            pipelines,
        }
    }

    /// The GPU opens when the display asks for it; `pipelines` as for
    /// [`Self::start`].
    pub(crate) fn inline(pipelines: OpenStore) -> Self {
        Self {
            opening: None,
            pipelines,
        }
    }

    /// The outcome of `thread` instead of opening one.
    #[cfg(test)]
    pub(super) fn opening_on(
        thread: std::thread::JoinHandle<Result<Arc<wlr_render::Gpu>, RenderError>>,
    ) -> Self {
        Self {
            opening: Some(thread),
            pipelines: || None,
        }
    }

    /// The process GPU for the display, which waits for the device where it needs it.
    pub(crate) fn adapter(self) -> Adapter {
        Adapter(Mutex::new(Device::Opening(self)))
    }

    /// The opening thread's outcome, or the GPU opened now. A panic on the opening
    /// thread continues on this one.
    fn wait(&mut self) -> Result<Arc<wlr_render::Gpu>, RenderError> {
        match self.opening.take() {
            Some(opening) => opening
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic)),
            None => open_process_gpu(self.pipelines),
        }
    }
}

impl Drop for EarlyGpu {
    /// A GPU the display never took (a content error, a stop during
    /// preparation) is waited for, so the thread never outlives the command.
    /// Its outcome is not the command's: that already ends with its own
    /// result, and a panic was reported by the hook on the opening thread.
    fn drop(&mut self) {
        if let Some(opening) = self.opening.take() {
            drop(opening.join());
        }
    }
}

/// Opens the renderer on the process policy's adapter now; compiled pipelines are kept
/// in the store `pipelines` opens.
pub(super) fn open_process_gpu(
    pipelines: impl FnOnce() -> Option<Arc<dyn wlr_render::PipelineStore>>,
) -> Result<Arc<wlr_render::Gpu>, RenderError> {
    let gpu = process_policy()?.open()?;
    Ok(Arc::new(gpu.with_pipeline_store(pipelines)))
}

fn process_policy() -> Result<&'static crate::gpu_policy::GpuPolicy, RenderError> {
    crate::gpu_policy::process().map_err(|error| RenderError::Initialization(format!("{error:#}")))
}

impl Adapter {
    /// A surface on `target` and its capabilities on the adapter; the process GPU binds
    /// it to present there. The surface must admit render attachment, FIFO and opaque
    /// alpha.
    ///
    /// # Errors
    /// The policy refused (a malformed explicit render node), there is no renderer
    /// adapter, or the surface does not admit it.
    pub(super) fn surface(
        &self,
        target: crate::output_sink::OutputTarget,
    ) -> Result<(crate::output_sink::UnboundSink, wgpu::SurfaceCapabilities), RenderError> {
        let (instance, adapter) = process_policy()?.renderer()?;
        let sink = crate::output_sink::UnboundSink::create(instance, target)?;
        let caps = super::admit_capabilities(sink.capabilities(adapter))?;
        Ok((sink, caps))
    }

    /// The one GPU of the process, once its device is open.
    ///
    /// # Errors
    /// Device creation failed, now or for an earlier surface.
    pub(super) fn gpu(&self) -> Result<Arc<wlr_render::Gpu>, RenderError> {
        let mut device = self.0.lock().expect("process GPU poisoned");
        let early = match &mut *device {
            Device::Open(gpu) => return Ok(Arc::clone(gpu)),
            Device::Failed(reason) => return Err(RenderError::Initialization(reason.clone())),
            Device::Opening(early) => early,
        };
        let opened = early.wait();
        *device = match &opened {
            Ok(gpu) => Device::Open(Arc::clone(gpu)),
            Err(error) => Device::Failed(error.to_string()),
        };
        opened
    }
}

/// A device a test opened itself.
#[cfg(all(test, feature = "bench"))]
impl From<Arc<wlr_render::Gpu>> for Adapter {
    fn from(gpu: Arc<wlr_render::Gpu>) -> Self {
        Self(Mutex::new(Device::Open(gpu)))
    }
}

pub(crate) struct Options {
    pub(crate) duration: Option<Duration>,
    pub(crate) member: MemberOptions,
    pub(crate) mode: crate::presentation::Mode,
    pub(crate) properties: Option<crate::live_properties::LiveProperties>,
    pub(crate) rate: wlr_control::protocol::PlaybackRate,
}

/// Shows one independent output through the Shared host. Management and stop
/// come from `start`; the display waits for the device of `gpu` where it needs it.
pub(crate) fn run_single(
    start: GroupStart<'_>,
    output: OutputMode,
    gpu: EarlyGpu,
    options: Options,
    measurement: &mut crate::measurement::Run,
) -> Result<RunReport> {
    wlr_content::load_trace::mark("display-begin");
    let adapter = gpu.adapter();
    let (output, setup) = setup(&start, output, options, adapter, Backend::Native);
    run_on(start, output, setup, Some(measurement))
}

pub(super) fn setup(
    start: &GroupStart<'_>,
    output: OutputMode,
    options: Options,
    adapter: Adapter,
    backend: Backend,
) -> (OutputSpec, group::Setup) {
    (
        OutputSpec {
            mode: output,
            max_fps: options.member.max_fps,
            fps_mode: options.member.fps_mode,
            backend,
            stop: None,
            gate: None,
        },
        group::Setup {
            started: Instant::now(),
            duration: options.duration,
            mode: options.mode,
            adapter,
            budget: Arc::new(Mutex::new(Budget::default())),
            measurement: None,
            control: group::Control::Independent,
            properties: options.properties,
            rate: options.rate,
            clock: ClockPolicy::independent(start.management().is_some(), start.media_clock()),
            surface_pointer: surface_pointer(options.member.pointer_policy, start.stop()),
            #[cfg(all(test, feature = "bench"))]
            last_presented: None,
        },
    )
}

pub(super) fn run_on(
    start: GroupStart<'_>,
    output: OutputSpec,
    setup: group::Setup,
    measurement: Option<&mut crate::measurement::Run>,
) -> Result<RunReport> {
    if !wlr_control::protocol::FPS_RANGE.contains(&output.max_fps) {
        return Err(invalid("maximum FPS must be within 1..=240").into());
    }
    group::run(start, vec![output], setup, measurement)?
        .ok_or_else(|| anyhow!("missing independent Platform report"))
}

pub(super) fn surface_pointer(policy: PointerPolicy, stop: &StopToken) -> Option<StopToken> {
    (policy == PointerPolicy::SurfaceLocal).then(|| stop.clone())
}

#[cfg(all(test, target_os = "linux"))]
#[path = "single_audio_tests.rs"]
mod audio_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn submission_request_deduplicates_confirmation_and_rearms_new_geometry() {
        let mut request = worker::SubmissionRequest::default();
        assert!(!request.take_identity(None));
        assert!(request.take_identity(Some((1, 0))));
        assert!(!request.take_identity(Some((1, 0))));
        assert!(request.take_identity(Some((1, 1))));
        assert!(!request.take_identity(Some((1, 1))));
        assert!(request.take_identity(Some((2, 0))));
        assert!(!request.take_identity(None));
        assert!(!request.take_identity(Some((2, 0))));
    }

    #[test]
    fn visual_fence_follows_the_platform_confirmation() {
        use wlr_platform::VisualFence::{Fenced, Unsupported};
        let fence = |scene, fence_capable| {
            worker::withdrawal_fence(worker::scene_fence_capable(scene, fence_capable))
        };
        // A fence-capable surface (Wayland + Vulkan) may fence; others may not.
        assert_eq!(fence(true, true), Fenced);
        assert_eq!(fence(true, false), Unsupported);
        assert_eq!(fence(false, true), Unsupported);
        assert_eq!(fence(false, false), Unsupported);
    }

    #[test]
    fn only_managed_independent_clock_holds_until_audio() {
        assert_eq!(
            ClockPolicy::GROUP,
            ClockPolicy {
                hold_until_audio: false,
                reports_rate: true,
            }
        );
        assert_eq!(ClockPolicy::independent(false, true), ClockPolicy::GROUP);
        assert!(ClockPolicy::independent(true, true).hold_until_audio);
        assert!(!ClockPolicy::independent(true, false).reports_rate);
    }

    #[test]
    fn only_surface_local_pointer_keeps_the_stop_token() {
        let stop = StopToken::default();
        assert!(surface_pointer(PointerPolicy::Passthrough, &stop).is_none());
        let local = surface_pointer(PointerPolicy::SurfaceLocal, &stop).expect("surface pointer");
        stop.stop();
        assert!(local.is_stopped());
    }

    #[test]
    fn video_cannot_fence_even_on_a_confirming_vulkan_surface() {
        for surface_capable in [false, true] {
            assert!(!worker::scene_fence_capable(false, surface_capable));
        }
    }

    /// Every surface of the Shared host, the first one included, must offer
    /// render attachment, FIFO and opaque alpha on the host's adapter.
    #[test]
    fn surface_admission_needs_render_fifo_and_opaque() {
        let caps = |usages, present_mode, alpha_mode| wgpu::SurfaceCapabilities {
            formats: vec![wgpu::TextureFormat::Bgra8Unorm],
            format_capabilities: Vec::new(),
            present_modes: vec![present_mode],
            alpha_modes: vec![alpha_mode],
            usages,
        };
        let render = wgpu::TextureUsages::RENDER_ATTACHMENT;
        let (fifo, opaque) = (wgpu::PresentMode::Fifo, wgpu::CompositeAlphaMode::Opaque);
        assert!(super::super::admit_capabilities(caps(render, fifo, opaque)).is_ok());
        for refused in [
            caps(wgpu::TextureUsages::COPY_SRC, fifo, opaque),
            caps(render, wgpu::PresentMode::Mailbox, opaque),
            caps(render, fifo, wgpu::CompositeAlphaMode::PreMultiplied),
        ] {
            assert!(matches!(
                super::super::admit_capabilities(refused),
                Err(RenderError::CompatibleSurfaceUnavailable(_))
            ));
        }
    }

    /// The display takes the opening thread's own outcome.
    #[test]
    fn display_takes_the_opening_outcome() {
        let gpu = EarlyGpu::opening_on(std::thread::spawn(|| {
            Err(RenderError::Initialization("no adapter".into()))
        }));
        let adapter = gpu.adapter();
        assert!(matches!(
            adapter.gpu(),
            Err(RenderError::Initialization(reason)) if reason == "no adapter"
        ));
        assert!(adapter.gpu().is_err(), "a later surface has no GPU either");
    }

    /// An opening the display never took is joined when it is dropped.
    #[test]
    fn untaken_opening_is_joined_on_drop() {
        let held = Arc::new(());
        let thread_held = Arc::clone(&held);
        let gpu = EarlyGpu::opening_on(std::thread::spawn(move || {
            drop(thread_held);
            Err(RenderError::Initialization("not taken".into()))
        }));
        drop(gpu);
        assert_eq!(Arc::strong_count(&held), 1, "the opening thread finished");
    }

    /// The early GPU is the process adapter.
    #[cfg(feature = "bench")]
    #[test]
    #[ignore = "needs a Vulkan GPU; run with --features bench -- --ignored"]
    fn early_gpu_opens_the_process_adapter() {
        EarlyGpu::start(|| None)
            .adapter()
            .gpu()
            .expect("early process GPU");
    }

    /// Every surface of the process — a second output, a reconnected
    /// surface — renders on the one GPU the process opened.
    #[cfg(feature = "bench")]
    #[test]
    #[ignore = "needs a Vulkan GPU; run with --features bench -- --ignored"]
    fn process_adapter_serves_every_surface() {
        let adapter = EarlyGpu::inline(|| None).adapter();
        let target = || {
            crate::output_sink::OutputTarget::Sim(wlr_platform::sim::SimTarget(
                wlr_platform::sim::SimDisplay::new(wlr_platform::sim::SimConfig {
                    refresh_hz: 60.0,
                    jitter: Duration::ZERO,
                    acquire_delay: Duration::ZERO,
                    idle_callback: None,
                    callback_jitter: Duration::ZERO,
                    size: wlr_platform::PhysicalSize {
                        width: 64,
                        height: 32,
                    },
                }),
            ))
        };
        let (_first_sink, caps) = adapter.surface(target()).expect("first surface");
        let first = adapter.gpu().expect("process GPU");
        assert!(caps.present_modes.contains(&wgpu::PresentMode::Fifo));
        let (_second_sink, _) = adapter.surface(target()).expect("second surface");
        let second = adapter.gpu().expect("process GPU");
        assert!(
            Arc::ptr_eq(&first, &second),
            "every surface renders on the process GPU"
        );
    }
}
