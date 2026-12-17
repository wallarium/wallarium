//! Web source of an independent output: one browser for the whole run.
//!
//! The browser starts with the first admitted surface, on that surface's GPU,
//! and lives until the source retires. A lost surface pauses it like a
//! desktop pause (`SourceCore::sync_pause`); a returning surface starts a new
//! configure sequence and shows a fresh paint of its own size. Paints are
//! uploaded once into a [`FrameRenderer`] at composition, as a Video frame is
//! (decision `web/independent-web-through-shared-host`).
//!
//! A managed worker admits only paints of the current publication: the
//! document the browser reports ready and, after a resume or navigation, the
//! exact paint captured after the activation dispatch ([`Publisher`]).
use super::producer::Cleanup;
use crate::pointer_input::SurfaceAdmission;
use crate::web::{WebPageId, WebPlayback};
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
        mpsc::SyncSender,
    },
    time::{Duration, Instant},
};
use wlr_platform::SurfaceSize;
use wlr_render::{
    FrameRenderer, Gpu, ProductionStatistics, RenderError, shared_scene::Publication,
};

/// Everything a Web source needs before its first surface: the browser is
/// launched for that surface's viewport.
pub(crate) struct WebStart<'source> {
    pub config: crate::web::CefConfig,
    pub frame_path: crate::web::WebFramePath,
    pub project: &'source Path,
    /// Entry file of the project.
    pub entry: &'source str,
    /// The page's sound joins this playback group.
    pub group: Option<crate::audio::GroupClient>,
    pub policy: crate::web::WebAudioPolicy<'source>,
    /// Receives the retired browser's diagnostics (`WLR_WEB_TRACE`).
    pub completion: Option<WebCompletion>,
    pub management: Option<&'source crate::manager::WorkerControl>,
    pub stop: &'source wlr_platform::StopToken,
}

/// Hands the retired browser's diagnostic packet to the run owner; a packet
/// that cannot be handed over is counted as lost.
pub(crate) struct WebCompletion {
    sender: SyncSender<crate::web::WebRetiredPacket>,
    lost: Arc<AtomicU64>,
}

impl WebCompletion {
    pub(crate) fn new(
        sender: SyncSender<crate::web::WebRetiredPacket>,
        lost: Arc<AtomicU64>,
    ) -> Self {
        Self { sender, lost }
    }

    fn deliver(self, packet: Option<crate::web::WebRetiredPacket>) {
        if packet.is_none_or(|packet| self.sender.try_send(packet).is_err()) {
            let _ = self
                .lost
                .try_update(Ordering::AcqRel, Ordering::Acquire, |lost| {
                    Some(lost.saturating_add(1))
                });
        }
    }
}

/// The source state the current configure sequence was prepared for: a
/// change asks the manager for a new preparation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ManagedWebIdentity {
    document: Option<wlr_web::CefDocumentState>,
    activation: Option<wlr_web::CefActivationState>,
}

impl ManagedWebIdentity {
    fn of(playback: &WebPlayback, page: &WebPageId) -> Result<Self, RenderError> {
        Ok(Self {
            document: playback.document_state(page).map_err(input)?,
            activation: playback.activation_state(page).map_err(input)?,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PublicationReceipt<I, R> {
    identity: I,
    sequence: u64,
    capture: Option<R>,
}

type WebPaintReceipt = PublicationReceipt<wlr_web::CefFrameIdentity, wlr_web::CefActivationReceipt>;

#[derive(Debug, Clone, Copy)]
enum PagePublication<I, R> {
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

type WebPublication = PagePublication<wlr_web::CefFrameIdentity, wlr_web::CefActivationReceipt>;

// A named capture matches one exact receipt/sequence. Ordinary stream admission
// has only document/user/viewport provenance, without a General frame stamp.
fn publication_ready<I: PartialEq, R: PartialEq>(
    publication: PagePublication<I, R>,
    frame: Option<PublicationReceipt<I, R>>,
) -> bool {
    match (publication, frame) {
        (
            PagePublication::Ordinary {
                identity,
                through_sequence,
            },
            Some(frame),
        ) => frame.identity == identity && frame.sequence >= through_sequence,
        (
            PagePublication::Capture {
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

fn current_publication<I: PartialEq, R: Copy + PartialEq>(
    document: Option<(I, u64)>,
    activation: PagePublication<I, R>,
    activated: Option<R>,
) -> PagePublication<I, R> {
    match (document, activation) {
        (
            Some((identity, through_sequence)),
            PagePublication::Ordinary {
                identity: eligible,
                through_sequence: eligible_sequence,
            },
        ) if eligible == identity => PagePublication::Ordinary {
            identity,
            through_sequence: through_sequence.max(eligible_sequence),
        },
        (
            Some((identity, through_sequence)),
            PagePublication::Capture {
                identity: captured,
                sequence,
                receipt,
            },
        ) if captured == identity => {
            if activated == Some(receipt) {
                PagePublication::Ordinary {
                    identity,
                    through_sequence,
                }
            } else if sequence >= through_sequence {
                PagePublication::Capture {
                    identity,
                    sequence,
                    receipt,
                }
            } else {
                PagePublication::Pending
            }
        }
        _ => PagePublication::Pending,
    }
}

/// Returns the rejected paint's credit. Rejecting an old queued paint must
/// not erase a still-valid GPU upload or close the prepared source's only
/// route to its next presentation.
fn reject_ineligible_paint<I: Copy + PartialEq, R: Copy + PartialEq>(
    publication: PagePublication<I, R>,
    uploaded: &mut Option<PublicationReceipt<I, R>>,
    recycle: impl FnOnce() -> Result<(), RenderError>,
) -> Result<(), RenderError> {
    recycle()?;
    if !publication_ready(publication, *uploaded) {
        *uploaded = None;
    }
    Ok(())
}

/// The document and activation state the browser reports for `page`, as
/// publication inputs ([`Publisher::publication`]).
fn browser_publication(
    playback: &WebPlayback,
    page: &WebPageId,
) -> Result<(Option<(wlr_web::CefFrameIdentity, u64)>, WebPublication), RenderError> {
    let document = match playback.document_state(page).map_err(input)? {
        Some(wlr_web::CefDocumentState::Ready {
            identity,
            through_sequence,
        }) => Some((identity, through_sequence)),
        _ => None,
    };
    let activation = match playback.activation_state(page).map_err(input)? {
        Some(wlr_web::CefActivationState::NoListenerReady {
            identity,
            through_sequence,
        }) => PagePublication::Ordinary {
            identity,
            through_sequence,
        },
        Some(wlr_web::CefActivationState::Captured(receipt)) => PagePublication::Capture {
            identity: receipt.frame_identity(),
            sequence: receipt.sequence(),
            receipt,
        },
        _ => PagePublication::Pending,
    };
    Ok((document, activation))
}

/// The paint of `page` captured after the activation dispatch, as an upload
/// receipt.
fn captured_receipt(
    playback: &WebPlayback,
    page: &WebPageId,
) -> Result<Option<WebPaintReceipt>, RenderError> {
    Ok(match playback.activation_state(page).map_err(input)? {
        Some(wlr_web::CefActivationState::Captured(receipt)) => Some(PublicationReceipt {
            identity: receipt.frame_identity(),
            sequence: receipt.sequence(),
            capture: Some(receipt),
        }),
        _ => None,
    })
}

/// Publication state of a managed Web source, without browser or GPU: what
/// the canvas holds, which activation capture the manager accepted, and the
/// source generation an independent output prepares again for.
#[derive(Debug)]
struct Publisher<S, I, R> {
    /// Source identity of the current generation.
    seen: Option<S>,
    generation: u64,
    /// Provenance of the paint in the canvas.
    uploaded: Option<PublicationReceipt<I, R>>,
    /// The activation capture whose first present the manager accepted.
    activated: Option<R>,
}

impl<S, I, R> Default for Publisher<S, I, R> {
    fn default() -> Self {
        Self {
            seen: None,
            generation: 0,
            uploaded: None,
            activated: None,
        }
    }
}

impl<S: PartialEq, I: Copy + PartialEq, R: Copy + PartialEq> Publisher<S, I, R> {
    /// Records the source identity; a change (the first one included) is a
    /// new generation whose canvas and activation start empty.
    fn observe(&mut self, identity: S) -> bool {
        if self.seen.as_ref() == Some(&identity) {
            return false;
        }
        self.seen = Some(identity);
        self.uploaded = None;
        self.activated = None;
        self.next_generation();
        true
    }

    fn next_generation(&mut self) {
        // Only inequality with the previous generation matters.
        self.generation = self.generation.wrapping_add(1);
    }

    fn generation(&self) -> u64 {
        self.generation
    }

    fn activated(&self) -> Option<R> {
        self.activated
    }

    fn publication(
        &self,
        document: Option<(I, u64)>,
        activation: PagePublication<I, R>,
    ) -> PagePublication<I, R> {
        current_publication(document, activation, self.activated)
    }

    /// The canvas or the paint staged for it shows `publication`.
    fn ready(
        &self,
        publication: PagePublication<I, R>,
        staged: Option<PublicationReceipt<I, R>>,
    ) -> bool {
        publication_ready(publication, self.uploaded) || publication_ready(publication, staged)
    }

    fn uploaded(&mut self, provenance: Option<PublicationReceipt<I, R>>) {
        self.uploaded = provenance;
    }

    /// One native present. Only a present the manager accepted, of the
    /// canvas holding exactly the current activation capture, releases the
    /// capture pin; the ordinary stream resumes after it.
    fn presented(
        &mut self,
        accepted: bool,
        capture: Option<PublicationReceipt<I, R>>,
        presented_current_upload: bool,
    ) {
        if accepted
            && presented_current_upload
            && let Some(capture) = capture
            && self.uploaded == Some(capture)
        {
            self.activated = capture.capture;
        }
    }

    /// The surface was configured again. Only a new page viewport matters:
    /// no paint of the old one may be shown, and a capture of the old
    /// viewport no longer applies. A repeated configure or a physical-only
    /// resize keeps the canvas and its unique capture.
    fn surface_resized(&mut self, viewport_changed: bool) {
        if viewport_changed {
            self.uploaded = None;
            self.activated = None;
        }
    }

    /// No stale upload can be the first present after a desktop pause edge;
    /// a resume starts a new generation (a new configure sequence).
    fn desktop_toggled(&mut self, paused: bool) {
        self.uploaded = None;
        if !paused {
            self.next_generation();
        }
    }
}

/// How paints are admitted: a managed worker publishes only the current
/// publication; a CLI run shows every paint. Both know the provenance of the
/// paint in the canvas, which labels every present of it.
#[derive(Debug)]
enum Admission<S, I, R> {
    /// `canvas`: provenance of the paint loaded since the canvas was last
    /// emptied; `None` while it holds none.
    Ordinary {
        canvas: Option<PublicationReceipt<I, R>>,
    },
    /// Boxed: the publication state dwarfs the CLI canvas.
    Managed(Box<Publisher<S, I, R>>),
}

impl<S: PartialEq, I: Copy + PartialEq, R: Copy + PartialEq> Admission<S, I, R> {
    fn new(managed: bool) -> Self {
        if managed {
            Self::Managed(Box::default())
        } else {
            Self::Ordinary { canvas: None }
        }
    }

    /// Provenance of the paint in the canvas. A later document does not
    /// relabel it: only the next upload does.
    fn canvas(&self) -> Option<PublicationReceipt<I, R>> {
        match self {
            Self::Ordinary { canvas } => *canvas,
            Self::Managed(publisher) => publisher.uploaded,
        }
    }

    fn uploaded(&mut self, provenance: Option<PublicationReceipt<I, R>>) {
        match self {
            Self::Ordinary { canvas } => *canvas = provenance,
            Self::Managed(publisher) => publisher.uploaded(provenance),
        }
    }

    /// See [`Publisher::surface_resized`]; a CLI canvas follows the same rule.
    fn surface_resized(&mut self, viewport_changed: bool) {
        match self {
            Self::Ordinary { canvas } => {
                if viewport_changed {
                    *canvas = None;
                }
            }
            Self::Managed(publisher) => publisher.surface_resized(viewport_changed),
        }
    }

    /// No paint from before a desktop pause edge is shown after it.
    fn desktop_toggled(&mut self, paused: bool) {
        match self {
            Self::Ordinary { canvas } => *canvas = None,
            Self::Managed(publisher) => publisher.desktop_toggled(paused),
        }
    }
}

type WebAdmission =
    Admission<ManagedWebIdentity, wlr_web::CefFrameIdentity, wlr_web::CefActivationReceipt>;

fn input(error: impl std::fmt::Display) -> RenderError {
    RenderError::Input(error.to_string())
}

fn initialization(error: impl std::fmt::Display) -> RenderError {
    RenderError::Initialization(error.to_string())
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

/// The browser, its admission state and the one canvas every present composes.
pub(super) struct WebProducer {
    renderer: FrameRenderer,
    playback: Box<WebPlayback>,
    /// The page of `playback` this producer shows.
    page: WebPageId,
    admission: WebAdmission,
    pointer: SurfaceAdmission,
    uploads: u64,
    statistics: ProductionStatistics,
    completion: Option<WebCompletion>,
    /// The browser is paused (desktop pause or no surface). Independent of
    /// admission: both modes pause the same way.
    desktop_paused: bool,
}

impl WebProducer {
    /// Launches the browser for the first admitted surface of `surface` size
    /// and binds it to `gpu`. The renderer uses the default placement: Web
    /// refuses `--fit` and `--position`.
    pub(super) fn prepare(
        gpu: &Arc<Gpu>,
        format: wgpu::TextureFormat,
        start: WebStart<'_>,
        surface: SurfaceSize,
    ) -> Result<Self, RenderError> {
        let WebStart {
            config,
            frame_path,
            project,
            entry,
            group,
            policy,
            completion,
            management,
            ..
        } = start;
        let renderer = FrameRenderer::new(gpu, format)?;
        let viewport = crate::web::surface_viewport(surface).map_err(input)?;
        let assets = crate::web::WebAssets::open(project, entry).map_err(input)?;
        let (mut playback, page) =
            WebPlayback::launch_presented(&config, &frame_path, assets, viewport)
                .map_err(initialization)?;
        if let Some(group) = group {
            playback.attach_group(group);
        }
        if let Some(control) = management {
            playback.report_analysis(control);
        }
        if let Err(error) = policy.attach(&mut playback) {
            let cleanup = playback.stop();
            return crate::web::finish(Err(error), cleanup)
                .map_err(|error| RenderError::Initialization(format!("{error:#}")));
        }
        if completion.is_some() {
            playback.sample_diagnostic_start();
        }
        playback.bind_gpu(gpu);
        crate::web::report_scaled_viewport(surface, viewport);
        Ok(Self::new(
            renderer,
            playback,
            page,
            management.is_some(),
            completion,
        ))
    }

    /// A producer of a launched browser showing its `page`; `managed`: a
    /// worker manager admits its paints ([`Admission`]).
    pub(super) fn new(
        renderer: FrameRenderer,
        playback: WebPlayback,
        page: WebPageId,
        managed: bool,
        completion: Option<WebCompletion>,
    ) -> Self {
        Self {
            renderer,
            page,
            playback: Box::new(playback),
            admission: Admission::new(managed),
            pointer: SurfaceAdmission::default(),
            uploads: 0,
            statistics: ProductionStatistics::default(),
            completion,
            desktop_paused: false,
        }
    }

    /// Services the browser once. Returns whether the source changed: a new
    /// paint was staged or the publication identity moved.
    pub(super) fn update(&mut self) -> Result<bool, RenderError> {
        let page = &self.page;
        let before = self.playback.staged_receipt(page).map_err(input)?;
        match &self.admission {
            Admission::Managed(publisher) => self.playback.update_managed(|updated| {
                if updated == page {
                    publisher.activated()
                } else {
                    None
                }
            }),
            Admission::Ordinary { .. } => self.playback.update(),
        }
        .map_err(input)?;
        if self.desktop_paused {
            return Ok(false);
        }
        let staged = |playback: &WebPlayback| -> Result<bool, RenderError> {
            Ok(playback.has_frame(page).map_err(input)?
                && playback.staged_receipt(page).map_err(input)? != before)
        };
        let Admission::Managed(publisher) = &mut self.admission else {
            return staged(&self.playback);
        };
        let changed = publisher.observe(ManagedWebIdentity::of(&self.playback, page)?);
        let (document, activation) = browser_publication(&self.playback, page)?;
        if matches!(
            publisher.publication(document, activation),
            PagePublication::Pending
        ) {
            // Pending/older paints are expected while a new capture is being
            // published. Return the credit and keep the active canvas.
            if let Some(paint) = self.playback.take_frame(page).map_err(input)? {
                self.playback.recycle_paint(paint).map_err(input)?;
            }
            return Ok(changed);
        }
        Ok(changed || staged(&self.playback)?)
    }

    /// Ready to present: the browser confirmed its activity after a resume,
    /// and the canvas or the staged paint shows the current publication.
    pub(super) fn prepared_for_activation(&self) -> bool {
        // An unknown page is not ready. It cannot first appear here: the same
        // pass already ran `update`, where it failed the source.
        self.activation_readiness().unwrap_or(false)
    }

    fn activation_readiness(&self) -> Result<bool, RenderError> {
        let page = &self.page;
        if !self
            .playback
            .desktop_presentation_allowed(page)
            .map_err(input)?
        {
            return Ok(false);
        }
        Ok(match &self.admission {
            Admission::Ordinary { canvas } => {
                canvas.is_some() || self.playback.has_frame(page).map_err(input)?
            }
            Admission::Managed(publisher) => {
                let (document, activation) = browser_publication(&self.playback, page)?;
                let staged = self.playback.staged_receipt(page).map_err(input)?.map(
                    |(identity, sequence, capture)| PublicationReceipt {
                        identity,
                        sequence,
                        capture,
                    },
                );
                publisher.ready(publisher.publication(document, activation), staged)
            }
        })
    }

    /// Uploads the staged paint, if any, and returns the publication every
    /// present composes. `None` once no presentable upload remains (a
    /// rejected paint left no valid canvas): the source is not ready.
    pub(super) fn produce(&mut self, gpu: &Gpu) -> Result<Option<Publication>, RenderError> {
        if let Some(paint) = self.playback.take_frame(&self.page).map_err(input)? {
            self.upload(gpu, paint)?;
        }
        let ready = match &self.admission {
            Admission::Ordinary { canvas } => canvas.is_some(),
            Admission::Managed(publisher) => {
                let (document, activation) = browser_publication(&self.playback, &self.page)?;
                publisher.ready(publisher.publication(document, activation), None)
            }
        };
        Ok(self.renderer.publication().filter(|_| ready))
    }

    fn upload(&mut self, gpu: &Gpu, mut paint: wlr_web::OwnedPaint) -> Result<(), RenderError> {
        let provenance = paint.source_identity().map(|identity| PublicationReceipt {
            identity,
            sequence: paint.sequence,
            capture: paint.activation_receipt(),
        });
        let playback = &mut self.playback;
        let page = &self.page;
        if let Admission::Managed(publisher) = &mut self.admission {
            let publication = match browser_publication(playback, page) {
                Ok((document, activation)) => publisher.publication(document, activation),
                Err(error) => {
                    // The lease goes back on every path.
                    playback.recycle_paint(paint).map_err(input)?;
                    return Err(error);
                }
            };
            if !publication_ready(publication, provenance) {
                reject_ineligible_paint(publication, &mut publisher.uploaded, || {
                    playback.recycle_paint(paint).map_err(input)
                })?;
                return Ok(());
            }
        }
        let started = Instant::now();
        let uploaded = playback
            .upload_region(page, &paint)
            .map_err(input)
            .and_then(|region| {
                upload_web_paint(&mut self.renderer, gpu, playback, page, &paint, region)
            });
        let recorded = match &uploaded {
            Ok(bytes) => playback
                .record_renderer_upload(page, &mut paint, *bytes, started.elapsed())
                .map_err(input),
            Err(_) => Ok(()),
        };
        // The GPU slot-to-canvas copy has been submitted before this ACK. The copy
        // worker uses the same queue, so a subsequent slot write follows that read.
        let recycled = playback.recycle_paint(paint).map_err(input);
        uploaded?;
        recorded?;
        recycled?;
        self.uploads = self.uploads.saturating_add(1);
        self.statistics.productions = self.statistics.productions.saturating_add(1);
        wlr_platform::bench::count(wlr_platform::bench::Counter::Productions);
        self.admission.uploaded(provenance);
        Ok(())
    }

    /// Composes the canvas into `output` at its own extent.
    pub(super) fn compose(
        &mut self,
        gpu: &Gpu,
        output: &wgpu::Texture,
        publication: Publication,
    ) -> Result<(), RenderError> {
        self.renderer.compose(gpu, output, publication)?;
        self.statistics.compositions = self.statistics.compositions.saturating_add(1);
        self.statistics.outputs = self.statistics.outputs.saturating_add(1);
        Ok(())
    }

    /// A native present of `publication`, `accepted` by the manager as the
    /// first present of the current submission identity.
    pub(super) fn presented(&mut self, publication: Publication, accepted: bool) {
        if let Admission::Managed(publisher) = &mut self.admission {
            publisher.presented(
                accepted,
                // An unknown page has no capture. It cannot first appear
                // here: the pass that presented already ran `update`.
                captured_receipt(&self.playback, &self.page).ok().flatten(),
                self.renderer.publication() == Some(publication),
            );
        }
    }

    /// Surface-local pointer input (`None`: input stopped, the held
    /// interaction is cancelled). Stale native input never reaches the page.
    pub(super) fn surface_input(
        &mut self,
        event: Option<wlr_platform::SurfaceInputEvent>,
    ) -> Result<(), RenderError> {
        let playback = &mut self.playback;
        let page = &self.page;
        let result = match event {
            None => {
                self.pointer.withdraw();
                playback.cancel_surface_pointer(page)
            }
            Some(wlr_platform::SurfaceInputEvent::Geometry(geometry)) => {
                if self.pointer.geometry(geometry) {
                    playback.cancel_surface_pointer(page)
                } else {
                    Ok(())
                }
            }
            Some(wlr_platform::SurfaceInputEvent::Pointer(event)) => {
                if !self.pointer.accept(&event) {
                    return Ok(());
                }
                let result = playback.surface_pointer(page, event);
                if matches!(
                    event.kind,
                    wlr_platform::SurfacePointerKind::Cancel {
                        reason: wlr_platform::PointerCancelReason::GeometryChanged
                            | wlr_platform::PointerCancelReason::SurfaceLost
                    }
                ) {
                    self.pointer.withdraw();
                }
                result
            }
        };
        result.map_err(input)
    }

    /// The surface now has `size`. Returns whether the page viewport changed:
    /// the canvas is then empty until a paint of the new viewport arrives.
    /// A physical-only change keeps the canvas.
    pub(super) fn surface_size(&mut self, size: SurfaceSize) -> Result<bool, RenderError> {
        let viewport = crate::web::surface_viewport(size).map_err(input)?;
        let changed = self
            .playback
            .resize_scaled(&self.page, viewport)
            .map_err(input)?;
        self.admission.surface_resized(changed);
        if changed {
            crate::web::report_scaled_viewport(size, viewport);
        }
        Ok(changed)
    }

    pub(super) fn set_desktop_paused(&mut self, paused: bool) -> Result<(), RenderError> {
        if self.desktop_paused == paused {
            return Ok(());
        }
        self.playback.set_desktop_paused(paused).map_err(input)?;
        self.admission.desktop_toggled(paused);
        self.desktop_paused = paused;
        Ok(())
    }

    /// The browser's own service cadence, bounded for frame delivery.
    pub(super) fn update_interval(&self) -> Duration {
        self.playback
            .update_interval()
            .min(Duration::from_millis(2))
    }

    /// The publication generation an independent output prepares for; a CLI
    /// run has no manager to prepare for.
    pub(super) fn source_generation(&self) -> Option<u64> {
        match &self.admission {
            Admission::Managed(publisher) => Some(publisher.generation()),
            Admission::Ordinary { .. } => None,
        }
    }

    pub(super) fn playback_mut(&mut self) -> &mut WebPlayback {
        &mut self.playback
    }

    /// The identity of the paint in the canvas, which every present of it
    /// shows, and the upload count; unavailable while the canvas holds no
    /// attributable paint.
    pub(super) fn measurement_source(
        &self,
    ) -> Result<(wlr_platform::measurement::SourceIdentity, u64), wlr_platform::measurement::Fault>
    {
        let canvas = self
            .admission
            .canvas()
            .ok_or(wlr_platform::measurement::Fault::CaptureFailed)?;
        Ok((web_measurement_identity(canvas.identity), self.uploads))
    }

    pub(super) fn uploads(&self) -> u64 {
        self.uploads
    }

    pub(super) fn statistics(&self) -> ProductionStatistics {
        self.statistics
    }

    /// Stops the browser and hands over its diagnostics. Returns whether the
    /// retirement was confirmed alongside a failure
    /// ([`crate::web::retirement_confirmed`]).
    pub(super) fn shutdown(&mut self) -> Result<(), Cleanup> {
        retire_browser(&mut self.playback, self.completion.take())
    }
}

/// Stops the browser of a retiring Web source and hands its diagnostics to
/// `completion`. A failure says whether the browser's retirement was still
/// confirmed ([`crate::web::retirement_confirmed`]).
fn retire_browser(
    playback: &mut WebPlayback,
    completion: Option<WebCompletion>,
) -> Result<(), Cleanup> {
    let result = playback.stop();
    let confirmed = crate::web::retirement_confirmed(&result);
    if let Some(completion) = completion {
        completion.deliver(
            result
                .is_ok()
                .then(|| playback.take_retired_packet())
                .flatten(),
        );
    }
    result.map_err(|error| Cleanup {
        error: RenderError::Initialization(format!("web shutdown: {error:#}")),
        confirmed,
    })
}

/// Copies a Web paint leased from `page` into the renderer canvas before the
/// caller recycles it.
pub(crate) fn upload_web_paint(
    renderer: &mut FrameRenderer,
    gpu: &Gpu,
    playback: &WebPlayback,
    page: &WebPageId,
    paint: &wlr_web::OwnedPaint,
    region: Option<[u32; 4]>,
) -> Result<u64, RenderError> {
    #[cfg(not(target_os = "linux"))]
    let _ = (playback, page);

    upload_paint(
        renderer,
        gpu,
        || crate::web::view(paint),
        region,
        #[cfg(target_os = "linux")]
        paint.gpu_slot(),
        #[cfg(target_os = "linux")]
        |slot| playback.gpu_slot_texture(page, slot),
    )
}

fn upload_paint<'paint>(
    renderer: &mut FrameRenderer,
    gpu: &Gpu,
    cpu_view: impl FnOnce() -> Result<wlr_content::CpuFrameView<'paint>, RenderError>,
    region: Option<[u32; 4]>,
    #[cfg(target_os = "linux")] slot: Option<wlr_web::GpuSlot>,
    #[cfg(target_os = "linux")] lookup: impl FnOnce(
        wlr_web::GpuSlot,
    ) -> Option<(wgpu::Texture, [u32; 2])>,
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
    lookup: impl FnOnce(wlr_web::GpuSlot) -> Option<(wgpu::Texture, [u32; 2])>,
) -> Result<Option<(wgpu::Texture, [u32; 2])>, RenderError> {
    slot.map(|slot| {
        lookup(slot)
            .filter(|(_, extent)| *extent == slot.extent)
            .ok_or_else(|| {
                RenderError::Input(format!(
                    "Web GPU slot {} of view {} has no texture for extent {:?}",
                    slot.index,
                    slot.view.get(),
                    slot.extent
                ))
            })
    })
    .transpose()
}

#[cfg(test)]
#[path = "web_tests.rs"]
pub(super) mod tests;
