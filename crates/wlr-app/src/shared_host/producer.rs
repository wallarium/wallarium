//! The one source of a Shared host: a Scene, Video or Web producer behind the
//! same contract (install, service, produce, compose, pause, retire).
//!
//! Which canvas each output composes is the producer's to say (decision
//! `shared/source-canvases`): Scene and Video draw one picture,
//! [`CanvasId::SOLE`], and ignore the canvas argument; Web draws a canvas per
//! browser view, one for each distinct viewport of the outputs (decision
//! `web/views-follow-output-viewports`).
//!
//! An enum, not a trait object (decision `shared/offscreen-bench-output-sink`): concrete producers, one
//! `match` per call, and each keeps its own types.
use super::canvas::{CanvasId, CanvasSet};
use super::logic::Budget;
use super::source::PausedWork;
use super::video::{VideoProducer, VideoStart};
use super::web::{WebProducer, WebStart};
use crate::cleanup::Cleanup;
use crate::scene_producer::{Activity, AudioClock, SceneProducer, Start};
use std::{
    sync::{Arc, Mutex},
    task::Waker,
    time::{Duration, Instant},
};
use wlr_render::{Gpu, ProductionStatistics, RenderError, shared_scene::Publication};

/// What the first admitted surface prepares the group source from.
pub(crate) enum GroupStart<'source> {
    Scene(Start<'source>),
    Video(VideoStart<'source>),
    /// Boxed: the browser configuration dwarfs the other starts.
    Web(Box<WebStart<'source>>),
}

impl<'source> GroupStart<'source> {
    pub(super) fn management(&self) -> Option<&'source crate::manager::WorkerControl> {
        match self {
            Self::Scene(start) => start.management,
            Self::Video(start) => start.management,
            Self::Web(start) => start.management,
        }
    }
    /// The cache of the images decoded for the scene.
    pub(super) fn images(&self) -> Option<Arc<crate::image_cache::ImageCache>> {
        match self {
            Self::Scene(start) => start.images.clone(),
            Self::Video(_) | Self::Web(_) => None,
        }
    }
    /// Whether the picture runs on the source clock, whose rate the manager
    /// hears. The browser owns Web page time (decision
    /// `web/independent-web-through-shared-host`).
    pub(super) fn media_clock(&self) -> bool {
        !matches!(self, Self::Web(_))
    }
    /// Whether surface-local pointer input reaches the source from every
    /// output of a group: a page takes each output's pointer in its own
    /// view, while a Scene camera follows one output (decision
    /// `video/parallax-in-shared-passthrough`).
    pub(super) fn pointer_from_every_output(&self) -> bool {
        matches!(self, Self::Web(_))
    }
    /// The kind of display parking is decided from (decision
    /// `manager/output-change-parked-processes`, point 6).
    pub(super) fn park_profile(&self) -> crate::manager::parking::ParkProfile {
        use crate::manager::parking::ParkProfile;
        match self {
            Self::Scene(_) => ParkProfile::Scene,
            Self::Video(start) => ParkProfile::Video {
                output: start.output,
                own_sound: start.sound.is_some(),
            },
            Self::Web(_) => ParkProfile::Web,
        }
    }
    pub(super) fn stop(&self) -> &'source wlr_platform::StopToken {
        match self {
            Self::Scene(start) => start.stop,
            Self::Video(start) => start.stop,
            Self::Web(start) => start.stop,
        }
    }
}

impl<'source> From<Start<'source>> for GroupStart<'source> {
    fn from(start: Start<'source>) -> Self {
        Self::Scene(start)
    }
}

pub(super) enum GroupProducer {
    Scene(Box<SceneProducer>),
    Video(Box<VideoProducer>),
    Web(Box<WebProducer>),
}

/// One production: the publication the outputs of its canvas compose and its counts.
pub(super) struct Produced {
    pub(super) publication: Publication,
    pub(super) statistics: ProductionStatistics,
}

impl Produced {
    /// A frame-upload production (Video, Web): `uploads` of this call are
    /// its only count; `None` when no publication is presentable.
    fn uploads(publication: Option<Publication>, uploads: u64) -> Option<Self> {
        // `ProductionStatistics` is non-exhaustive: only the upload count of
        // this call is a production.
        let mut statistics = ProductionStatistics::default();
        statistics.productions = uploads;
        publication.map(|publication| Self {
            publication,
            statistics,
        })
    }
}

impl GroupProducer {
    /// Prepares the source for `format` on the GPU of the first admitted
    /// surface, of `surface` size; returns it with its prepared GPU bytes.
    /// `frame_rate`: the fastest configured cap of the outputs, the rate a page
    /// is told and its browser starts at.
    ///
    /// # Errors
    /// The refusal with whether the preparation left nothing running.
    pub(super) fn prepare(
        gpu: &Arc<Gpu>,
        format: wgpu::TextureFormat,
        start: GroupStart<'_>,
        reserved_bytes: u64,
        surface: wlr_platform::SurfaceSize,
        frame_rate: u32,
    ) -> Result<(Self, u64), Cleanup> {
        match start {
            GroupStart::Scene(start) => {
                let producer = SceneProducer::prepare(gpu, format, start, reserved_bytes)?;
                let bytes = producer.prepared_gpu_bytes();
                Ok((Self::Scene(Box::new(producer)), bytes))
            }
            // Video textures follow the decoded frame; the output budget
            // covers the surfaces. A 4K RGBA frame plus NV12 planes is far
            // below the scene budget.
            GroupStart::Video(start) => {
                crate::video::enable_hw_decode(gpu);
                Ok((
                    Self::Video(Box::new(VideoProducer::prepare(gpu, format, start)?)),
                    0,
                ))
            }
            // The canvases follow the page viewports, like a decoded frame.
            GroupStart::Web(start) => Ok((
                Self::Web(Box::new(WebProducer::prepare(
                    gpu, format, *start, surface, frame_rate,
                )?)),
                0,
            )),
        }
    }

    /// Wall-time budgets of the source follow the group's playback rate.
    pub(super) fn set_playback_rate(&mut self, rate: wlr_control::protocol::PlaybackRate) {
        match self {
            Self::Scene(producer) => producer.set_playback_rate(rate),
            Self::Video(producer) => producer.set_playback_rate(rate),
            // Web refuses a playback rate before preparation (`playback_rate`).
            Self::Web(_) => {}
        }
    }

    /// Feeds the surface-local pointer of output `slot`; `None` drops the
    /// held sample or interaction (input stopped). A Scene's camera takes the
    /// pointer of the `sole_output` of its source only; a Web page takes each
    /// output's pointer in the view that output composes; a Video takes none.
    pub(super) fn surface_input(
        &mut self,
        slot: usize,
        sole_output: bool,
        event: Option<wlr_platform::SurfaceInputEvent>,
    ) -> Result<(), RenderError> {
        match self {
            Self::Scene(producer) => {
                if sole_output {
                    match event {
                        Some(event) => producer.surface_input(event),
                        None => producer.clear_pointer(),
                    }
                }
                Ok(())
            }
            Self::Video(_) => Ok(()),
            Self::Web(producer) => producer.surface_input(slot, event),
        }
    }

    /// Output `slot`'s surface now has `size`; returns whether the source's
    /// canvases, the output's canvas or their readiness may have changed.
    /// Only a Web page follows its surfaces.
    pub(super) fn surface_size(
        &mut self,
        slot: usize,
        size: wlr_platform::SurfaceSize,
    ) -> Result<bool, RenderError> {
        match self {
            Self::Scene(_) | Self::Video(_) => Ok(false),
            Self::Web(producer) => producer.surface_size(slot, size),
        }
    }

    /// Output `slot` left the source: a Web view it was the last to use
    /// closes.
    pub(super) fn member_left(&mut self, slot: usize) -> Result<(), RenderError> {
        match self {
            Self::Scene(_) | Self::Video(_) => Ok(()),
            Self::Web(producer) => producer.member_left(slot),
        }
    }

    pub(super) fn scene(&self) -> Option<&SceneProducer> {
        match self {
            Self::Scene(producer) => Some(producer),
            Self::Video(_) | Self::Web(_) => None,
        }
    }

    /// The session a user property change is applied to: the scene renderer,
    /// the page, or Video, which reads no property (as for an independent worker).
    pub(super) fn live_target<'a>(
        &'a mut self,
        gpu: &'a Gpu,
    ) -> crate::live_properties::LiveTarget<'a> {
        match self {
            Self::Scene(producer) => crate::live_properties::LiveTarget::Scene {
                renderer: producer.renderer_mut(),
                gpu,
            },
            Self::Video(_) => crate::live_properties::LiveTarget::Video,
            Self::Web(producer) => crate::live_properties::LiveTarget::Web(producer.playback_mut()),
        }
    }

    pub(super) fn continuous(&self) -> bool {
        match self {
            Self::Scene(producer) => producer.continuous(),
            Self::Video(producer) => producer.continuous(),
            // A page changes when it paints.
            Self::Web(_) => false,
        }
    }

    pub(super) fn set_desktop_paused(&mut self, paused: bool) -> Result<(), RenderError> {
        match self {
            Self::Scene(producer) => producer.set_desktop_paused(paused),
            Self::Video(producer) => {
                producer.set_desktop_paused(paused);
                Ok(())
            }
            Self::Web(producer) => {
                producer.set_desktop_paused(paused);
                Ok(())
            }
        }
    }

    pub(super) fn sync_desktop_mute(&mut self, management: Option<&crate::manager::WorkerControl>) {
        if let (Self::Video(producer), Some(control)) = (self, management) {
            producer.sync_sound(control);
        }
    }

    pub(super) fn report_missing_audio(
        &mut self,
        management: Option<&crate::manager::WorkerControl>,
    ) {
        if let (Self::Video(producer), Some(control)) = (self, management) {
            producer.report_missing_audio(control);
        }
    }

    /// The canvas output `slot` composes; `None` while it has no picture.
    pub(super) fn canvas(&self, slot: usize) -> Option<CanvasId> {
        match self {
            Self::Scene(_) | Self::Video(_) => Some(CanvasId::SOLE),
            Self::Web(producer) => producer.canvas(slot),
        }
    }

    /// The open canvases.
    pub(super) fn canvases(&self) -> Result<CanvasSet, RenderError> {
        match self {
            Self::Scene(_) | Self::Video(_) => Ok(CanvasSet::sole()),
            Self::Web(producer) => producer.canvases(),
        }
    }

    /// Services the source once; returns the canvases it changed.
    pub(super) fn update(
        &mut self,
        elapsed: Duration,
        activity: Activity,
        frame_at: Instant,
        wall: Instant,
    ) -> Result<CanvasSet, RenderError> {
        let changed = match self {
            Self::Scene(producer) => producer
                .update(elapsed, activity, frame_at, wall)?
                .is_some(),
            Self::Video(producer) => producer.update(elapsed)?,
            Self::Web(producer) => return producer.update(),
        };
        Ok(if changed {
            CanvasSet::sole()
        } else {
            CanvasSet::default()
        })
    }

    pub(super) fn update_interval(
        &self,
        audio: AudioClock,
        cap: Duration,
        frame_interval: Option<Duration>,
    ) -> Duration {
        match self {
            Self::Scene(producer) => self
                .frame_paced_service_interval(audio, frame_interval)
                .unwrap_or_else(|| producer.update_interval(audio, cap)),
            Self::Video(producer) => producer.update_interval(),
            Self::Web(producer) => producer.update_interval(),
        }
    }

    /// Computes the interval that can be repaced when a scene's frame cadence changes.
    pub(super) fn frame_paced_service_interval(
        &self,
        audio: AudioClock,
        frame_interval: Option<Duration>,
    ) -> Option<Duration> {
        let frame_interval = frame_interval?;
        let scene = self.scene()?;
        // The active outputs' frame interval replaces the attached cap. Audio
        // (34 ms) and property work stay upper bounds of the interval; a static
        // scene keeps its background cadence instead of the frame rate.
        Some(scene.update_interval(audio, frame_interval))
    }

    /// What the paused source still has to poll after a service. Scene polls
    /// its own unfinished preparation; a Video's paused work (audio
    /// preparation) wakes the source when it ends; a paused Web page is
    /// still polled at its own interval.
    pub(super) fn paused_work(&mut self) -> PausedWork {
        match self {
            Self::Scene(producer) => {
                if producer.paused_work_pending() {
                    PausedWork::Poll
                } else {
                    PausedWork::Idle
                }
            }
            Self::Video(_) => PausedWork::Idle,
            Self::Web(_) => PausedWork::Poll,
        }
    }

    /// Registers the waker an owned preparation thread wakes when it ends,
    /// so a paused source learns of it without polling.
    pub(super) fn set_preparation_waker(&mut self, waker: &Waker) {
        match self {
            Self::Scene(producer) => producer.set_preparation_waker(waker),
            Self::Video(producer) => producer.set_preparation_waker(waker),
            Self::Web(_) => {}
        }
    }

    /// The interval of the fastest output that shows frames; `None` while none does.
    pub(super) fn set_frame_interval(&mut self, interval: Option<Duration>) {
        match self {
            Self::Scene(producer) => producer.set_frame_interval(interval),
            Self::Web(producer) => producer.set_frame_interval(interval),
            Self::Video(_) => {}
        }
    }

    pub(super) fn presentation_tick_due(&mut self, at: Instant) -> bool {
        match self {
            Self::Scene(producer) => producer.presentation_tick_due(at),
            Self::Video(_) | Self::Web(_) => false,
        }
    }

    /// The source generation an independent output prepares for: a Video's
    /// media generation or a managed Web page's publication generation; a
    /// Scene has none.
    pub(super) fn source_generation(&self, canvas: CanvasId) -> Option<u64> {
        match self {
            Self::Scene(_) => None,
            Self::Video(producer) => producer.media_generation(),
            Self::Web(producer) => producer.source_generation(canvas),
        }
    }

    /// Whether `canvas` can be shown.
    pub(super) fn prepared_for_activation(&self, canvas: CanvasId) -> bool {
        match self {
            Self::Scene(producer) => producer.prepared_for_activation(),
            Self::Video(producer) => producer.ready(),
            Self::Web(producer) => producer.prepared_for_activation(canvas),
        }
    }

    /// Produces one frame of `canvas`; `camera` is the size of the output whose pointer
    /// drives a Scene's camera (a Video or Web page has no camera).
    pub(super) fn produce(
        &mut self,
        gpu: &Gpu,
        elapsed: Duration,
        epoch: u64,
        camera: Option<[u32; 2]>,
        gpu_budget: Option<&Mutex<Budget>>,
        canvas: CanvasId,
    ) -> Result<Option<Produced>, RenderError> {
        match self {
            Self::Scene(producer) => {
                if let Some(budget) = gpu_budget
                    && producer.has_live_image_updates()
                {
                    // Surface admission and the replacement share one budget.
                    // Publish the resulting charge before any resize can reserve.
                    let mut budget = budget.lock().expect("GPU reservation poisoned");
                    producer.commit_live(gpu, budget.surface_bytes());
                    budget.scene(producer.prepared_gpu_bytes())?;
                } else {
                    producer.commit_live(gpu, 0);
                }
                let production = producer.produce(gpu, elapsed, epoch, camera)?;
                Ok(Some(Produced {
                    publication: production.publication(),
                    statistics: production.statistics(),
                }))
            }
            Self::Video(producer) => {
                let before = producer.statistics().productions;
                let publication = producer.produce(gpu)?;
                Ok(Produced::uploads(
                    publication,
                    producer.statistics().productions - before,
                ))
            }
            Self::Web(producer) => {
                let before = producer.statistics().productions;
                let publication = producer.produce(gpu, canvas)?;
                Ok(Produced::uploads(
                    publication,
                    producer.statistics().productions - before,
                ))
            }
        }
    }

    /// Composes `publication` of `canvas` into `output`.
    pub(super) fn compose_current(
        &mut self,
        gpu: &Gpu,
        output: &wgpu::Texture,
        publication: Publication,
        pointer_output: Option<[u32; 2]>,
        canvas: CanvasId,
    ) -> Result<(), RenderError> {
        match self {
            Self::Scene(producer) => {
                producer.compose_current(gpu, output, publication, pointer_output)
            }
            Self::Video(producer) => producer.compose(gpu, output, publication),
            Self::Web(producer) => producer.compose(gpu, output, publication, canvas),
        }
    }

    /// The production `canvas` can still be composed from, also while the
    /// source is paused and no output presents it; `None` before the first.
    pub(super) fn publication(&self, canvas: CanvasId) -> Option<Publication> {
        match self {
            Self::Scene(producer) => producer.current_publication(),
            Self::Video(producer) => producer.publication(),
            Self::Web(producer) => producer.publication(canvas),
        }
    }

    pub(super) fn production_statistics(&self) -> Option<ProductionStatistics> {
        match self {
            Self::Scene(producer) => producer.production_statistics(),
            Self::Video(producer) => Some(producer.statistics()),
            Self::Web(producer) => Some(producer.statistics()),
        }
    }

    /// A native present of `publication`; `accepted`: the manager took it as
    /// the first present of the current submission identity (only a Web
    /// activation capture waits for that).
    pub(super) fn presented(&mut self, publication: Publication, accepted: bool) {
        match self {
            Self::Scene(producer) => producer.presented(publication),
            Self::Video(_) => {}
            Self::Web(producer) => producer.presented(publication, accepted),
        }
    }

    /// Frees what a source nobody shows prepared for its next frames.
    pub(super) fn release_prepared_frames(&mut self) {
        match self {
            Self::Scene(producer) => producer.release_prepared_frames(),
            Self::Video(_) | Self::Web(_) => {}
        }
    }

    pub(super) fn source_upload_count(&self) -> Option<u64> {
        match self {
            Self::Scene(producer) => producer.source_upload_count(),
            Self::Video(producer) => Some(producer.uploads()),
            Self::Web(producer) => Some(producer.uploads()),
        }
    }

    /// The identity a measured independent output claims for `canvas` of
    /// this source under renderer generation `renderer`, with its upload count. This is
    /// available for a Scene without scripts, for a Video after its first
    /// upload, or for a Web page after its first upload of a ready document.
    /// With an audio master, Video uses the observed media generation.
    pub(super) fn measurement_source(
        &self,
        renderer: u64,
        canvas: CanvasId,
    ) -> Result<(wlr_platform::measurement::SourceIdentity, u64), wlr_platform::measurement::Fault>
    {
        use wlr_platform::measurement::{Fault, SourceIdentity};
        match self {
            Self::Scene(producer) if !producer.has_scripts() => Ok((
                SourceIdentity::Scene {
                    session: renderer,
                    revision: 0,
                },
                producer
                    .source_upload_count()
                    .ok_or(Fault::CounterOverflow)?,
            )),
            Self::Scene(_) => Err(Fault::CaptureFailed),
            Self::Video(producer) => {
                let uploads = producer.uploads();
                if uploads == 0 {
                    return Err(Fault::CaptureFailed);
                }
                let generation = if producer.has_audio_master() {
                    producer.media_generation().ok_or(Fault::CaptureFailed)?
                } else {
                    0
                };
                Ok((
                    SourceIdentity::Video {
                        session: renderer,
                        generation,
                    },
                    uploads,
                ))
            }
            Self::Web(producer) => producer.measurement_source(canvas),
        }
    }

    pub(super) fn shutdown(&mut self) -> Result<(), Cleanup> {
        match self {
            Self::Scene(producer) => producer.shutdown().map_err(Cleanup::unconfirmed),
            Self::Video(producer) => producer.shutdown().map_err(Cleanup::unconfirmed),
            Self::Web(producer) => producer.shutdown(),
        }
    }
}
