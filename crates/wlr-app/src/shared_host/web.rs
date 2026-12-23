//! Web source of a Shared host: one browser for the whole run, with a view
//! per distinct viewport of the participants (decision
//! `web/views-follow-output-viewports`).
//!
//! The browser starts with the first admitted surface, on that surface's GPU,
//! at the fastest frame rate of the participants, and lives until the source
//! retires. Each participant composes the canvas of the view of its own
//! viewport ([`ViewTable`]); one output alone resizes its view in place. A
//! lost surface pauses the browser like a desktop pause
//! (`SourceCore::sync_pause`); a returning surface starts a new configure
//! sequence and shows the page's last paint of its size until a newer one
//! comes. Paints are uploaded once
//! into their view's [`FrameRenderer`] at composition, as a Video frame is
//! (decision `web/independent-web-through-shared-host`).
//!
//! A managed worker admits only paints of the current publication: the
//! document the browser reports ready and, after a resume or navigation, the
//! exact paint captured after the activation dispatch ([`Publisher`]), for
//! each view on its own.
use super::canvas::{CanvasId, CanvasSet};
use super::source::MAX_MEMBERS;
use super::web_views::{Action, ViewTable};
use crate::cleanup::Cleanup;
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
use wlr_web::CefViewport;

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
    /// The browser, once the first surface started it.
    pub launched: Option<LaunchedBrowser>,
}

/// A browser started before the renderer's device was open.
pub(crate) struct LaunchedBrowser {
    playback: WebPlayback,
    page: WebPageId,
    surface: SurfaceSize,
    viewport: CefViewport,
}

impl WebStart<'_> {
    /// Starts the browser at `frame_rate` with one page of the size of `surface`; a
    /// second call keeps the one that runs.
    pub(super) fn launch(&mut self, surface: SurfaceSize, frame_rate: u32) -> Result<(), Cleanup> {
        if self.launched.is_some() {
            return Ok(());
        }
        let refused = |error| Cleanup::confirmed(input(error));
        let config = self
            .config
            .clone()
            .with_frame_rate(frame_rate)
            .map_err(refused)?;
        let viewport = crate::web::surface_viewport(surface)
            .map_err(|error| Cleanup::confirmed(input(error)))?;
        let assets = crate::web::WebAssets::open(self.project, self.entry).map_err(refused)?;
        // A browser that failed to launch has no process: nothing after its spawn fails.
        let (playback, page) =
            WebPlayback::launch_presented(&config, &self.frame_path, assets, viewport)
                .map_err(|error| Cleanup::confirmed(initialization(error)))?;
        self.launched = Some(LaunchedBrowser {
            playback,
            page,
            surface,
            viewport,
        });
        Ok(())
    }

    /// Stops a started browser nobody took, because of `error`. That is a refusal, not
    /// an interruption, also after a stop request: starting a browser does not watch for
    /// one, the display loop does and ends the run without an error.
    pub(super) fn withdraw(&mut self, error: RenderError) -> Cleanup {
        let retired = self
            .launched
            .take()
            .is_none_or(|mut browser| crate::web::retirement_confirmed(&browser.playback.stop()));
        if retired {
            Cleanup::confirmed(error)
        } else {
            Cleanup::unconfirmed(error)
        }
    }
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

    /// One native present of this canvas's current upload. Only a present
    /// the manager accepted, of the canvas holding exactly the current
    /// activation capture, releases the capture pin; the ordinary stream
    /// resumes after it.
    fn presented(&mut self, accepted: bool, capture: Option<PublicationReceipt<I, R>>) {
        if accepted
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

    /// The source goes on after a pause: a new generation (a new configure
    /// sequence). The canvas stays: its paint is the page's last one, and a
    /// page that does not change paints no other.
    fn resumed(&mut self) {
        self.next_generation();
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

    /// A fresh admission of the same kind, for a new view of the source:
    /// every view of a source admits paints one way.
    fn renewed(&self) -> Self {
        Self::new(matches!(self, Self::Managed(_)))
    }

    /// The activation capture whose first present the manager accepted; a
    /// CLI run has none.
    fn activated(&self) -> Option<R> {
        match self {
            Self::Ordinary { .. } => None,
            Self::Managed(publisher) => publisher.activated(),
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

    /// See [`Publisher::resumed`]; a CLI run has no generations.
    fn resumed(&mut self) {
        if let Self::Managed(publisher) = self {
            publisher.resumed();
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

/// One browser view of the source: its page, the canvas its paints are
/// uploaded into and their admission. The viewport it paints is its key in
/// the [`ViewTable`].
struct WebView {
    canvas: CanvasId,
    page: WebPageId,
    renderer: FrameRenderer,
    admission: WebAdmission,
}

impl WebView {
    fn new(
        canvas: CanvasId,
        page: WebPageId,
        renderer: FrameRenderer,
        admission: WebAdmission,
    ) -> Self {
        Self {
            canvas,
            page,
            renderer,
            admission,
        }
    }
}

/// Whether `view` can be shown: the browser confirmed its activity after a
/// resume, and its canvas or staged paint shows the current publication.
fn activation_readiness(playback: &WebPlayback, view: &WebView) -> Result<bool, RenderError> {
    let page = &view.page;
    if !playback.desktop_presentation_allowed(page).map_err(input)? {
        return Ok(false);
    }
    Ok(match &view.admission {
        Admission::Ordinary { canvas } => {
            canvas.is_some() || playback.has_frame(page).map_err(input)?
        }
        Admission::Managed(publisher) => {
            let (document, activation) = browser_publication(playback, page)?;
            let staged = playback.staged_receipt(page).map_err(input)?.map(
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

/// Follows the publication of `view` after a browser service; `before` is
/// its staged paint before it. Returns whether the view changed: a new paint
/// was staged or the publication identity moved.
fn refresh_view(
    playback: &mut WebPlayback,
    view: &mut WebView,
    before: Option<StagedReceipt>,
) -> Result<bool, RenderError> {
    let page = &view.page;
    let staged = |playback: &WebPlayback| -> Result<bool, RenderError> {
        Ok(playback.has_frame(page).map_err(input)?
            && playback.staged_receipt(page).map_err(input)? != before)
    };
    let Admission::Managed(publisher) = &mut view.admission else {
        return staged(playback);
    };
    let changed = publisher.observe(ManagedWebIdentity::of(playback, page)?);
    let (document, activation) = browser_publication(playback, page)?;
    if matches!(
        publisher.publication(document, activation),
        PagePublication::Pending
    ) {
        // Pending/older paints are expected while a new capture is being
        // published. Return the credit and keep the active canvas.
        if let Some(paint) = playback.take_frame(page).map_err(input)? {
            playback.recycle_paint(paint).map_err(input)?;
        }
        return Ok(changed);
    }
    Ok(changed || staged(playback)?)
}

type StagedReceipt = (
    wlr_web::CefFrameIdentity,
    u64,
    Option<wlr_web::CefActivationReceipt>,
);

/// Surface input of one participant.
#[derive(Default)]
struct ParticipantPointer {
    /// Its surface event filter.
    admission: SurfaceAdmission,
    /// The view its last admitted event went to, unless another
    /// participant's event went there since: the interaction that view's
    /// page holds is this participant's.
    holds: Option<CanvasId>,
}

/// Surface input of every participant: which events each admits, and whose
/// interaction each page holds (decision `web/views-follow-output-viewports`:
/// the filter per participant, the interaction per page).
struct Pointers([ParticipantPointer; MAX_MEMBERS]);

impl Default for Pointers {
    fn default() -> Self {
        Self(std::array::from_fn(|_| ParticipantPointer::default()))
    }
}

impl Pointers {
    fn get_mut(&mut self, slot: usize) -> Result<&mut ParticipantPointer, RenderError> {
        self.0
            .get_mut(slot)
            .ok_or_else(|| input("a Web pointer of a participant beyond the group's outputs"))
    }

    /// An admitted event of participant `slot` went to the page of
    /// `canvas`: the interaction there is its own from now on.
    fn delivered(&mut self, slot: usize, canvas: CanvasId) {
        for (other, pointer) in self.0.iter_mut().enumerate() {
            pointer.holds = if other == slot {
                Some(canvas)
            } else {
                pointer.holds.filter(|held| *held != canvas)
            };
        }
    }

    /// Releases the interactions of participants that no longer compose the
    /// view they hold one on (`composes`: the view each participant composes
    /// now; a participant that left composes none). Returns those views:
    /// their pages cancel the interaction, which other outputs of the view
    /// would otherwise go on seeing pressed.
    fn released(&mut self, composes: impl Fn(usize) -> Option<CanvasId>) -> Vec<CanvasId> {
        let mut released = Vec::new();
        for (slot, pointer) in self.0.iter_mut().enumerate() {
            if let Some(held) = pointer.holds
                && composes(slot) != Some(held)
            {
                pointer.holds = None;
                released.push(held);
            }
        }
        released
    }

    /// Participant `slot` left: a participant joining its slot starts with
    /// a fresh filter. Its interaction is [`Self::released`] with its view.
    fn left(&mut self, slot: usize) -> Result<(), RenderError> {
        self.get_mut(slot)?.admission = SurfaceAdmission::default();
        Ok(())
    }
}

/// The browser and a view for each distinct viewport of the participants
/// (decision `web/views-follow-output-viewports`): [`ViewTable`] decides
/// which view each participant composes, this producer opens, resizes and
/// closes the views and uploads each view's paints into its own canvas.
pub(super) struct WebProducer {
    playback: Box<WebPlayback>,
    /// The GPU and format new views' canvases are made for.
    gpu: Arc<Gpu>,
    format: wgpu::TextureFormat,
    table: ViewTable<CefViewport>,
    /// The open views, in opening order, as the table names them. Never
    /// empty: the last view closes only with the source. All of them admit
    /// paints one way, the way of the first ([`Admission::renewed`]).
    views: Vec<WebView>,
    /// Surface input of each participant.
    pointers: Pointers,
    uploads: u64,
    statistics: ProductionStatistics,
    completion: Option<WebCompletion>,
    /// The browser is paused (desktop pause or no surface). Independent of
    /// admission: both modes pause the same way.
    desktop_paused: bool,
}

impl WebProducer {
    /// Binds the browser [`WebStart::launch`] started, or starts now, to `gpu`: its first
    /// page paints the viewport of the surface it was started for. The renderers use the
    /// default placement: Web refuses `--fit` and `--position`.
    pub(super) fn prepare(
        gpu: &Arc<Gpu>,
        format: wgpu::TextureFormat,
        mut start: WebStart<'_>,
        surface: SurfaceSize,
        frame_rate: u32,
    ) -> Result<Self, Cleanup> {
        start.launch(surface, frame_rate)?;
        let renderer = match FrameRenderer::new(gpu, format) {
            Ok(renderer) => renderer,
            Err(error) => return Err(start.withdraw(error)),
        };
        let WebStart {
            launched,
            group,
            policy,
            completion,
            management,
            ..
        } = start;
        let LaunchedBrowser {
            mut playback,
            page,
            surface,
            viewport,
        } = launched.expect("the browser was just launched");
        if let Some(group) = group {
            playback.attach_group(group);
        }
        if let Some(control) = management {
            playback.report_analysis(control);
        }
        if let Err(error) = policy.attach(&mut playback) {
            let cleanup = playback.stop();
            let confirmed = crate::web::retirement_confirmed(&cleanup);
            return crate::web::finish(Err(error), cleanup).map_err(|error| Cleanup {
                error: initialization(error),
                confirmed,
                interrupted: false,
            });
        }
        if completion.is_some() {
            playback.sample_diagnostic_start();
        }
        playback.bind_gpu(gpu);
        crate::web::report_scaled_viewport(surface, viewport);
        // A worker manager admits the paints of a managed source.
        let admission = Admission::new(management.is_some());
        let first = WebView::new(CanvasId::SOLE, page, renderer, admission);
        Ok(Self::new(
            gpu, format, playback, first, viewport, completion,
        ))
    }

    /// A producer of a launched browser whose one page, the view `first`
    /// as [`CanvasId::SOLE`], paints `viewport` for no participant yet; the
    /// admission of `first` is the source's.
    fn new(
        gpu: &Arc<Gpu>,
        format: wgpu::TextureFormat,
        playback: WebPlayback,
        first: WebView,
        viewport: CefViewport,
        completion: Option<WebCompletion>,
    ) -> Self {
        Self {
            playback: Box::new(playback),
            gpu: Arc::clone(gpu),
            format,
            table: ViewTable::new(viewport),
            views: vec![first],
            pointers: Pointers::default(),
            uploads: 0,
            statistics: ProductionStatistics::default(),
            completion,
            desktop_paused: false,
        }
    }

    /// The canvas participant `slot` composes; `None` while it has none.
    pub(super) fn canvas(&self, slot: usize) -> Option<CanvasId> {
        self.table.canvas(slot)
    }

    /// The open canvases, one per view.
    pub(super) fn canvases(&self) -> Result<CanvasSet, RenderError> {
        let mut canvases = CanvasSet::default();
        for canvas in self.table.canvases() {
            canvases.insert(canvas)?;
        }
        Ok(canvases)
    }

    fn view(&self, canvas: CanvasId) -> Option<&WebView> {
        self.views.iter().find(|view| view.canvas == canvas)
    }

    fn view_index(&self, canvas: CanvasId) -> Result<usize, RenderError> {
        self.views
            .iter()
            .position(|view| view.canvas == canvas)
            .ok_or_else(|| input(format!("the Web source has no view for {canvas:?}")))
    }

    /// Services the browser once, then follows the publication of every view
    /// and settles the participants on the views that show one. Returns the
    /// canvases that changed: a new paint was staged, the publication
    /// identity moved, or a participant arrived on it.
    pub(super) fn update(&mut self) -> Result<CanvasSet, RenderError> {
        let before = self
            .views
            .iter()
            .map(|view| self.playback.staged_receipt(&view.page).map_err(input))
            .collect::<Result<Vec<_>, _>>()?;
        let views = &self.views;
        match views[0].admission {
            Admission::Managed(_) => self.playback.update_managed(|updated| {
                views
                    .iter()
                    .find(|view| &view.page == updated)
                    .and_then(|view| view.admission.activated())
            }),
            Admission::Ordinary { .. } => self.playback.update(),
        }
        .map_err(input)?;
        let mut changed = CanvasSet::default();
        if !self.desktop_paused {
            for (view, before) in self.views.iter_mut().zip(before) {
                if refresh_view(&mut self.playback, view, before)? {
                    changed.insert(view.canvas)?;
                }
            }
        }
        let composed: [Option<CanvasId>; MAX_MEMBERS] =
            std::array::from_fn(|slot| self.table.canvas(slot));
        let mut ready = CanvasSet::default();
        for view in &self.views {
            if activation_readiness(&self.playback, view)? {
                ready.insert(view.canvas)?;
            }
        }
        let actions = self.table.settle(|canvas| ready.contains(canvas))?;
        self.follow_table(actions, None)?;
        let mut open = CanvasSet::default();
        for canvas in self.table.canvases() {
            let arrived = composed.iter().enumerate().any(|(slot, before)| {
                self.table.canvas(slot) == Some(canvas) && *before != Some(canvas)
            });
            if changed.contains(canvas) || arrived {
                open.insert(canvas)?;
            }
        }
        Ok(open)
    }

    /// Follows a change of the table: cancels the interactions participants
    /// left behind on views they no longer compose, then carries out
    /// `actions` (a view closes only once nobody composes it, so its page is
    /// still open here).
    fn follow_table(
        &mut self,
        actions: Vec<Action<CefViewport>>,
        surface: Option<SurfaceSize>,
    ) -> Result<(), RenderError> {
        let table = &self.table;
        for canvas in self.pointers.released(|slot| table.canvas(slot)) {
            let index = self.view_index(canvas)?;
            self.playback
                .cancel_surface_pointer(&self.views[index].page)
                .map_err(input)?;
        }
        self.carry_out(actions, surface)
    }

    /// Opens, resizes and closes views as the table decided. `surface`: the
    /// surface whose new viewport asked for it, reported once carried out.
    fn carry_out(
        &mut self,
        actions: Vec<Action<CefViewport>>,
        surface: Option<SurfaceSize>,
    ) -> Result<(), RenderError> {
        for action in actions {
            match action {
                Action::Open { canvas, key } => {
                    let renderer = FrameRenderer::new(&self.gpu, self.format)?;
                    let admission = self.views[0].admission.renewed();
                    // A page that cannot open fails the source, and so the
                    // group (decision `shared/member-failure-is-group-failure`).
                    let page = self
                        .playback
                        .open_page(key)
                        .map_err(|error| RenderError::Initialization(format!("{error:#}")))?;
                    self.views
                        .push(WebView::new(canvas, page, renderer, admission));
                    if let Some(surface) = surface {
                        crate::web::report_scaled_viewport(surface, key);
                    }
                }
                Action::Resize { canvas, key } => {
                    let index = self.view_index(canvas)?;
                    let view = &mut self.views[index];
                    let changed = self
                        .playback
                        .resize_scaled(&view.page, key)
                        .map_err(input)?;
                    view.admission.surface_resized(changed);
                    if changed && let Some(surface) = surface {
                        crate::web::report_scaled_viewport(surface, key);
                    }
                }
                Action::Close { canvas } => {
                    let index = self.view_index(canvas)?;
                    let view = self.views.remove(index);
                    self.playback
                        .close_page(view.page)
                        .map_err(|refused| input(format!("{refused}: {:#}", refused.error)))?;
                }
            }
        }
        Ok(())
    }

    /// Ready to present `canvas`: the browser confirmed its activity after a
    /// resume, and the canvas or its view's staged paint shows the current
    /// publication.
    pub(super) fn prepared_for_activation(&self, canvas: CanvasId) -> bool {
        // An unknown page is not ready. It cannot first appear here: the same
        // pass already ran `update`, where it failed the source.
        self.view(canvas)
            .is_some_and(|view| activation_readiness(&self.playback, view).unwrap_or(false))
    }

    /// Uploads the staged paint of `canvas`'s view, if any, and returns the
    /// publication its participants compose. `None` once no presentable
    /// upload remains (a rejected paint left no valid canvas): the canvas is
    /// not ready.
    pub(super) fn produce(
        &mut self,
        gpu: &Gpu,
        canvas: CanvasId,
    ) -> Result<Option<Publication>, RenderError> {
        let index = self.view_index(canvas)?;
        if let Some(paint) = self
            .playback
            .take_frame(&self.views[index].page)
            .map_err(input)?
        {
            self.upload(gpu, index, paint)?;
        }
        let view = &self.views[index];
        let ready = match &view.admission {
            Admission::Ordinary { canvas } => canvas.is_some(),
            Admission::Managed(publisher) => {
                let (document, activation) = browser_publication(&self.playback, &view.page)?;
                publisher.ready(publisher.publication(document, activation), None)
            }
        };
        Ok(view.renderer.publication().filter(|_| ready))
    }

    fn upload(
        &mut self,
        gpu: &Gpu,
        index: usize,
        mut paint: wlr_web::OwnedPaint,
    ) -> Result<(), RenderError> {
        let provenance = paint.source_identity().map(|identity| PublicationReceipt {
            identity,
            sequence: paint.sequence,
            capture: paint.activation_receipt(),
        });
        let playback = &mut self.playback;
        let view = &mut self.views[index];
        let page = &view.page;
        if let Admission::Managed(publisher) = &mut view.admission {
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
                upload_web_paint(&mut view.renderer, gpu, playback, page, &paint, region)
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
        view.admission.uploaded(provenance);
        Ok(())
    }

    /// Composes the canvas of `canvas`'s view into `output` at its own extent.
    pub(super) fn compose(
        &mut self,
        gpu: &Gpu,
        output: &wgpu::Texture,
        publication: Publication,
        canvas: CanvasId,
    ) -> Result<(), RenderError> {
        let index = self.view_index(canvas)?;
        self.views[index]
            .renderer
            .compose(gpu, output, publication)?;
        self.statistics.compositions = self.statistics.compositions.saturating_add(1);
        self.statistics.outputs = self.statistics.outputs.saturating_add(1);
        Ok(())
    }

    /// A native present of `publication`, `accepted` by the manager as the
    /// first present of the current submission identity. Only the view whose
    /// canvas holds `publication` can have presented it; a publication no
    /// view holds any more releases nothing.
    pub(super) fn presented(&mut self, publication: Publication, accepted: bool) {
        let playback = &self.playback;
        let Some(view) = self
            .views
            .iter_mut()
            .find(|view| view.renderer.publication() == Some(publication))
        else {
            return;
        };
        if let Admission::Managed(publisher) = &mut view.admission {
            publisher.presented(
                accepted,
                // An unknown page has no capture. It cannot first appear
                // here: the pass that presented already ran `update`.
                captured_receipt(playback, &view.page).ok().flatten(),
            );
        }
    }

    /// Surface-local pointer input of participant `slot` (`None`: input
    /// stopped, the interaction it holds is cancelled). It goes to the page
    /// of the view the participant composes now; the page drops a pointer of
    /// another viewport (during a move). Stale native input never reaches
    /// the page.
    pub(super) fn surface_input(
        &mut self,
        slot: usize,
        event: Option<wlr_platform::SurfaceInputEvent>,
    ) -> Result<(), RenderError> {
        let canvas = self.table.canvas(slot);
        let pointer = self.pointers.get_mut(slot)?;
        let cancel = match event {
            None => {
                pointer.admission.withdraw();
                pointer.holds.take()
            }
            Some(wlr_platform::SurfaceInputEvent::Geometry(geometry)) => {
                if !pointer.admission.geometry(geometry) {
                    return Ok(());
                }
                pointer.holds.take()
            }
            Some(wlr_platform::SurfaceInputEvent::Pointer(event)) => {
                if !pointer.admission.accept(&event) {
                    return Ok(());
                }
                if matches!(
                    event.kind,
                    wlr_platform::SurfacePointerKind::Cancel {
                        reason: wlr_platform::PointerCancelReason::GeometryChanged
                            | wlr_platform::PointerCancelReason::SurfaceLost
                    }
                ) {
                    pointer.admission.withdraw();
                }
                let Some(canvas) = canvas else {
                    return Ok(());
                };
                let index = self.view_index(canvas)?;
                self.pointers.delivered(slot, canvas);
                return self
                    .playback
                    .surface_pointer(&self.views[index].page, event)
                    .map_err(input);
            }
        };
        let Some(canvas) = cancel else {
            return Ok(());
        };
        let index = self.view_index(canvas)?;
        self.playback
            .cancel_surface_pointer(&self.views[index].page)
            .map_err(input)
    }

    /// Participant `slot`'s surface now has `size`: it composes the view of
    /// that viewport, which may open, resize in place or wait for its
    /// publication. Returns whether the source's canvases, the participant's
    /// canvas or their readiness may have changed; a physical-only change
    /// keeps everything.
    pub(super) fn surface_size(
        &mut self,
        slot: usize,
        size: SurfaceSize,
    ) -> Result<bool, RenderError> {
        let viewport = crate::web::surface_viewport(size).map_err(input)?;
        let before = self.table.canvas(slot);
        let actions = self.table.attach(slot, viewport)?;
        let changed = !actions.is_empty() || self.table.canvas(slot) != before;
        self.follow_table(actions, Some(size))?;
        Ok(changed)
    }

    /// Participant `slot` left: the interaction it held is cancelled, and
    /// the view it was the last to use closes.
    pub(super) fn member_left(&mut self, slot: usize) -> Result<(), RenderError> {
        let actions = self.table.leave(slot)?;
        self.pointers.left(slot)?;
        self.follow_table(actions, None)
    }

    /// Pauses or resumes the browser. Every view keeps its last paint: a
    /// surface that comes back before the browser saw the pause gets no new
    /// one from a page that does not change.
    pub(super) fn set_desktop_paused(&mut self, paused: bool) {
        if self.desktop_paused == paused {
            return;
        }
        self.playback.set_desktop_paused(paused);
        if !paused {
            for view in &mut self.views {
                view.admission.resumed();
            }
        }
        self.desktop_paused = paused;
    }

    /// The browser's own service cadence, bounded for frame delivery.
    pub(super) fn update_interval(&self) -> Duration {
        self.playback
            .update_interval()
            .min(Duration::from_millis(2))
    }

    /// The publication generation an independent output prepares for on
    /// `canvas`; a CLI run has no manager to prepare for.
    pub(super) fn source_generation(&self, canvas: CanvasId) -> Option<u64> {
        match &self.view(canvas)?.admission {
            Admission::Managed(publisher) => Some(publisher.generation()),
            Admission::Ordinary { .. } => None,
        }
    }

    pub(super) fn playback_mut(&mut self) -> &mut WebPlayback {
        &mut self.playback
    }

    /// The identity of the paint in `canvas`, which every present of it
    /// shows, and the upload count; unavailable while the canvas holds no
    /// attributable paint.
    pub(super) fn measurement_source(
        &self,
        canvas: CanvasId,
    ) -> Result<(wlr_platform::measurement::SourceIdentity, u64), wlr_platform::measurement::Fault>
    {
        let paint = self
            .view(canvas)
            .and_then(|view| view.admission.canvas())
            .ok_or(wlr_platform::measurement::Fault::CaptureFailed)?;
        Ok((web_measurement_identity(paint.identity), self.uploads))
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
        interrupted: false,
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
