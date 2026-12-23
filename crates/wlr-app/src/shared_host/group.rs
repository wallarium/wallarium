//! Variant B group: one participant per output on one shared source.
//!
//! A participant is an output thread (`mirror-out-i`; output 0 runs on the
//! calling thread) that holds its slot of the [`SharedSource`] for as long as
//! its Platform loop runs. Each surface the loop creates attaches a
//! [`SharedOutputPresenter`] to that slot; a lost or reconnected surface
//! detaches and attaches again without touching the source. The first surface
//! that admits a format installs the scene; a participant that joins later gets
//! the running source as it is. The last participant to leave retires it.
//!
//! There is no group thread: the calling thread runs output 0 and then joins
//! the other participants.
use super::producer::{GroupProducer, GroupStart};
use super::{
    Completion, OutputSpec, choose_supported_format, invalid,
    logic::{Budget, validate_size},
    measurement,
    output::{GroupControl, Join, Member, SharedOutputPresenter},
    single::{Adapter, ClockPolicy, OutputControl, SingleControl, worker},
    source::{SharedSource, SourceCore, SourceSetup, SourceSignals},
};
use crate::manager::WorkerFailureCause;
use std::{
    sync::{Arc, Mutex},
    task::{Wake, Waker},
    time::{Duration, Instant},
};
use wlr_platform::{FactoryError, PlatformError, PointerPolicy, RunOptions, RunReport, StopToken};
use wlr_render::{Gpu, RenderError};

pub(super) struct Setup {
    pub started: Instant,
    pub duration: Option<Duration>,
    pub mode: crate::presentation::Mode,
    /// The process GPU, chosen before any surface; every surface admits it.
    pub adapter: Adapter,
    pub budget: Arc<Mutex<Budget>>,
    pub measurement: Option<measurement::Run>,
    pub control: Control,
    /// Effective user property values the source applies changes to.
    pub properties: Option<crate::live_properties::LiveProperties>,
    /// The source's starting playback rate.
    pub rate: wlr_control::protocol::PlaybackRate,
    pub clock: ClockPolicy,
    /// Surface-local pointer input for a single output, cancelled by this token.
    pub surface_pointer: Option<StopToken>,
    #[cfg(all(test, feature = "bench"))]
    pub last_presented: Option<super::output::LastPresented>,
}

pub(super) enum Control {
    UnmanagedGroup,
    ManagedGroup(Arc<GroupControl>),
    /// Uses the worker from `GroupStart` when managed.
    Independent,
}

impl Control {
    fn group(&self) -> Option<&Arc<GroupControl>> {
        match self {
            Self::ManagedGroup(control) => Some(control),
            Self::UnmanagedGroup | Self::Independent => None,
        }
    }
}

/// What every participant shares. The scene start is taken once, by the
/// first surface that admits the source.
struct Group<'start> {
    source: Arc<SharedSource>,
    start: Mutex<Option<GroupStart<'start>>>,
    adapter: Adapter,
    budget: Arc<Mutex<Budget>>,
    control: Control,
    source_control: Option<crate::manager::WorkerControl>,
    images: Option<Arc<crate::image_cache::ImageCache>>,
    start_is_scene: bool,
    external_stop: StopToken,
    deadline: Option<Instant>,
    /// Ends participant `i`'s Platform loop.
    stops: Vec<StopToken>,
    /// Why participant `i`'s last surface was refused before a presenter
    /// existed for it: such a surface owns nothing that has to retire.
    refusals: Vec<Mutex<Option<String>>>,
    measurements: Vec<Option<measurement::Output>>,
    /// More than one configured output: failures name their output.
    several: bool,
    surface_pointer: Option<StopToken>,
    #[cfg(all(test, feature = "bench"))]
    last_presented: Option<super::output::LastPresented>,
}

/// Keeps the source's property waker installed on the worker control while
/// the group runs; the control outlives the group.
struct PropertyWake(crate::manager::WorkerControl);

impl PropertyWake {
    fn install(control: crate::manager::WorkerControl, waker: Waker) -> Self {
        control.set_property_waker(Some(waker));
        Self(control)
    }
}

impl Drop for PropertyWake {
    fn drop(&mut self) {
        self.0.set_property_waker(None);
    }
}

/// Holds participant `index`'s slot. Leaving on drop, also while unwinding
/// from a panic outside the source lock, lets the last participant retire the
/// source. A poisoned source is not touched: the whole group falls
/// (решение `shared/poisoned-lock-panics`), so every participant still running is stopped.
struct Participation<'group> {
    source: &'group SharedSource,
    index: usize,
    stops: &'group [StopToken],
}

impl Drop for Participation<'_> {
    fn drop(&mut self) {
        if self.source.poisoned() {
            for stop in self.stops {
                stop.stop();
            }
            return;
        }
        // The last participant's result reaches the run owner through the
        // stored completion, not through this participant.
        let _ = self.source.leave(self.index);
    }
}

/// External stop (signal, manager) ends every participant's loop, including
/// one that waits for its output to appear and has no presenter to wake. The
/// token also wakes its owner on registration, so the flag is checked.
struct StopAll {
    external: StopToken,
    participants: Vec<StopToken>,
}

impl Wake for StopAll {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }
    fn wake_by_ref(self: &Arc<Self>) {
        if self.external.is_stopped() {
            for stop in &self.participants {
                stop.stop();
            }
        }
    }
}

/// Unparks a participant waiting for its join signal.
struct Unpark(std::thread::Thread);

impl Wake for Unpark {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
    }
}

impl<'start> Group<'start> {
    fn enter(&self, index: usize) -> Result<Participation<'_>, RenderError> {
        self.source.join(index)?;
        Ok(Participation {
            source: &self.source,
            index,
            stops: &self.stops,
        })
    }

    /// Waits until `gate` opens (a participant added mid-run); `false` when
    /// the participant or the group stops first. External stop reaches this
    /// participant's own token through [`StopAll`].
    fn wait_gate(&self, gate: &StopToken, index: usize) -> bool {
        let waker = Waker::from(Arc::new(Unpark(std::thread::current())));
        let _gate = gate.register_waker(waker.clone());
        let _own = self.stops[index].register_waker(waker);
        loop {
            if gate.is_stopped() {
                return true;
            }
            let now = Instant::now();
            if self.stops[index].is_stopped()
                || self.deadline.is_some_and(|deadline| now >= deadline)
            {
                return false;
            }
            // Woken by either token; the deadline bounds the wait.
            std::thread::park_timeout(
                self.deadline
                    .map_or(Duration::from_secs(1), |deadline| deadline - now),
            );
        }
    }

    /// Runs participant `index` until its loop ends. `joined` is its slot when
    /// the run owner took it before starting any thread; a participant added
    /// later (`gate`) takes it itself.
    fn participate(
        &self,
        index: usize,
        output: OutputSpec,
        joined: Option<Participation<'_>>,
    ) -> anyhow::Result<()> {
        let participation = match joined {
            Some(participation) => participation,
            None => {
                let opened = output
                    .gate
                    .as_ref()
                    .is_none_or(|gate| self.wait_gate(gate, index));
                if !opened {
                    return Ok(());
                }
                self.enter(index).map_err(|error| {
                    self.returned(index, Some(error.into()))
                        .expect("the failed participant retains its error")
                })?
            }
        };
        let now = Instant::now();
        let duration = self
            .deadline
            .map(|deadline| deadline.saturating_duration_since(now));
        if duration.is_some_and(|duration| duration.is_zero()) {
            return Ok(());
        }
        let result = self.run_output(index, output, duration, None);
        // Only now has the enclosing Platform lifetime actually returned.
        let error = self.returned(index, result.err().map(Into::into));
        drop(participation);
        error.map_or(Ok(()), Err)
    }

    /// Reports that participant `index`'s loop ended or could not start.
    /// A failed report becomes the error if there was no output error.
    fn returned(&self, index: usize, mut error: Option<anyhow::Error>) -> Option<anyhow::Error> {
        if let Some(control) = self.control.group() {
            let refusal = self.refusal(index);
            let clean = error
                .as_ref()
                .is_none_or(|error| refusal.is_some() || clean_compositor_loss(error));
            if let Err(failure) = control.output_returned(index, clean) {
                error.get_or_insert(failure);
            }
            if let Some(error) = &error {
                if WorkerFailureCause::from_error(error).is_some() {
                    // A connection loss ends the group. Report it once, on the
                    // root's receipt, after all participants and the source retire.
                    for stop in &self.stops {
                        stop.stop();
                    }
                } else {
                    let reason = refusal.unwrap_or_else(|| error.to_string());
                    if control.member_failed(index, &reason).is_err() {
                        self.stops[index].stop();
                    }
                }
            }
        }
        error
    }

    fn refusal(&self, index: usize) -> Option<String> {
        self.refusals[index]
            .lock()
            .expect("surface refusal poisoned")
            .clone()
    }

    fn run_output(
        &self,
        index: usize,
        output: OutputSpec,
        duration: Option<Duration>,
        measurement: Option<&mut crate::measurement::Run>,
    ) -> Result<RunReport, PlatformError> {
        use crate::output_sink::{Backend, OutputTarget};

        let options = RunOptions {
            pointer_policy: if self.surface_pointer.is_some() {
                PointerPolicy::SurfaceLocal
            } else {
                PointerPolicy::Passthrough
            },
            mode: output.mode,
            duration,
            max_fps: output.max_fps,
            fps_mode: output.fps_mode,
            stop: self.stops[index].clone(),
            // A managed independent output parks on its worker's command.
            hold: match (&self.control, &self.source_control) {
                (Control::Independent, Some(control)) => control.surface_hold(),
                _ => wlr_platform::SurfaceHold::default(),
            },
        };
        let attach = |target, size, clock| {
            self.attach(index, target, size, clock).map_err(|error| {
                if matches!(self.control, Control::Independent)
                    && matches!(error, RenderError::CompatibleSurfaceUnavailable(_))
                    && self.source.lock().check().is_ok()
                {
                    FactoryError::CleanSurfaceCancelled(error)
                } else {
                    FactoryError::Fatal(error)
                }
            })
        };
        match (&output.backend, measurement) {
            (Backend::Native, Some(measurement)) => measurement
                .run_with_clock(options, |target, size, clock| {
                    attach(OutputTarget::Native(target), size, clock)
                }),
            _ => output
                .backend
                .run(options, |target, size| attach(target, size, None)),
        }
    }

    /// Platform factory: a new surface of participant `index`. May run again
    /// after the surface was lost or its output came back.
    fn attach(
        &self,
        index: usize,
        target: crate::output_sink::OutputTarget,
        size: wlr_platform::SurfaceSize,
        probe_clock: Option<crate::measurement::Clock>,
    ) -> Result<SharedOutputPresenter, RenderError> {
        let single_control = if matches!(self.control, Control::Independent) {
            self.source_control.as_ref()
        } else {
            None
        };
        if let Some(control) = single_control {
            control
                .factory_enter()
                .map_err(|error| RenderError::Initialization(error.to_string()))?;
        }
        let join = self.joining(index, target, size, probe_clock, single_control);
        *self.refusals[index]
            .lock()
            .expect("surface refusal poisoned") = join.as_ref().err().map(ToString::to_string);
        if join.is_err()
            && let Some(control) = single_control
        {
            control.factory_refused();
        }
        SharedOutputPresenter::attach(join?)
    }

    /// The surface of participant `index` admitted to the source, before any
    /// presenter exists for it.
    fn joining(
        &self,
        index: usize,
        target: crate::output_sink::OutputTarget,
        size: wlr_platform::SurfaceSize,
        probe_clock: Option<crate::measurement::Clock>,
        single_control: Option<&crate::manager::WorkerControl>,
    ) -> Result<Join, RenderError> {
        let target_confirms = single_control.is_some() && target.confirms_visual_withdrawal();
        let pointer_unavailable = target.pointer_input_unavailable();
        wlr_content::load_trace::mark("surface-attach");
        let (surface, caps) = self.adapter.surface(target)?;
        let physical = [size.physical.width, size.physical.height];
        validate_size(physical)?;
        self.launch_browser(size)?;
        let (gpu, format) = self
            .adapter
            .gpu()
            .and_then(|gpu| {
                let format = self.admit(&gpu, index, &caps.formats, size)?;
                Ok((gpu, format))
            })
            .map_err(|error| self.withdraw_browser(error))?;
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            color_space: wgpu::SurfaceColorSpace::Auto,
            width: physical[0],
            height: physical[1],
            present_mode: wgpu::PresentMode::Fifo,
            desired_maximum_frame_latency: 2,
            alpha_mode: wgpu::CompositeAlphaMode::Opaque,
            view_formats: Vec::new(),
        };
        let sink = surface.bind(&gpu)?;
        sink.configure(&gpu, &config)?.require_configured()?;
        let control = match &self.control {
            Control::ManagedGroup(control) => Some(OutputControl::Group {
                control: Arc::clone(control),
                index,
            }),
            Control::Independent => single_control.map(|control| {
                let scene_fence_capable = worker::scene_fence_capable(
                    self.start_is_scene,
                    crate::output_sink::visual_fence_capable(target_confirms, &gpu.adapter),
                );
                OutputControl::Single(SingleControl::new(control.clone(), scene_fence_capable))
            }),
            Control::UnmanagedGroup => None,
        };
        let member = Member::new(
            index,
            control,
            self.source_control.clone(),
            self.measurements[index].clone(),
            self.stops[index].clone(),
        )?
        .with_pointer(self.surface_pointer.clone(), pointer_unavailable);
        Ok(Join {
            member,
            surface: size,
            source: Arc::clone(&self.source),
            sink,
            gpu,
            config,
            budget: Arc::clone(&self.budget),
            external_stop: self.external_stop.clone(),
            probe_clock,
            images: self.images.clone(),
            #[cfg(all(test, feature = "bench"))]
            last_presented: self.last_presented.clone(),
        })
    }

    /// Starts the browser of a Web source for its first surface. It needs the size of
    /// that surface but no GPU device, so it starts while the device still opens.
    fn launch_browser(&self, surface: wlr_platform::SurfaceSize) -> Result<(), RenderError> {
        let mut core = self.source.lock();
        core.check()?;
        let mut start = self.start.lock().expect("scene start poisoned");
        let Some(GroupStart::Web(web)) = start.as_mut() else {
            return Ok(());
        };
        web.launch(surface, core.frame_rate_cap())
            .map_err(|refusal| core.refuse(refusal))
    }

    /// The surface was refused with `error` after its browser started: stops a browser
    /// the source did not take.
    fn withdraw_browser(&self, error: RenderError) -> RenderError {
        let mut core = self.source.lock();
        let mut start = self.start.lock().expect("scene start poisoned");
        let Some(GroupStart::Web(web)) = start.as_mut() else {
            return error;
        };
        if web.withdraw() {
            return error;
        }
        core.refuse(crate::cleanup::Cleanup {
            error,
            confirmed: false,
        })
    }

    /// Admits a surface with `formats` and `surface` size. The first admitted
    /// surface chooses the encoded format and installs the source; a later
    /// one must support that format. A surface that fails admission fails
    /// only its own output; a source that fails to prepare fails the group.
    /// The source is prepared on `gpu`, the adapter this surface was admitted
    /// on, for this surface's size.
    fn admit(
        &self,
        gpu: &Arc<Gpu>,
        index: usize,
        formats: &[wgpu::TextureFormat],
        surface: wlr_platform::SurfaceSize,
    ) -> Result<wgpu::TextureFormat, RenderError> {
        let size = [surface.physical.width, surface.physical.height];
        let mut core = self.source.lock();
        core.check()?;
        let reserve = || {
            self.budget
                .lock()
                .expect("GPU reservation poisoned")
                .reserve(index, size)
        };
        if let Some(format) = core.format() {
            if !formats.contains(&format) {
                return Err(RenderError::CompatibleSurfaceUnavailable(
                    "surface lacks the active group's encoded UNORM format".into(),
                ));
            }
            reserve()?;
            return Ok(format);
        }
        let format = choose_supported_format(|format| formats.contains(&format))?;
        reserve()?;
        let reserved_bytes = self
            .budget
            .lock()
            .expect("GPU reservation poisoned")
            .surface_bytes();
        let start = self
            .start
            .lock()
            .expect("scene start poisoned")
            .take()
            .ok_or_else(|| invalid("shared scene start already consumed"))?;
        let frame_rate = core.frame_rate_cap();
        let (producer, bytes) =
            GroupProducer::prepare(gpu, format, start, reserved_bytes, surface, frame_rate)
                .map_err(|refusal| core.refuse(refusal))?;
        let failure = self
            .budget
            .lock()
            .expect("GPU reservation poisoned")
            .scene(bytes)
            .err();
        core.install(format, producer, failure)?;
        Ok(format)
    }
}

/// The error of a run whose outputs (at least one, by index) failed. A lone
/// output fails with its own error; of `several`, one stands for all when each
/// lost the compositor.
fn outputs_error(mut failures: Vec<(usize, anyhow::Error)>, several: bool) -> anyhow::Error {
    if !several
        || failures
            .iter()
            .all(|(_, error)| WorkerFailureCause::from_error(error).is_some())
    {
        return failures.remove(0).1;
    }
    let diagnostic = failures
        .iter()
        .map(|(index, error)| format!("output {index}: {error}"))
        .collect::<Vec<_>>()
        .join("; ");
    anyhow::Error::msg(diagnostic)
}

fn clean_compositor_loss(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<PlatformError>(),
        Some(PlatformError::WaylandCompositorLost { .. })
    )
}

/// Starts participant threads. A test can refuse one spawn to stand in for
/// the OS refusing a thread.
#[derive(Default)]
struct Spawner {
    #[cfg(test)]
    refuse: Option<usize>,
}

impl Spawner {
    fn spawn<'scope, T: Send + 'scope>(
        &self,
        scope: &'scope std::thread::Scope<'scope, '_>,
        index: usize,
        body: impl FnOnce() -> T + Send + 'scope,
    ) -> std::io::Result<std::thread::ScopedJoinHandle<'scope, T>> {
        #[cfg(test)]
        if self.refuse == Some(index) {
            // Like std on a failed spawn: the body is dropped unrun.
            drop(body);
            return Err(std::io::Error::other("thread spawn refused by the test"));
        }
        std::thread::Builder::new()
            .name(format!("mirror-out-{index}"))
            .spawn_scoped(scope, body)
    }
}

/// Runs every participant until it ends: output 0 on the calling thread, the
/// others on their own threads; returns the failures by output index.
///
/// Output 0 joins first and holds its slot through the sibling spawns if it
/// joins successfully, so an early leaver cannot retire the source during
/// startup. Each ungated sibling joins before its thread is spawned. A
/// refused spawn drops the unrun body and releases any slot it holds.
/// `report_start_failure` reports join and spawn failures and supplies the
/// error recorded for that output.
fn run_participants<'group, O: Send>(
    outputs: Vec<O>,
    gated: impl Fn(&O) -> bool,
    enter: impl Fn(usize) -> Result<Participation<'group>, RenderError>,
    participate: impl Fn(usize, O, Option<Participation<'group>>) -> anyhow::Result<()> + Sync,
    report_start_failure: impl Fn(usize, anyhow::Error) -> anyhow::Error,
    spawner: &Spawner,
) -> Vec<(usize, anyhow::Error)> {
    let mut failures = Vec::new();
    std::thread::scope(|scope| {
        let mut outputs = outputs.into_iter().enumerate();
        let Some((_, first)) = outputs.next() else {
            return;
        };
        let first_joined = enter(0);
        let mut participants = Vec::new();
        for (index, output) in outputs {
            let joined = if gated(&output) {
                None
            } else {
                match enter(index) {
                    Ok(joined) => Some(joined),
                    Err(error) => {
                        failures.push((index, report_start_failure(index, error.into())));
                        continue;
                    }
                }
            };
            let participate = &participate;
            match spawner.spawn(scope, index, move || participate(index, output, joined)) {
                Ok(participant) => participants.push((index, participant)),
                Err(error) => {
                    let error = anyhow::anyhow!("shared output thread spawn: {error}");
                    failures.push((index, report_start_failure(index, error)));
                }
            }
        }
        match first_joined {
            Ok(joined) => {
                if let Err(error) = participate(0, first, Some(joined)) {
                    failures.push((0, error));
                }
            }
            Err(error) => failures.push((0, report_start_failure(0, error.into()))),
        }
        for (index, participant) in participants {
            match participant.join() {
                Ok(Ok(())) => {}
                Ok(Err(error)) => failures.push((index, error)),
                Err(_) => failures.push((index, anyhow::anyhow!("output thread panicked"))),
            }
        }
    });
    failures
}

/// Runs the outputs until the source and all participants retire. An independent
/// output returns its platform report even when it never acquired a surface.
pub(super) fn run(
    start: GroupStart<'_>,
    outputs: Vec<OutputSpec>,
    setup: Setup,
    native_measurement: Option<&mut crate::measurement::Run>,
) -> anyhow::Result<Option<RunReport>> {
    let Setup {
        started,
        duration,
        mode,
        adapter,
        budget,
        measurement,
        control,
        properties,
        rate,
        clock,
        surface_pointer,
        #[cfg(all(test, feature = "bench"))]
        last_presented,
    } = setup;
    if outputs.first().is_none_or(|first| first.gate.is_some()) {
        return Err(invalid("output 0 of a shared group starts with the group").into());
    }
    let independent = matches!(control, Control::Independent);
    if independent && outputs.len() != 1 {
        return Err(invalid("independent presentation requires one output").into());
    }
    pointer_admitted(
        surface_pointer.is_some(),
        outputs.len(),
        start.pointer_from_every_output(),
    )?;
    let start_is_scene = matches!(start, GroupStart::Scene(_));
    let source_control = start.management().cloned();
    let images = start.images();
    let external_stop = start.stop().clone();
    let measurements = (0..outputs.len())
        .map(|index| measurement.as_ref().map(|run| run.output(index)))
        .collect();
    let managed = control.group();
    let stops: Vec<_> = outputs
        .iter()
        .enumerate()
        .map(|(index, output)| match managed {
            Some(control) => control.output_stop(index),
            None => output.stop.clone().unwrap_or_default(),
        })
        .collect();
    let signals = Arc::new(SourceSignals::default());
    let source = Arc::new(SharedSource::new(
        SourceCore::new(SourceSetup {
            started,
            mode,
            management: source_control.clone(),
            control: managed.cloned(),
            properties,
            measurement,
            caps: outputs.iter().map(|output| output.max_fps).collect(),
            signals: Arc::clone(&signals),
            rate,
            clock,
        })
        .with_gpu_budget(Arc::clone(&budget)),
    ));
    // The token holds one owner: this is the only registration on it.
    let _stop_registration = external_stop.register_waker(Waker::from(Arc::new(StopAll {
        external: external_stop.clone(),
        participants: stops.clone(),
    })));
    let _source_registration = managed
        .map(|control| control.register_source_waker(Waker::from(Arc::clone(&signals))))
        .transpose()
        .map_err(|error| invalid(&format!("source wake registration: {error:#}")))?;
    let _mute_registration = managed
        .filter(|_| !start_is_scene)
        .map(|control| control.register_desktop_mute_waker(signals.desktop_mute_waker()))
        .transpose()
        .map_err(|error| invalid(&format!("desktop mute wake registration: {error:#}")))?;
    // A queued property change wakes every participant (stale), so the
    // first to take the lock applies it without waiting for a deadline.
    let _property_registration = source_control
        .as_ref()
        .map(|control| PropertyWake::install(control.clone(), Waker::from(Arc::clone(&signals))));
    if independent && let Some(control) = &source_control {
        control
            .set_park_terms(start.park_profile(), Arc::clone(&budget))
            .map_err(|error| invalid(&format!("{error:#}")))?;
    }
    let group = Group {
        source,
        start: Mutex::new(Some(start)),
        adapter,
        budget,
        control,
        source_control,
        images,
        start_is_scene,
        external_stop,
        deadline: if independent {
            None
        } else {
            duration.map(|duration| started + duration)
        },
        refusals: stops.iter().map(|_| Mutex::default()).collect(),
        stops,
        measurements,
        several: outputs.len() > 1,
        surface_pointer,
        #[cfg(all(test, feature = "bench"))]
        last_presented,
    };
    let (report, mut failures) = if independent {
        let output = outputs
            .into_iter()
            .next()
            .expect("the independent run requires one validated output");
        let result = match group.enter(0) {
            Ok(_participation) => group
                .run_output(0, output, duration, native_measurement)
                .map_err(Into::into),
            Err(error) => Err(error.into()),
        };
        match result {
            Ok(report) => (Some(report), Vec::new()),
            Err(error) => (None, vec![(0, error)]),
        }
    } else {
        let failures = run_participants(
            outputs,
            |output| output.gate.is_some(),
            |index| group.enter(index),
            |index, output, joined| group.participate(index, output, joined),
            // An output that never ran needs the same failure report as a failed loop.
            |index, error| {
                group
                    .returned(index, Some(error))
                    .expect("the failed participant retains its error")
            },
            &Spawner::default(),
        );
        (None, failures)
    };
    failures.sort_by_key(|(index, _)| *index);
    let (source_result, source_clean, summary, measurement) = match group.source.take_completion() {
        Some(Completion {
            result,
            measurement,
            cleanup_clean,
            summary,
        }) => (result, cleanup_clean, Some(summary), measurement),
        None => (
            Err(invalid("shared source was not retired: it is poisoned")),
            false,
            None,
            None,
        ),
    };
    if independent && let Some(control) = &group.source_control {
        independent_source_retired(control, source_clean, source_result.as_ref().err());
    }
    let clean = source_clean
        && failures
            .iter()
            .all(|(index, error)| group.refusal(*index).is_some() || clean_compositor_loss(error));
    // A source failure is the primary error; output errors then only report
    // that their presenters returned it.
    let result = source_result.map_err(Into::into).and_then(|()| {
        if failures.is_empty() {
            return Ok(());
        }
        Err(outputs_error(failures, group.several))
    });
    if let Some(summary) = summary.filter(|_| !independent) {
        summary.emit(result.is_err());
    }
    if let Some(control) = group.control.group() {
        control.native_finished(clean);
    }
    if let Some(measurement) = measurement {
        measurement.finish(result.is_ok());
    }
    result.map(|()| report)
}

/// The source of an independent worker retired: a retirement that was not
/// confirmed (`source_clean` false) makes the worker's final receipt unclean.
/// `error`: how the source ended, the reason the user needs next to it.
pub(super) fn independent_source_retired(
    control: &crate::manager::WorkerControl,
    source_clean: bool,
    error: Option<&RenderError>,
) {
    if source_clean {
        return;
    }
    let mut reason = "independent source retirement was not confirmed".to_owned();
    if let Some(error) = error {
        reason = format!("{error}; {reason}");
    }
    if let Err(error) = control.cleanup_unconfirmed(&reason) {
        eprintln!("independent source retirement notification: {error:#}");
    }
}

/// Surface-local pointer input moves the camera of one output; a Scene or
/// Video group of several passes input through (decision
/// `video/parallax-in-shared-passthrough`). A Web source takes the pointer of
/// every output in the view that output composes (`every_output`, decision
/// `web/views-follow-output-viewports`).
fn pointer_admitted(
    surface_pointer: bool,
    outputs: usize,
    every_output: bool,
) -> Result<(), RenderError> {
    if surface_pointer && outputs != 1 && !every_output {
        return Err(invalid(
            "surface-local pointer input needs a group of one output",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_group_of_one_output_takes_surface_local_pointer_input() {
        assert!(pointer_admitted(true, 1, false).is_ok());
        assert!(pointer_admitted(true, 2, false).is_err());
        assert!(pointer_admitted(false, 2, false).is_ok());
        assert!(pointer_admitted(false, 1, false).is_ok());
    }

    #[test]
    fn every_output_of_a_web_group_admits_the_pointer() {
        for outputs in 1..=crate::config::shared::GroupLimits::MAX_MEMBERS {
            assert!(pointer_admitted(true, outputs, true).is_ok(), "{outputs}");
        }
        assert!(
            pointer_admitted(true, 2, false).is_err(),
            "a Scene group of two still refuses it"
        );
    }

    fn source(outputs: usize) -> SharedSource {
        SharedSource::new(SourceCore::new(SourceSetup {
            started: Instant::now(),
            mode: crate::presentation::Mode::Source,
            management: None,
            control: None,
            properties: None,
            measurement: None,
            caps: vec![60; outputs],
            signals: Arc::new(SourceSignals::default()),
            rate: wlr_control::protocol::PlaybackRate::NORMAL,
            clock: ClockPolicy::GROUP,
        }))
    }

    fn enter<'group>(
        source: &'group SharedSource,
        stops: &'group [StopToken],
        index: usize,
    ) -> Participation<'group> {
        source.join(index).expect("free slot");
        Participation {
            source,
            index,
            stops,
        }
    }

    /// A participant that panics outside the source lock leaves its slot
    /// while unwinding; its sibling keeps running and, as the last one,
    /// retires the source.
    #[test]
    fn a_panicking_participant_does_not_hang_its_sibling() {
        let source = source(2);
        let stops = [StopToken::default(), StopToken::default()];
        let sibling = enter(&source, &stops, 1);
        std::thread::scope(|scope| {
            let panicked = scope
                .spawn(|| {
                    let _participation = enter(&source, &stops, 0);
                    panic!("output failed outside the source lock");
                })
                .join();
            assert!(panicked.is_err());
        });
        assert!(!stops[1].is_stopped(), "the sibling is not stopped");
        assert!(source.take_completion().is_none(), "the sibling still runs");
        source.join(0).expect("the panicked output's slot is free");
        source
            .leave(0)
            .expect("an output that came back leaves again");
        drop(sibling);
        assert!(
            source
                .take_completion()
                .expect("the last participant retired")
                .result
                .is_ok()
        );
    }

    /// A panic under the source lock poisons it: the whole group falls
    /// (решение `shared/poisoned-lock-panics`). The unwinding participant stops every sibling, even
    /// one that waits for its output and never touches the lock, and nobody
    /// retires the torn source.
    #[test]
    fn a_poisoned_source_stops_the_whole_group() {
        let source = source(2);
        let stops = [StopToken::default(), StopToken::default()];
        let sibling = enter(&source, &stops, 1);
        std::thread::scope(|scope| {
            let panicked = scope
                .spawn(|| {
                    let _participation = enter(&source, &stops, 0);
                    let _core = source.lock();
                    panic!("output failed while holding the source");
                })
                .join();
            assert!(panicked.is_err());
        });
        assert!(source.poisoned());
        assert!(stops[1].is_stopped(), "the waiting sibling is stopped");
        drop(sibling);
        assert!(source.take_completion().is_none());
    }

    /// The OS refusing an output thread fails that output, not the process:
    /// the failure is reported and returned, its slot is left, and the
    /// siblings run and retire the source.
    #[test]
    fn a_refused_output_thread_fails_its_output_without_a_panic() {
        let source = source(3);
        let stops = [
            StopToken::default(),
            StopToken::default(),
            StopToken::default(),
        ];
        let ran = Mutex::new(Vec::new());
        let reported = Mutex::new(Vec::new());
        let failures = run_participants(
            vec![(); 3],
            |()| false,
            |index| {
                source.join(index)?;
                Ok(Participation {
                    source: &source,
                    index,
                    stops: &stops,
                })
            },
            |index, (), joined| {
                drop(joined);
                ran.lock().expect("test lock").push(index);
                Ok(())
            },
            |index, error| {
                reported.lock().expect("test lock").push(index);
                error
            },
            &Spawner { refuse: Some(1) },
        );
        assert_eq!(
            failures
                .into_iter()
                .map(|(index, error)| (index, error.to_string()))
                .collect::<Vec<_>>(),
            [(
                1,
                "shared output thread spawn: thread spawn refused by the test".to_owned()
            )]
        );
        assert_eq!(*reported.lock().expect("test lock"), [1]);
        let mut ran = ran.into_inner().expect("test lock");
        ran.sort_unstable();
        assert_eq!(ran, [0, 2], "the siblings ran");
        assert!(
            source
                .take_completion()
                .expect("the refused output left its slot, the last sibling retired")
                .result
                .is_ok()
        );
    }

    /// A refused join reports the failed output, and its siblings run and
    /// retire the source (не запускался).
    #[test]
    fn a_refused_join_reports_the_failed_output() {
        let source = source(3);
        let stops = [
            StopToken::default(),
            StopToken::default(),
            StopToken::default(),
        ];
        let ran = Mutex::new(Vec::new());
        let reported = Mutex::new(Vec::new());
        let join_error = "join refused by the test";
        let failures = run_participants(
            vec![(); 3],
            |()| false,
            |index| {
                if index == 1 {
                    return Err(invalid(join_error));
                }
                Ok(enter(&source, &stops, index))
            },
            |index, (), joined| {
                drop(joined.expect("the sibling joined before running"));
                ran.lock().expect("test lock").push(index);
                Ok(())
            },
            |index, error| {
                reported.lock().expect("test lock").push(index);
                anyhow::anyhow!("reported: {error}")
            },
            &Spawner::default(),
        );
        assert_eq!(*reported.lock().expect("test lock"), [1]);
        assert_eq!(
            failures
                .into_iter()
                .map(|(index, error)| (index, error.to_string()))
                .collect::<Vec<_>>(),
            [(1, format!("reported: {}", invalid(join_error)))]
        );
        let mut ran = ran.into_inner().expect("test lock");
        ran.sort_unstable();
        assert_eq!(ran, [0, 2], "the siblings ran");
        assert!(
            source
                .take_completion()
                .expect("the last sibling retired the source")
                .result
                .is_ok()
        );
    }

    /// External stop reaches participants that have no presenter to wake.
    #[test]
    fn external_stop_ends_every_participant() {
        let stops = vec![StopToken::default(), StopToken::default()];
        let external = StopToken::default();
        let _registration = external.register_waker(Waker::from(Arc::new(StopAll {
            external: external.clone(),
            participants: stops.clone(),
        })));
        assert!(
            !stops.iter().any(StopToken::is_stopped),
            "registration wakes, but is not a stop"
        );
        external.stop();
        assert!(stops.iter().all(StopToken::is_stopped));
    }

    #[test]
    fn a_lone_output_fails_with_its_own_error() {
        let unavailable = || anyhow::Error::from(PlatformError::OutputUnavailable("DP-1".into()));
        let lone = outputs_error(vec![(0, unavailable())], false);
        assert!(matches!(
            lone.downcast_ref(),
            Some(PlatformError::OutputUnavailable(name)) if name == "DP-1"
        ));
        let several = outputs_error(vec![(0, unavailable()), (2, unavailable())], true);
        assert_eq!(
            several.to_string(),
            "output 0: output \"DP-1\" is not available; output 2: output \"DP-1\" is not available"
        );
    }
}
