//! The one source of a Shared group: a Scene or a Video producer behind the
//! same group contract (install, service, produce, compose, pause, retire).
//!
//! An enum, not a trait object (decision `shared/offscreen-bench-output-sink`): two concrete producers, one
//! `match` per call, and each keeps its own types.
use super::logic::Budget;
use super::video::{VideoProducer, VideoStart};
use crate::scene_producer::{Activity, AudioClock, SceneProducer, Start};
use std::{
    sync::Mutex,
    time::{Duration, Instant},
};
use wlr_render::{Gpu, ProductionStatistics, RenderError, shared_scene::Publication};

/// What the first admitted surface prepares the group source from.
pub(crate) enum GroupStart<'source> {
    Scene(Start<'source>),
    Video(VideoStart<'source>),
}

impl<'source> GroupStart<'source> {
    pub(super) fn management(&self) -> Option<&'source crate::manager::WorkerControl> {
        match self {
            Self::Scene(start) => start.management,
            Self::Video(start) => start.management,
        }
    }
    pub(super) fn stop(&self) -> &'source wlr_platform::StopToken {
        match self {
            Self::Scene(start) => start.stop,
            Self::Video(start) => start.stop,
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
}

/// One production: the publication every output composes and its counts.
pub(super) struct Produced {
    pub(super) publication: Publication,
    pub(super) statistics: ProductionStatistics,
}

impl GroupProducer {
    /// Prepares the source for `format`; returns it with its prepared GPU bytes.
    pub(super) fn prepare(
        gpu: &Gpu,
        format: wgpu::TextureFormat,
        start: GroupStart<'_>,
        reserved_bytes: u64,
    ) -> Result<(Self, u64), RenderError> {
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
        }
    }

    /// Wall-time budgets of the source follow the group's playback rate.
    pub(super) fn set_playback_rate(&mut self, rate: wlr_control::protocol::PlaybackRate) {
        match self {
            Self::Scene(producer) => producer.set_playback_rate(rate),
            Self::Video(producer) => producer.set_playback_rate(rate),
        }
    }

    /// Feeds the surface-local pointer of the one output into a Scene's held
    /// camera sample; `None` drops the sample (input stopped). A Video takes
    /// no pointer.
    pub(super) fn surface_input(&mut self, event: Option<wlr_platform::SurfaceInputEvent>) {
        if let Self::Scene(producer) = self {
            match event {
                Some(event) => producer.surface_input(event),
                None => producer.clear_pointer(),
            }
        }
    }

    pub(super) fn scene(&self) -> Option<&SceneProducer> {
        match self {
            Self::Scene(producer) => Some(producer),
            Self::Video(_) => None,
        }
    }

    /// The session a user property change is applied to: the scene renderer,
    /// or Video, which reads no property (as for an independent worker).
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
        }
    }

    pub(super) fn continuous(&self) -> bool {
        match self {
            Self::Scene(producer) => producer.continuous(),
            Self::Video(producer) => producer.continuous(),
        }
    }

    pub(super) fn set_desktop_paused(&mut self, paused: bool) -> Result<(), RenderError> {
        match self {
            Self::Scene(producer) => producer.set_desktop_paused(paused),
            Self::Video(producer) => {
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

    /// Services the source once; returns whether it changed.
    pub(super) fn update(
        &mut self,
        elapsed: Duration,
        activity: Activity,
        frame_at: Instant,
        wall: Instant,
    ) -> Result<bool, RenderError> {
        match self {
            Self::Scene(producer) => Ok(producer
                .update(elapsed, activity, frame_at, wall)?
                .is_some()),
            Self::Video(producer) => producer.update(elapsed),
        }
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

    pub(super) fn set_frame_interval(&mut self, interval: Option<Duration>) {
        if let Self::Scene(producer) = self {
            producer.set_frame_interval(interval);
        }
    }

    pub(super) fn presentation_tick_due(&mut self, at: Instant) -> bool {
        match self {
            Self::Scene(producer) => producer.presentation_tick_due(at),
            Self::Video(_) => false,
        }
    }

    /// A Video's media generation; a Scene has none.
    pub(super) fn media_generation(&self) -> Option<u64> {
        match self {
            Self::Scene(_) => None,
            Self::Video(producer) => producer.media_generation(),
        }
    }

    pub(super) fn prepared_for_activation(&self) -> bool {
        match self {
            Self::Scene(producer) => producer.prepared_for_activation(),
            Self::Video(producer) => producer.ready(),
        }
    }

    /// Produces one frame; `camera` is the size of the output whose pointer
    /// drives a Scene's camera (a Video has no camera).
    pub(super) fn produce(
        &mut self,
        gpu: &Gpu,
        elapsed: Duration,
        epoch: u64,
        camera: Option<[u32; 2]>,
        gpu_budget: Option<&Mutex<Budget>>,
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
                let Some(publication) = producer.produce(gpu)? else {
                    return Ok(None);
                };
                // `ProductionStatistics` is non-exhaustive: only the upload
                // count of this call is a production.
                let mut statistics = ProductionStatistics::default();
                statistics.productions = producer.statistics().productions - before;
                Ok(Some(Produced {
                    publication,
                    statistics,
                }))
            }
        }
    }

    pub(super) fn compose_current(
        &mut self,
        gpu: &Gpu,
        output: &wgpu::Texture,
        publication: Publication,
        pointer_output: Option<[u32; 2]>,
    ) -> Result<(), RenderError> {
        match self {
            Self::Scene(producer) => {
                producer.compose_current(gpu, output, publication, pointer_output)
            }
            Self::Video(producer) => producer.compose(gpu, output, publication),
        }
    }

    pub(super) fn production_statistics(&self) -> Option<ProductionStatistics> {
        match self {
            Self::Scene(producer) => producer.production_statistics(),
            Self::Video(producer) => Some(producer.statistics()),
        }
    }

    pub(super) fn presented(&mut self, publication: Publication) {
        if let Self::Scene(producer) = self {
            producer.presented(publication);
        }
    }

    pub(super) fn source_upload_count(&self) -> Option<u64> {
        match self {
            Self::Scene(producer) => producer.source_upload_count(),
            Self::Video(producer) => Some(producer.uploads()),
        }
    }

    /// The identity a measured independent output claims for this source
    /// under renderer generation `renderer`, with its upload count. This is
    /// available for a Scene without scripts, or for a Video after its first
    /// upload. With an audio master, Video uses the observed media generation.
    pub(super) fn measurement_source(
        &self,
        renderer: u64,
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
        }
    }

    pub(super) fn shutdown(&mut self) -> Result<(), RenderError> {
        match self {
            Self::Scene(producer) => producer.shutdown(),
            Self::Video(producer) => producer.shutdown(),
        }
    }
}
