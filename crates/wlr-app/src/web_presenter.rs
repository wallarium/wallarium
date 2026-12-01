//! Presents Web wallpaper on one surface in an independent worker.
//!
//! Independent Scene and Video use `shared_host::single::run_single`.
//! The browser owns wallpaper playback time.
//! The manager protocol is shared with `OutputControl::Single` through
//! `shared_host::single::worker` (decision `web/thin-web-presenter`).

use crate::output_sink::{Acquisition, SurfaceState};
use crate::shared_host::single::worker;
use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
        mpsc::SyncSender,
    },
    time::Duration,
};
use wlr_platform::{FactoryError, NativeTarget, PresentOutcome, Presenter, SurfaceSize};
use wlr_render::{Gpu, RenderError};

/// Samples manager media on the managed Web update path. The renderer compares
/// complete snapshots, so replacing an unsent update cannot lose a part change.
#[cfg(target_os = "linux")]
#[derive(Default)]
pub(crate) struct WebMedia {
    seen: u64,
    delivery: crate::media::Delivery,
    cover: Option<u64>,
    snapshot: wlr_web::CefMediaSnapshot,
}

#[cfg(target_os = "linux")]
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

struct WebCompletion {
    sender: SyncSender<crate::web::WebRetiredPacket>,
    lost: Arc<AtomicU64>,
}

static MEASUREMENT_RENDERER: AtomicU64 = AtomicU64::new(0);

struct MeasurementState {
    clock: crate::measurement::Clock,
    renderer_generation: Option<u64>,
    visual: Option<wlr_platform::VisualBinding>,
    source: Option<wlr_platform::measurement::SourceIdentity>,
    uploads: u64,
    fault: Option<wlr_platform::measurement::Fault>,
    submitted: Option<wlr_platform::MeasurementSubmission>,
}

impl MeasurementState {
    fn new(clock: crate::measurement::Clock) -> Self {
        let generation = MEASUREMENT_RENDERER
            .try_update(Ordering::AcqRel, Ordering::Acquire, |value| {
                value.checked_add(1)
            })
            .ok()
            .map(|value| value + 1);
        Self {
            clock,
            renderer_generation: generation,
            visual: None,
            source: None,
            uploads: 0,
            fault: generation
                .is_none()
                .then_some(wlr_platform::measurement::Fault::GenerationOverflow),
            submitted: None,
        }
    }
    fn uploaded(&mut self, source: Option<wlr_platform::measurement::SourceIdentity>) {
        match self.uploads.checked_add(1) {
            Some(value) => self.uploads = value,
            None => {
                self.fault
                    .get_or_insert(wlr_platform::measurement::Fault::CounterOverflow);
            }
        }
        self.source = source;
    }
    fn identity(
        &self,
    ) -> Result<wlr_platform::measurement::MeasurementIdentity, wlr_platform::measurement::Fault>
    {
        use wlr_platform::measurement::{Fault, MeasurementIdentity};
        if let Some(fault) = self.fault {
            return Err(fault);
        }
        Ok(MeasurementIdentity {
            visual: self.visual.ok_or(Fault::CaptureFailed)?,
            renderer_generation: self.renderer_generation.ok_or(Fault::GenerationOverflow)?,
            source: self.source.ok_or(Fault::CaptureFailed)?,
        })
    }
    fn submitted(
        &mut self,
        stamp: Result<wlr_platform::measurement::MonotonicStamp, wlr_platform::measurement::Fault>,
    ) {
        // Refresh for every successful queue.present, even a repeated texture.
        self.submitted = stamp
            .and_then(|stamp| {
                Ok(wlr_platform::MeasurementSubmission {
                    stamp,
                    identity: self.identity()?,
                })
            })
            .ok();
    }
}

fn web_measurement_identity(
    identity: wlr_web::CefFrameIdentity,
) -> wlr_platform::measurement::SourceIdentity {
    wlr_platform::measurement::SourceIdentity::Web {
        instance: identity.instance().get(),
        epoch: identity.transport_epoch(),
        viewport_generation: identity.viewport_generation(),
        document_revision: identity.document_revision().get(),
        property_revision: identity.property_revision().get(),
    }
}

pub struct WebPresenter {
    // A native sink's owned Arc<NativeTarget> keeps the native handles alive.
    sink: crate::output_sink::OutputSink,
    renderer: wlr_render::FrameRenderer,
    playback: Box<crate::web::WebPlayback>,
    ready: bool,
    gpu: Arc<Gpu>,
    config: wgpu::SurfaceConfiguration,
    surface_state: SurfaceState,
    trace_desktop: bool,
    diagnostic_native_completion: Option<std::time::Instant>,
    management: Option<crate::manager::WorkerControl>,
    pointer_policy: wlr_platform::PointerPolicy,
    pointer_stop: Option<wlr_platform::StopToken>,
    surface_input: crate::pointer_input::SurfaceAdmission,
    submission_request: worker::SubmissionRequest,
    managed_identity: Option<ManagedWebIdentity>,
    managed_web_upload: Option<WebPaintReceipt>,
    managed_web_activated: Option<wlr_web::CefActivationReceipt>,
    visual_fenced: bool,
    /// Last binding the platform delivered to this presenter (one native
    /// target): restated with every new configure sequence (decision `manager/worker-visual-state-per-configure`).
    visual_bound: Option<wlr_platform::VisualBinding>,
    /// Why surface-local pointer input cannot be delivered on this target
    /// (X11), reported to the manager once when a session asked for it.
    pointer_unavailable: Option<&'static str>,
    pointer_reported: bool,
    desktop_paused: bool,
    web_completion: Option<WebCompletion>,
    measurement: Option<MeasurementState>,
    cadence: crate::presentation::Demand,
    cadence_trace: Option<crate::presentation::Trace>,
    /// Effective user properties of this session, for changes in place.
    properties: Option<crate::live_properties::LiveProperties>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ManagedWebIdentity {
    document: Option<wlr_web::CefDocumentState>,
    activation: Option<wlr_web::CefActivationState>,
}

#[derive(Debug, Clone, Copy)]
struct PublicationReceipt<I, R> {
    identity: I,
    sequence: u64,
    capture: Option<R>,
}

type WebPaintReceipt = PublicationReceipt<wlr_web::CefFrameIdentity, wlr_web::CefActivationReceipt>;

#[derive(Debug, Clone, Copy)]
enum Publication<I, R> {
    Pending,
    Ordinary {
        identity: I,
        through_sequence: u64,
    },
    Capture {
        identity: I,
        sequence: u64,
        receipt: R,
    },
}

type WebPublication = Publication<wlr_web::CefFrameIdentity, wlr_web::CefActivationReceipt>;

// A named capture matches one exact receipt/sequence. Ordinary stream admission
// has only document/user/viewport provenance, without a General frame stamp.
fn publication_ready<I: PartialEq, R: PartialEq>(
    publication: Publication<I, R>,
    frame: Option<PublicationReceipt<I, R>>,
) -> bool {
    match (publication, frame) {
        (
            Publication::Ordinary {
                identity,
                through_sequence,
            },
            Some(frame),
        ) => frame.identity == identity && frame.sequence >= through_sequence,
        (
            Publication::Capture {
                identity,
                sequence,
                receipt,
            },
            Some(frame),
        ) => {
            frame.identity == identity
                && frame.sequence == sequence
                && frame.capture == Some(receipt)
        }
        _ => false,
    }
}

fn web_publication(
    playback: &crate::web::WebPlayback,
    activated: Option<wlr_web::CefActivationReceipt>,
) -> WebPublication {
    let document = match playback.document_state() {
        Some(wlr_web::CefDocumentState::Ready {
            identity,
            through_sequence,
        }) => Some((identity, through_sequence)),
        _ => None,
    };
    let activation = match playback.activation_state() {
        Some(wlr_web::CefActivationState::NoListenerReady {
            identity,
            through_sequence,
        }) => Publication::Ordinary {
            identity,
            through_sequence,
        },
        Some(wlr_web::CefActivationState::Captured(receipt)) => Publication::Capture {
            identity: receipt.frame_identity(),
            sequence: receipt.sequence(),
            receipt,
        },
        _ => Publication::Pending,
    };
    current_publication(document, activation, activated)
}

fn current_publication<I: PartialEq, R: Copy + PartialEq>(
    document: Option<(I, u64)>,
    activation: Publication<I, R>,
    activated: Option<R>,
) -> Publication<I, R> {
    match (document, activation) {
        (
            Some((identity, through_sequence)),
            Publication::Ordinary {
                identity: eligible,
                through_sequence: eligible_sequence,
            },
        ) if eligible == identity => Publication::Ordinary {
            identity,
            through_sequence: through_sequence.max(eligible_sequence),
        },
        (
            Some((identity, through_sequence)),
            Publication::Capture {
                identity: captured,
                sequence,
                receipt,
            },
        ) if captured == identity => {
            if activated == Some(receipt) {
                Publication::Ordinary {
                    identity,
                    through_sequence,
                }
            } else if sequence >= through_sequence {
                Publication::Capture {
                    identity,
                    sequence,
                    receipt,
                }
            } else {
                Publication::Pending
            }
        }
        _ => Publication::Pending,
    }
}

fn web_publication_ready(
    playback: &crate::web::WebPlayback,
    activated: Option<wlr_web::CefActivationReceipt>,
    frame: Option<WebPaintReceipt>,
) -> bool {
    publication_ready(web_publication(playback, activated), frame)
}

fn reject_ineligible_paint<I: Copy + PartialEq, R: Copy + PartialEq>(
    publication: Publication<I, R>,
    uploaded: &mut Option<PublicationReceipt<I, R>>,
    ready: &mut bool,
    recycle: impl FnOnce() -> Result<(), RenderError>,
) -> Result<(), RenderError> {
    recycle()?;
    // Rejecting an old queued paint must not erase a still-valid GPU upload or
    // close the already-prepared source's only route to its next presentation.
    *ready = publication_ready(publication, *uploaded);
    if !*ready {
        *uploaded = None;
    }
    Ok(())
}

struct ManagedWebUpload<'a> {
    uploaded: &'a mut Option<WebPaintReceipt>,
    activated: Option<wlr_web::CefActivationReceipt>,
}

fn update_resize_publication<I, R>(
    current: [u32; 2],
    requested: [u32; 2],
    viewport_changed: bool,
    uploaded: &mut Option<PublicationReceipt<I, R>>,
    activated: &mut Option<R>,
) -> bool {
    if viewport_changed {
        *uploaded = None;
        *activated = None;
    }
    // A physical-only resize can re-render the retained source texture. A
    // repeated configure must not discard its unique capture or reprepare it.
    current != requested || viewport_changed
}

enum FrameAcquisition<T> {
    Ready(T),
    Timeout,
    Occluded,
    Outdated,
    Lost,
}

// Keep deferred GPU work behind successful acquisition. The small closure seam
// lets the same production ordering be checked without a compositor or GPU.
fn present_ready<T>(
    has_pixels: bool,
    acquire: impl FnOnce() -> Result<FrameAcquisition<T>, RenderError>,
    submit: impl FnOnce(T) -> Result<bool, RenderError>,
) -> Result<PresentOutcome, RenderError> {
    if !has_pixels {
        return Ok(PresentOutcome::Skipped);
    }
    match acquire()? {
        FrameAcquisition::Ready(frame) => Ok(if submit(frame)? {
            PresentOutcome::Presented
        } else {
            PresentOutcome::Skipped
        }),
        FrameAcquisition::Lost => Ok(PresentOutcome::SurfaceLost),
        FrameAcquisition::Timeout | FrameAcquisition::Occluded | FrameAcquisition::Outdated => {
            Ok(PresentOutcome::Skipped)
        }
    }
}

fn finish_factory(
    result: Result<WebPresenter, RenderError>,
    source_retained: bool,
    cleanup: anyhow::Result<()>,
) -> Result<WebPresenter, FactoryError<RenderError>> {
    if let Err(cleanup) = cleanup {
        return Err(FactoryError::Fatal(RenderError::Initialization(
            match result {
                Ok(_) => format!("factory cleanup: {cleanup:#}"),
                Err(primary) => format!("{primary}; additionally, factory cleanup: {cleanup:#}"),
            },
        )));
    }
    result.map_err(|error| {
        if source_retained && matches!(error, RenderError::CompatibleSurfaceUnavailable(_)) {
            FactoryError::CleanSurfaceCancelled(error)
        } else {
            FactoryError::Fatal(error)
        }
    })
}

/// The pointer degradation a session reports: only when it asked for
/// surface-local input and the target cannot deliver it.
fn pointer_degradation(
    policy: wlr_platform::PointerPolicy,
    unavailable: Option<&'static str>,
) -> Option<&'static str> {
    unavailable.filter(|_| policy == wlr_platform::PointerPolicy::SurfaceLocal)
}

impl WebPresenter {
    pub fn new(
        target: Arc<NativeTarget>,
        size: SurfaceSize,
        playback: Box<crate::web::WebPlayback>,
    ) -> Result<Self, FactoryError<RenderError>> {
        let mut playback = Some(playback);
        let result = Self::prepare(target.into(), size, &mut playback);
        let source_retained = playback.is_some();
        let cleanup = playback.map_or(Ok(()), |mut playback| playback.stop());
        finish_factory(result, source_retained, cleanup)
    }

    fn prepare(
        target: crate::output_sink::OutputTarget,
        size: SurfaceSize,
        playback: &mut Option<Box<crate::web::WebPlayback>>,
    ) -> Result<Self, RenderError> {
        let instance = Gpu::instance();
        let pointer_unavailable = target.pointer_input_unavailable();
        let sink = crate::output_sink::OutputSink::create(&instance, target)?;
        let policy = crate::gpu_policy::process()
            .map_err(|error| RenderError::Initialization(format!("{error:#}")))?;
        let gpu = Arc::new(Gpu::new_on(
            instance,
            sink.compatible_surface(),
            policy.pci_address(),
        )?);
        if let Some(playback) = playback.as_ref() {
            playback.bind_gpu(&gpu);
        }
        policy.report_adapter(&gpu);
        let caps = sink.capabilities(&gpu.adapter);
        if caps.formats.is_empty() {
            return Err(RenderError::CompatibleSurfaceUnavailable(
                "empty surface capabilities".into(),
            ));
        }
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|f| {
                matches!(
                    f,
                    wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Rgba8Unorm
                )
            })
            .ok_or_else(|| {
                RenderError::Initialization("surface lacks encoded RGBA/BGRA8 output".into())
            })?;
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            color_space: wgpu::SurfaceColorSpace::Auto,
            width: size.physical.width,
            height: size.physical.height,
            present_mode: wgpu::PresentMode::Fifo,
            desired_maximum_frame_latency: 2,
            alpha_mode: wgpu::CompositeAlphaMode::Opaque,
            view_formats: vec![],
        };
        sink.configure(&gpu, &config)?.require_configured()?;
        let playback = playback
            .take()
            .expect("Web source consumed only after GPU preparation");
        let renderer = wlr_render::FrameRenderer::new(&gpu, format)?;
        Ok(Self {
            sink,
            renderer,
            playback,
            ready: false,
            gpu,
            config,
            surface_state: SurfaceState::Configured,
            trace_desktop: std::env::var_os("WLR_DESKTOP_TRACE").is_some(),
            diagnostic_native_completion: None,
            management: None,
            pointer_policy: wlr_platform::PointerPolicy::Passthrough,
            pointer_stop: None,
            surface_input: crate::pointer_input::SurfaceAdmission::default(),
            submission_request: worker::SubmissionRequest::default(),
            managed_identity: None,
            managed_web_upload: None,
            managed_web_activated: None,
            visual_fenced: false,
            visual_bound: None,
            pointer_unavailable,
            pointer_reported: false,
            desktop_paused: false,
            web_completion: None,
            measurement: None,
            cadence: crate::presentation::Demand::default(),
            cadence_trace: None,
            properties: None,
        })
    }

    /// Enables in-place property changes for this session.
    pub(crate) fn with_properties(
        mut self,
        properties: crate::live_properties::LiveProperties,
    ) -> Self {
        self.properties = Some(properties);
        self
    }

    /// Applies one user property to the running session (see `live_properties`).
    pub(crate) fn apply_property(
        &mut self,
        name: &str,
        value: &wlr_content::PropertyValue,
    ) -> wlr_content::ApplyOutcome {
        use crate::live_properties::LiveTarget;
        let Some(properties) = &mut self.properties else {
            return wlr_content::ApplyOutcome::NeedsReprepare;
        };
        properties.apply(LiveTarget::Web(&mut self.playback), name, value)
    }

    /// Applies the changes the manager sent since the last frame.
    fn apply_property_changes(&mut self) {
        let Some(control) = self.management.clone() else {
            return;
        };
        crate::live_properties::apply_property_changes(&control, |change| {
            self.apply_property(&change.name, &change.value)
        });
    }

    /// A recreated presenter starts from the prepared values; replay the
    /// changes this worker already applied in place.
    fn replay_properties(&mut self) {
        let Some(control) = self.management.clone() else {
            return;
        };
        crate::live_properties::replay_applied_properties(&control, |name, value| {
            self.apply_property(name, value)
        });
    }

    pub(crate) fn with_presentation(mut self, mode: crate::presentation::Mode, cap: u32) -> Self {
        self.cadence.set_mode(mode);
        self.cadence_trace = crate::presentation::Trace::enabled(cap);
        self
    }

    pub(crate) fn with_measurement(mut self, clock: crate::measurement::Clock) -> Self {
        self.measurement = Some(MeasurementState::new(clock));
        self
    }

    pub(crate) fn with_pointer_policy(
        mut self,
        policy: wlr_platform::PointerPolicy,
        stop: &wlr_platform::StopToken,
    ) -> Self {
        self.pointer_policy = policy;
        // The presenter observes the same external cancellation for its lifetime.
        self.pointer_stop =
            (policy == wlr_platform::PointerPolicy::SurfaceLocal).then(|| stop.clone());
        self
    }

    pub(crate) fn with_web_completion(
        mut self,
        sender: SyncSender<crate::web::WebRetiredPacket>,
        lost: Arc<AtomicU64>,
    ) -> Self {
        self.web_completion = Some(WebCompletion { sender, lost });
        self
    }

    fn finish_web_completion(&mut self, clean: bool) {
        let Some(completion) = self.web_completion.take() else {
            return;
        };
        let packet = if clean {
            self.playback.take_retired_packet()
        } else {
            None
        };
        if packet.is_none_or(|packet| completion.sender.try_send(packet).is_err()) {
            let _ = completion
                .lost
                .try_update(Ordering::AcqRel, Ordering::Acquire, |lost| {
                    Some(lost.saturating_add(1))
                });
        }
    }

    pub fn managed(
        mut self,
        control: crate::manager::WorkerControl,
    ) -> Result<Self, FactoryError<RenderError>> {
        self.management = Some(control);
        if let Err(error) = self
            .management
            .as_ref()
            .expect("managed owner installed")
            .geometry_changed(None)
        {
            self.final_retirement();
            let cleanup = self.shutdown();
            return Err(FactoryError::Fatal(RenderError::Initialization(format!(
                "managed presenter initialization: {error:#}; cleanup: {cleanup:?}"
            ))));
        }
        self.replay_properties();
        Ok(self)
    }

    /// The binding a new configure sequence restates ([`worker::restated`]).
    fn restated_visual(
        &self,
        size: Option<wlr_platform::SurfaceSize>,
    ) -> Option<(wlr_platform::VisualBinding, bool)> {
        worker::restated(self.visual_bound, size, false)
    }

    fn prepare_managed_frame(&mut self) -> Result<(), RenderError> {
        let Some(control) = &self.management else {
            return Ok(());
        };
        let source_identity = ManagedWebIdentity {
            document: self.playback.document_state(),
            activation: self.playback.activation_state(),
        };
        if worker::source_changed(&mut self.managed_identity, source_identity) {
            self.managed_web_upload = None;
            self.managed_web_activated = None;
            control
                .geometry_changed(self.restated_visual(None))
                .map_err(|error| RenderError::Initialization(error.to_string()))?;
            self.ready = false;
        }
        if matches!(
            web_publication(&self.playback, self.managed_web_activated),
            Publication::Pending
        ) {
            if let Some(paint) = self.playback.take_frame() {
                self.playback
                    .recycle_paint(paint)
                    .map_err(|error| RenderError::Input(error.to_string()))?;
            }
            self.ready = false;
            return Ok(());
        }
        if !control.needs_preparation() {
            return Ok(());
        }
        if !(self.ready || self.playback.has_frame()) {
            return Ok(());
        }
        if let Some(content) = upload_pending(
            &mut self.renderer,
            &mut self.playback,
            &mut self.ready,
            &self.gpu,
            Some(ManagedWebUpload {
                uploaded: &mut self.managed_web_upload,
                activated: self.managed_web_activated,
            }),
            self.measurement.as_mut(),
        )? {
            self.cadence.publication(content).map_err(cadence_error)?;
        }
        if !web_publication_ready(
            &self.playback,
            self.managed_web_activated,
            self.managed_web_upload,
        ) {
            return Ok(());
        }
        let size = [self.config.width, self.config.height];
        let pixels = self.renderer.capture(&self.gpu, size)?;
        control
            .prepared(size[0], size[1], pixels.len())
            .map_err(|error| RenderError::Initialization(error.to_string()))
    }
}

fn upload_pending(
    renderer: &mut wlr_render::FrameRenderer,
    playback: &mut crate::web::WebPlayback,
    ready: &mut bool,
    gpu: &Gpu,
    mut managed_web: Option<ManagedWebUpload<'_>>,
    measurement: Option<&mut MeasurementState>,
) -> Result<Option<crate::presentation::Content>, RenderError> {
    let Some(mut paint) = playback.take_frame() else {
        return Ok(None);
    };
    let provenance = paint.source_identity().map(|identity| WebPaintReceipt {
        identity,
        sequence: paint.sequence,
        capture: paint.activation_receipt(),
    });
    if let Some(managed) = &mut managed_web {
        let publication = web_publication(playback, managed.activated);
        if !publication_ready(publication, provenance) {
            reject_ineligible_paint(publication, managed.uploaded, ready, || {
                playback
                    .recycle_paint(paint)
                    .map_err(|error| RenderError::Input(error.to_string()))
            })?;
            // Pending/older paints are expected while a new General capture
            // is being published. Return the credit and keep the active texture.
            return Ok(None);
        }
    }
    let content = crate::presentation::Content::Web {
        source: paint.source_identity().map(|identity| {
            [
                identity.instance().get(),
                identity.transport_epoch(),
                identity.viewport_generation(),
                identity.document_revision().get(),
                identity.property_revision().get(),
            ]
        }),
        viewport: paint.generation,
        sequence: paint.sequence,
    };
    let started = std::time::Instant::now();
    let region = playback.upload_region(&paint);
    let uploaded = upload_web_paint(renderer, gpu, playback, &paint, region);
    if let Ok(bytes) = uploaded {
        playback.record_renderer_upload(&mut paint, bytes, started.elapsed());
    }
    // The GPU slot-to-canvas copy has been submitted before this ACK. The copy
    // worker uses the same queue, so a subsequent slot write follows that read.
    let recycled = playback
        .recycle_paint(paint)
        .map_err(|error| RenderError::Input(error.to_string()));
    uploaded?;
    if let Some(measurement) = measurement {
        measurement.uploaded(provenance.map(|paint| web_measurement_identity(paint.identity)));
    }
    recycled?;
    if let Some(managed) = managed_web {
        *managed.uploaded = provenance;
    }
    *ready = true;
    Ok(Some(content))
}

/// Copies a leased Web paint into the renderer canvas before the caller recycles it.
pub(crate) fn upload_web_paint(
    renderer: &mut wlr_render::FrameRenderer,
    gpu: &Gpu,
    playback: &crate::web::WebPlayback,
    paint: &wlr_web::OwnedPaint,
    region: Option<[u32; 4]>,
) -> Result<u64, RenderError> {
    #[cfg(not(target_os = "linux"))]
    let _ = playback;

    upload_paint(
        renderer,
        gpu,
        || crate::web::view(paint),
        region,
        #[cfg(target_os = "linux")]
        paint.gpu_slot(),
        #[cfg(target_os = "linux")]
        |index| playback.gpu_slot_texture(index),
    )
}

fn upload_paint<'paint>(
    renderer: &mut wlr_render::FrameRenderer,
    gpu: &Gpu,
    cpu_view: impl FnOnce() -> Result<wlr_content::CpuFrameView<'paint>, RenderError>,
    region: Option<[u32; 4]>,
    #[cfg(target_os = "linux")] slot: Option<wlr_web::GpuSlot>,
    #[cfg(target_os = "linux")] lookup: impl FnOnce(usize) -> Option<(wgpu::Texture, [u32; 2])>,
) -> Result<u64, RenderError> {
    #[cfg(target_os = "linux")]
    if let Some((texture, extent)) = gpu_paint_texture(slot, lookup)? {
        return renderer.present_web_texture(gpu, &texture, extent);
    }
    renderer.upload_region(gpu, cpu_view()?, region)
}

#[cfg(target_os = "linux")]
fn gpu_paint_texture(
    slot: Option<wlr_web::GpuSlot>,
    lookup: impl FnOnce(usize) -> Option<(wgpu::Texture, [u32; 2])>,
) -> Result<Option<(wgpu::Texture, [u32; 2])>, RenderError> {
    slot.map(|slot| {
        lookup(slot.index)
            .filter(|(_, extent)| *extent == slot.extent)
            .ok_or_else(|| {
                RenderError::Input(format!(
                    "Web GPU slot {} has no texture for extent {:?}",
                    slot.index, slot.extent
                ))
            })
    })
    .transpose()
}

fn cadence_error(error: &'static str) -> RenderError {
    RenderError::Input(error.into())
}

impl Presenter for WebPresenter {
    type Error = RenderError;
    fn capture_measurement_endpoint(
        &mut self,
        _phase: wlr_platform::measurement::Phase,
        native: wlr_platform::measurement::NativeCounters,
    ) -> Result<wlr_platform::measurement::CapturedEndpoint, wlr_platform::measurement::Fault> {
        use wlr_platform::measurement::{CapturedEndpoint, Fault, NativeCounters, ReadBracket};
        let state = self.measurement.as_ref().ok_or(Fault::CaptureFailed)?;
        let before = state.clock.read()?;
        let identity = state.identity()?;
        let current = web_measurement_identity(
            self.playback
                .measurement_source_identity()
                .ok_or(Fault::CaptureFailed)?,
        );
        if current != identity.source {
            return Err(Fault::IdentityChanged);
        }
        let after = state.clock.read()?;
        Ok(CapturedEndpoint::new(
            ReadBracket::new(before, after)?,
            identity,
            NativeCounters {
                source_uploads: state.uploads,
                ..native
            },
        ))
    }
    fn measurement_submission(&self) -> Option<wlr_platform::MeasurementSubmission> {
        self.measurement.as_ref().and_then(|state| state.submitted)
    }
    fn diagnostic_native_completion(&self) -> Option<std::time::Instant> {
        self.diagnostic_native_completion
    }
    fn visual_state(&mut self, binding: wlr_platform::VisualBinding) -> Result<(), RenderError> {
        self.diagnostic_native_completion = None;
        self.visual_bound = Some(binding);
        if let Some(measurement) = &mut self.measurement {
            measurement.visual = Some(binding);
        }
        if let Some(control) = &self.management
            && !self.pointer_reported
            && let Some(reason) = pointer_degradation(self.pointer_policy, self.pointer_unavailable)
        {
            self.pointer_reported = true;
            if let Err(error) = control.pointer_unavailable(reason) {
                // Status only: presentation does not depend on the report.
                eprintln!("pointer degradation not reported: {error:#}");
            }
        }
        if let Some(control) = &self.management {
            control
                .visual_state(binding, false)
                .map_err(|error| RenderError::Input(error.to_string()))?;
        }
        Ok(())
    }
    fn take_visual_withdrawal_request(&mut self) -> Option<wlr_platform::VisualWithdrawalRequest> {
        self.management
            .as_ref()
            .and_then(crate::manager::WorkerControl::take_visual_withdrawal)
    }
    fn fence_visual(
        &mut self,
        request: wlr_platform::VisualWithdrawalRequest,
    ) -> Result<wlr_platform::VisualFence, RenderError> {
        // This event thread is the only WSI writer. present owns each acquired
        // SurfaceTexture within its call; none can survive this permanent fence.
        self.visual_fenced = true;
        self.diagnostic_native_completion = None;
        let Some(control) = &self.management else {
            return Ok(wlr_platform::VisualFence::Unsupported);
        };
        worker::fence(control, request, false)
            .map_err(|error| RenderError::Input(error.to_string()))
    }
    fn visual_withdrawn(
        &mut self,
        receipt: wlr_platform::VisualWithdrawalReceipt,
    ) -> Result<(), RenderError> {
        self.management
            .as_ref()
            .ok_or_else(|| RenderError::Input("unmanaged visual withdrawal".into()))?
            .visual_withdrawn(receipt)
            .map_err(|error| RenderError::Input(error.to_string()))
    }
    fn surface_input(&mut self, event: wlr_platform::SurfaceInputEvent) -> Result<(), RenderError> {
        if self.visual_fenced {
            return Ok(());
        }
        if self.pointer_policy != wlr_platform::PointerPolicy::SurfaceLocal {
            return Ok(());
        }
        let playback = &mut self.playback;
        if self
            .pointer_stop
            .as_ref()
            .is_some_and(wlr_platform::StopToken::is_stopped)
        {
            self.surface_input.withdraw();
            return playback
                .cancel_surface_pointer()
                .map_err(|error| RenderError::Input(error.to_string()));
        }
        let result = match event {
            wlr_platform::SurfaceInputEvent::Geometry(geometry) => {
                if self.surface_input.geometry(geometry) {
                    playback.cancel_surface_pointer()
                } else {
                    Ok(())
                }
            }
            wlr_platform::SurfaceInputEvent::Pointer(event) => {
                // Stale native input must never acquire today's Web target.
                if !self.surface_input.accept(&event) {
                    return Ok(());
                }
                let result = playback.surface_pointer(event);
                if matches!(
                    event.kind,
                    wlr_platform::SurfacePointerKind::Cancel {
                        reason: wlr_platform::PointerCancelReason::GeometryChanged
                            | wlr_platform::PointerCancelReason::SurfaceLost
                    }
                ) {
                    self.surface_input.withdraw();
                }
                result
            }
        };
        result.map_err(|error| RenderError::Input(error.to_string()))
    }
    fn take_submission_request(&mut self) -> bool {
        if self.visual_fenced {
            return false;
        }
        if self.surface_state == SurfaceState::Lost {
            return true;
        }
        let requested = self.submission_request.take(self.management.as_ref());
        if requested {
            // The identity is a bounded manager ticket; mark demand as well as
            // permission, without treating it as a content/submission ACK.
            // Overflow is sticky in Demand and becomes a typed frame error;
            // this nonfallible permission hook must never panic or clear it.
            let _ = self
                .cadence
                .invalidate(crate::presentation::Invalidation::Activation);
        }
        // Geometry/outdated/initial demand must also recover permission when
        // an older surface's callback never arrives. The cap/backoff still gate
        // this one-shot request; successful content ACK remains separate.
        self.cadence.take_repaint_request() || requested
    }
    fn frame_pending(&self) -> bool {
        // A lost surface needs one present attempt even if the browser has no pixels.
        if self.surface_state == SurfaceState::Lost {
            return true;
        }
        if self.desktop_paused {
            return false;
        }
        let new_frame = self.playback.has_frame();
        self.cadence.pending(new_frame, self.ready || new_frame)
    }
    fn presentation_allowed(&self) -> bool {
        if self.surface_state == SurfaceState::Lost {
            return !self.visual_fenced;
        }
        if self.visual_fenced || self.desktop_paused {
            return false;
        }
        let playback = &self.playback;
        playback.desktop_presentation_allowed()
            && (self.ready || playback.has_frame())
            && self.management.as_ref().is_none_or(|control| {
                control.presentation_allowed()
                    && web_publication_ready(
                        playback,
                        self.managed_web_activated,
                        self.managed_web_upload,
                    )
            })
    }
    fn presentation_cap(&self) -> Option<u32> {
        // A `reduce` power policy; the pause path stays separate.
        self.management
            .as_ref()
            .and_then(crate::manager::WorkerControl::desktop_cap)
    }
    fn frame_interval_changed(&mut self, interval: Duration) {
        if let Some(control) = &self.management
            && let Err(error) = control.frame_interval(interval)
        {
            // Status only: presentation does not depend on the report.
            eprintln!("applied frame interval not reported: {error:#}");
        }
    }
    fn frame_stats_changed(&mut self, stats: wlr_platform::FrameStats) {
        if let Some(control) = &self.management
            && let Err(error) = control.frame_stats(stats)
        {
            // Status only: presentation does not depend on the report.
            eprintln!("measured frame rate not reported: {error:#}");
        }
    }
    fn desktop_stacking_changed(&mut self, stacking: wlr_platform::DesktopStacking) {
        if let Some(control) = &self.management
            && let Err(error) = control.desktop_stacking(stacking)
        {
            // Status only: presentation does not depend on the report.
            eprintln!("desktop stacking not reported: {error:#}");
        }
    }
    fn update_interval(&self) -> Duration {
        self.playback
            .update_interval()
            .min(Duration::from_millis(2))
    }
    fn update(&mut self, _elapsed: Duration) -> Result<(), RenderError> {
        self.gpu.ensure_device_available()?;
        if self.visual_fenced || self.surface_state == SurfaceState::Lost {
            return Ok(());
        }
        let paused = self
            .management
            .as_ref()
            .is_some_and(crate::manager::WorkerControl::desktop_paused);
        if self.desktop_paused != paused {
            self.playback
                .set_desktop_paused(paused)
                .map_err(|error| RenderError::Input(error.to_string()))?;
            self.ready = false;
            // No stale upload can be the first resumed present. Reuse the
            // existing configuration/native confirmation transaction.
            self.managed_web_upload = None;
            if !paused && let Some(control) = &self.management {
                control
                    .geometry_changed(self.restated_visual(None))
                    .map_err(|error| RenderError::Input(error.to_string()))?;
            }
            self.desktop_paused = paused;
        }
        self.apply_property_changes();
        if let Some(trace) = &mut self.cadence_trace {
            trace.emit(&self.cadence, false);
        }
        let update = if self.management.is_some() {
            self.playback.update_managed(self.managed_web_activated)
        } else {
            self.playback.update()
        };
        update.map_err(|error| RenderError::Input(error.to_string()))?;
        if self.desktop_paused {
            return Ok(());
        }
        self.prepare_managed_frame()
    }
    fn final_retirement(&mut self) {
        if let Some(control) = &self.management {
            control.mark_run_ending();
        }
    }
    fn shutdown(&mut self) -> Result<(), RenderError> {
        if let Some(trace) = &mut self.cadence_trace {
            trace.emit(&self.cadence, true);
        }
        self.managed_web_upload = None;
        self.managed_web_activated = None;
        let result = self
            .playback
            .stop_native(self.management.as_ref())
            .map_err(|error| RenderError::Initialization(format!("web shutdown: {error}")));
        self.finish_web_completion(result.is_ok());
        result
    }
    fn resize(&mut self, size: SurfaceSize) -> Result<(), RenderError> {
        if self.surface_state == SurfaceState::Lost {
            return Ok(());
        }
        self.diagnostic_native_completion = None;
        if self.visual_fenced {
            return Err(RenderError::Input(
                "resize after permanent visual fence".into(),
            ));
        }
        if size.physical.width == 0 || size.physical.height == 0 {
            return Ok(());
        }
        if size.physical.width > 8192 || size.physical.height > 8192 {
            return Err(RenderError::Input(
                "surface extent exceeds renderer profile".into(),
            ));
        }
        let viewport = crate::web::surface_viewport(size)
            .map_err(|error| RenderError::Input(error.to_string()))?;
        let viewport_changed = self
            .playback
            .resize_scaled(viewport)
            .map_err(|error| RenderError::Input(error.to_string()))?;
        if viewport_changed {
            self.ready = false;
        }
        if !update_resize_publication(
            [self.config.width, self.config.height],
            [size.physical.width, size.physical.height],
            viewport_changed,
            &mut self.managed_web_upload,
            &mut self.managed_web_activated,
        ) {
            return Ok(());
        }
        self.config.width = size.physical.width;
        self.config.height = size.physical.height;
        let state = self
            .surface_state
            .reconfigure(|| self.sink.configure(&self.gpu, &self.config))?;
        if state == SurfaceState::Lost {
            return Ok(());
        }
        self.cadence
            .invalidate(crate::presentation::Invalidation::Geometry)
            .map_err(cadence_error)?;
        if let Some(control) = &self.management {
            control
                .geometry_changed(self.restated_visual(Some(size)))
                .map_err(|error| RenderError::Initialization(error.to_string()))?;
        }
        Ok(())
    }
    fn present(&mut self, _elapsed: Duration) -> Result<PresentOutcome, RenderError> {
        // An observation belongs only to this call and the current surface.
        self.diagnostic_native_completion = None;
        if let Some(outcome) = self.surface_state.loss_outcome() {
            return Ok(outcome);
        }
        if self.visual_fenced {
            return Err(RenderError::Input(
                "presentation after permanent visual fence".into(),
            ));
        }
        let submission = self
            .management
            .as_ref()
            .map(crate::manager::WorkerControl::submission_identity);
        self.cadence.attempt().map_err(cadence_error)?;
        let began = std::time::Instant::now();
        let has_pixels = self.ready || self.playback.has_frame();
        let gpu = &self.gpu;
        let sink = &self.sink;
        let config = &self.config;
        let surface_state = &mut self.surface_state;
        let renderer = &mut self.renderer;
        let playback = &mut self.playback;
        let ready = &mut self.ready;
        let trace_desktop = self.trace_desktop;
        let mut native_completion = None;
        let managed_web = if self.management.is_some() {
            Some(ManagedWebUpload {
                uploaded: &mut self.managed_web_upload,
                activated: self.managed_web_activated,
            })
        } else {
            None
        };
        let measurement = &mut self.measurement;
        let cadence = &mut self.cadence;
        let reconfigured = std::cell::Cell::new(false);
        let mut acquired_in = Duration::ZERO;
        let outcome = present_ready(
            has_pixels,
            || {
                let acquire_started = std::time::Instant::now();
                let acquired = sink.acquire(gpu);
                acquired_in = acquire_started.elapsed();
                Ok(match acquired? {
                    Acquisition::Ready(frame) => FrameAcquisition::Ready(frame),
                    Acquisition::Timeout => FrameAcquisition::Timeout,
                    Acquisition::Occluded => FrameAcquisition::Occluded,
                    Acquisition::Lost => FrameAcquisition::Lost,
                    Acquisition::Outdated => {
                        match surface_state.reconfigure(|| sink.configure(gpu, config))? {
                            SurfaceState::Configured => {
                                reconfigured.set(true);
                                FrameAcquisition::Outdated
                            }
                            SurfaceState::Lost => FrameAcquisition::Lost,
                        }
                    }
                    Acquisition::Failed(error) => {
                        return Err(RenderError::Initialization(format!(
                            "surface acquire: {error}"
                        )));
                    }
                })
            },
            |mut frame| {
                // Keep the latest paint lease across skipped acquisitions.
                if let Some(content) = upload_pending(
                    renderer,
                    playback,
                    ready,
                    gpu,
                    managed_web,
                    measurement.as_mut(),
                )? {
                    cadence.publication(content).map_err(cadence_error)?;
                }
                if !cadence.pending(false, *ready) {
                    return Ok(false);
                }
                let submitted = cadence.submission().map_err(cadence_error)?;
                frame.produced_now();
                let view = frame.texture().create_view(&Default::default());
                renderer.render(gpu, &view, [config.width, config.height])?;
                sink.present(&gpu.queue, frame);
                gpu.ensure_device_available()?;
                if trace_desktop {
                    native_completion = Some(std::time::Instant::now());
                }
                cadence.submitted(submitted);
                if let Some(measurement) = measurement {
                    measurement.submitted(measurement.clock.read());
                }
                Ok(true)
            },
        )?;
        if reconfigured.get() {
            self.diagnostic_native_completion = None;
            self.cadence
                .invalidate(crate::presentation::Invalidation::Surface)
                .map_err(cadence_error)?;
        }
        self.playback
            .record_present_timing(acquired_in, began.elapsed());
        if outcome == PresentOutcome::Presented
            && let Some(control) = &self.management
        {
            let accepted = control
                .first_present_submitted(
                    submission.expect("managed submission identity captured before rendering"),
                )
                .map_err(|error| RenderError::Initialization(error.to_string()))?;
            if accepted
                && control.presentation_allowed()
                && let Some(wlr_web::CefActivationState::Captured(receipt)) =
                    self.playback.activation_state()
                && self.managed_web_upload.is_some_and(|uploaded| {
                    uploaded.capture == Some(receipt)
                        && uploaded.identity == receipt.frame_identity()
                        && uploaded.sequence == receipt.sequence()
                })
            {
                self.managed_web_activated = Some(receipt);
            }
        }
        if outcome == PresentOutcome::Presented {
            self.diagnostic_native_completion = native_completion;
        }
        Ok(outcome)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn gpu_paint_selection_requires_the_leased_slot() {
        assert!(
            gpu_paint_texture(None, |_| panic!("CPU paint has no GPU lease"))
                .unwrap()
                .is_none()
        );
        let slot = wlr_web::GpuSlot {
            index: 3,
            extent: [2, 1],
        };
        assert!(matches!(
            gpu_paint_texture(Some(slot), |index| {
                assert_eq!(index, 3);
                None
            }),
            Err(RenderError::Input(_))
        ));
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires an offscreen Vulkan adapter"]
    fn gpu_paint_publishes_the_canvas_used_by_capture() {
        let Ok(gpu) = Gpu::new(Gpu::instance(), None) else {
            eprintln!("skipped Web GPU capture test: no offscreen Vulkan device");
            return;
        };
        let mut renderer =
            wlr_render::FrameRenderer::new(&gpu, wgpu::TextureFormat::Rgba8Unorm).unwrap();
        let size = wgpu::Extent3d {
            width: 1,
            height: 1,
            depth_or_array_layers: 1,
        };
        let texture = gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("synthetic Web GPU slot"),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Bgra8Unorm,
            usage: wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        gpu.queue.write_texture(
            texture.as_image_copy(),
            &[57, 31, 17, 255],
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(4),
                rows_per_image: Some(1),
            },
            size,
        );
        let slot = wlr_web::GpuSlot {
            index: 3,
            extent: [1, 1],
        };
        assert!(renderer.publication().is_none());
        let bytes = upload_paint(
            &mut renderer,
            &gpu,
            || panic!("GPU paint must bypass the CPU upload"),
            None,
            Some(slot),
            |index| {
                assert_eq!(index, slot.index);
                Some((texture, slot.extent))
            },
        )
        .unwrap();
        assert_eq!(bytes, 4);
        assert!(renderer.publication().is_some());
        assert_eq!(
            renderer.capture(&gpu, slot.extent).unwrap(),
            [17, 31, 57, 255]
        );

        let paint = wlr_web::OwnedPaint {
            width: 1,
            height: 1,
            stride: 4,
            pixels: vec![15, 32, 60, 255].into(),
            timestamp: Duration::ZERO,
            sequence: 2,
            generation: 1,
        };
        let bytes = upload_paint(
            &mut renderer,
            &gpu,
            || crate::web::view(&paint),
            None,
            paint.gpu_slot(),
            |_| panic!("CPU paint must bypass the GPU slot lookup"),
        )
        .unwrap();
        assert_eq!(bytes, 4);
        assert_eq!(
            renderer.capture(&gpu, slot.extent).unwrap(),
            [60, 32, 15, 255]
        );
    }

    #[test]
    fn pointer_degradation_is_reported_only_for_a_surface_local_request() {
        use wlr_platform::PointerPolicy::{Passthrough, SurfaceLocal};
        let x11 = Some("x11 click-through");
        assert_eq!(pointer_degradation(SurfaceLocal, x11), x11);
        // Passthrough asked for nothing, so nothing is lost.
        assert_eq!(pointer_degradation(Passthrough, x11), None);
        // Wayland delivers pointer input.
        assert_eq!(pointer_degradation(SurfaceLocal, None), None);
    }

    #[test]
    fn duplicate_viewport_configure_preserves_capture_before_and_after_first_submit() {
        let identity = [1_u64, 2, 3, 4, 5];
        let capture = Publication::Capture {
            identity,
            sequence: 9,
            receipt: 700_u64,
        };
        let mut uploaded = Some(PublicationReceipt {
            identity,
            sequence: 9,
            capture: Some(700),
        });
        let mut submitted = None;
        assert!(!update_resize_publication(
            [64, 32],
            [64, 32],
            false,
            &mut uploaded,
            &mut submitted
        ));
        assert!(publication_ready(
            current_publication(Some((identity, 5)), capture, submitted),
            uploaded
        ));
        submitted = Some(700);
        assert!(!update_resize_publication(
            [64, 32],
            [64, 32],
            false,
            &mut uploaded,
            &mut submitted
        ));
        let ordinary = Some(PublicationReceipt {
            identity,
            sequence: 100,
            capture: None,
        });
        assert!(publication_ready(
            current_publication(Some((identity, 5)), capture, submitted),
            ordinary
        ));
        assert!(update_resize_publication(
            [64, 32],
            [65, 32],
            false,
            &mut uploaded,
            &mut submitted
        ));
        assert_eq!(uploaded.unwrap().sequence, 9);
        assert_eq!(submitted, Some(700));
        assert!(update_resize_publication(
            [65, 32],
            [65, 32],
            true,
            &mut uploaded,
            &mut submitted
        ));
        assert!(uploaded.is_none() && submitted.is_none());
    }

    #[test]
    fn rejected_paint_preserves_valid_upload_and_allows_the_next_matching_upload() {
        let a = [1_u64, 2, 3, 4, 5];
        let b = [1_u64, 2, 3, 4, 0];
        let witness: Publication<_, u64> = Publication::Ordinary {
            identity: a,
            through_sequence: 9,
        };
        let mut uploaded = Some(PublicationReceipt {
            identity: a,
            sequence: 10,
            capture: None,
        });
        let mut ready = true;
        let mut rejected = Some(PublicationReceipt {
            identity: b,
            sequence: 100,
            capture: None,
        });
        let mut recycled = 0;
        assert!(!publication_ready(witness, rejected));
        reject_ineligible_paint(witness, &mut uploaded, &mut ready, || {
            assert!(rejected.take().is_some());
            recycled += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!(recycled, 1);
        let mut later_upload_ran = false;
        let result = present_ready(
            ready && publication_ready(witness, uploaded),
            || Ok(FrameAcquisition::Ready(())),
            |()| {
                let matching = PublicationReceipt {
                    identity: a,
                    sequence: 101,
                    capture: None,
                };
                assert!(publication_ready(witness, Some(matching)));
                uploaded = Some(matching);
                later_upload_ran = true;
                Ok(true)
            },
        )
        .unwrap();
        assert_eq!(result, PresentOutcome::Presented);
        assert!(later_upload_ran);
        assert_eq!(uploaded.unwrap().sequence, 101);
    }

    #[test]
    fn activation_capture_requires_exact_receipt_and_sequence_until_first_submit() {
        let identity = [1_u64, 2, 3, 4, 5];
        let capture = Publication::Capture {
            identity,
            sequence: 9,
            receipt: 700_u64,
        };
        let paint = |sequence, receipt| {
            Some(PublicationReceipt {
                identity,
                sequence,
                capture: receipt,
            })
        };
        assert!(!publication_ready(
            Publication::Pending,
            paint(9, Some(700))
        ));
        assert!(!publication_ready(capture, None));
        assert!(!publication_ready(capture, paint(100, Some(700))));
        assert!(!publication_ready(capture, paint(9, Some(701))));
        assert!(!publication_ready(capture, paint(9, None)));
        assert!(publication_ready(capture, paint(9, Some(700))));
        let after_submit = current_publication(Some((identity, 5)), capture, Some(700));
        assert!(publication_ready(after_submit, paint(100, None)));
        let new_capture = Publication::Capture {
            identity,
            sequence: 101,
            receipt: 701,
        };
        let reprepare = current_publication(Some((identity, 5)), new_capture, Some(700));
        assert!(!publication_ready(reprepare, paint(100, None)));
        assert!(publication_ready(reprepare, paint(101, Some(701))));
    }

    #[test]
    fn qualifying_upload_is_pinned_through_first_submission_then_ordinary_stream_resumes() {
        let identity = [1_u64, 2, 3, 4, 5];
        let activation = Publication::Capture {
            identity,
            sequence: 9,
            receipt: 700_u64,
        };
        let mut submitted = None;
        let before = current_publication(Some((identity, 5)), activation, submitted);
        let mut uploaded = Some(PublicationReceipt {
            identity,
            sequence: 9,
            capture: Some(700),
        });
        let ordinary = Some(PublicationReceipt {
            identity,
            sequence: 100,
            capture: None,
        });
        let mut ready = true;
        let mut recycled = 0;
        assert!(!publication_ready(before, ordinary));
        reject_ineligible_paint(before, &mut uploaded, &mut ready, || {
            recycled += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!(recycled, 1);
        assert_eq!(uploaded.unwrap().sequence, 9);
        present_ready(
            ready && publication_ready(before, uploaded),
            || Ok(FrameAcquisition::Ready(())),
            |()| {
                assert_eq!(uploaded.unwrap().capture, Some(700));
                submitted = Some(700);
                Ok(true)
            },
        )
        .unwrap();
        let after = current_publication(Some((identity, 5)), activation, submitted);
        assert!(publication_ready(after, ordinary));
        assert!(!publication_ready(
            current_publication(None, activation, submitted),
            ordinary
        ));
        assert!(!publication_ready(
            current_publication(Some(([9; 5], 5)), activation, submitted),
            ordinary
        ));
    }

    #[test]
    fn presentation_admission_compares_every_identity_component_before_sequence() {
        let identity = [1_u64, 2, 3, 4, 5];
        let fields = ["instance", "helper epoch", "viewport", "document", "user"];
        for (index, field) in fields.iter().enumerate() {
            let mut stale = identity;
            stale[index] += 1;
            assert!(
                !publication_ready(
                    Publication::Ordinary {
                        identity,
                        through_sequence: 9
                    },
                    Some(PublicationReceipt {
                        identity: stale,
                        sequence: u64::MAX,
                        capture: None::<u64>,
                    }),
                ),
                "a different {field} must not acquire the current publication identity",
            );
        }
    }

    #[test]
    fn surface_cancel_marker_requires_pre_source_failure_and_successful_explicit_cleanup() {
        let stale = || RenderError::CompatibleSurfaceUnavailable("adapter or empty caps".into());
        assert!(matches!(
            finish_factory(Err(stale()), true, Ok(())),
            Err(FactoryError::CleanSurfaceCancelled(_))
        ));
        assert!(matches!(
            finish_factory(
                Err(stale()),
                true,
                Err(anyhow::anyhow!("CEF cleanup failed"))
            ),
            Err(FactoryError::Fatal(_))
        ));
        assert!(matches!(
            finish_factory(Err(stale()), false, Ok(())),
            Err(FactoryError::Fatal(_))
        ));
        for error in [
            RenderError::Input("content rejected".into()),
            RenderError::Initialization("request_device or unsupported nonempty formats".into()),
        ] {
            assert!(matches!(
                finish_factory(Err(error), true, Ok(())),
                Err(FactoryError::Fatal(_))
            ));
        }
    }
    #[test]
    fn configure_error_from_acquisition_ends_presentation_before_submit() {
        let detail = "surface configure: failed to wait for GPU";
        let result = present_ready(
            true,
            || Err(RenderError::Initialization(detail.into())),
            |(): ()| panic!("submission must not run after a configure error"),
        );
        assert!(matches!(result, Err(RenderError::Initialization(message)) if message == detail));
    }

    #[test]
    fn lost_acquisition_reports_surface_loss_before_submit() {
        let outcome = present_ready(
            true,
            || Ok(FrameAcquisition::Lost),
            |(): ()| panic!("a lost surface must never reach submission"),
        )
        .expect("surface loss is a presentation outcome");

        assert_eq!(outcome, PresentOutcome::SurfaceLost);
    }

    #[test]
    fn skipped_acquisitions_retain_latest_cpu_frame_without_any_gpu_work() {
        let mut staged = None;
        let mut uploads = Vec::new();
        let mut submits = 0;
        for (id, acquisition) in [
            (1, FrameAcquisition::Timeout),
            (2, FrameAcquisition::Occluded),
            (3, FrameAcquisition::Timeout),
        ] {
            staged = Some(vec![id; 16]);
            let outcome = present_ready(
                staged.is_some(),
                || Ok(acquisition),
                |_: ()| {
                    uploads.push(staged.take().expect("staged frame"));
                    submits += 1;
                    Ok(true)
                },
            )
            .unwrap();
            assert_eq!(outcome, PresentOutcome::Skipped);
            assert!(uploads.is_empty());
            assert_eq!(submits, 0, "no submit/queued GPU staging on skips");
            assert_eq!(
                staged.as_ref().unwrap(),
                &vec![id; 16],
                "one latest owned CPU frame survives skip"
            );
        }
        let outcome = present_ready(
            staged.is_some(),
            || Ok(FrameAcquisition::Ready(())),
            |()| {
                uploads.push(staged.take().expect("latest frame"));
                submits += 1;
                Ok(true)
            },
        )
        .unwrap();
        assert_eq!(outcome, PresentOutcome::Presented);
        assert_eq!(submits, 1);
        assert_eq!(
            uploads,
            [vec![3; 16]],
            "successful acquisition uploads only the newest frame"
        );
        assert!(staged.is_none());
    }
}

#[cfg(test)]
#[path = "../tests/measurement/presenter.rs"]
mod measurement_tests;

#[cfg(test)]
mod cadence_tests {
    use super::*;
    #[test]
    fn discarded_ineligible_acquire_never_reports_a_successful_submission() {
        let outcome =
            present_ready(true, || Ok(FrameAcquisition::Ready(())), |()| Ok(false)).unwrap();
        assert_eq!(outcome, PresentOutcome::Skipped);
    }
}
