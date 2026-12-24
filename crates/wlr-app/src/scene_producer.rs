//! Single scene owner reused by ordinary and explicitly mirrored presentation.
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use wlr_render::{
    Gpu, MediaThumbnail, Placement, ProductionStatistics, RenderError, SceneRenderer,
    shared_scene::Publication,
};

use crate::{
    cleanup::Cleanup,
    media::{Received, ThumbnailImage},
    scene_pointer::{PointerFrame, PointerPlacement, ScenePointer},
    scene_script_live::{CursorGeometry, FrameInputs, Inputs, TickSample},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Activity {
    Running,
    Presenting,
    Paused,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AudioClock {
    Local,
    Hosted,
}

pub(crate) struct Start<'source> {
    pub scene: &'source mut wlr_content::Scene,
    pub scripts: &'source mut crate::scene_script_host::Factory,
    pub management: Option<&'source crate::manager::WorkerControl>,
    pub stop: &'source wlr_platform::StopToken,
    pub monitor: Option<&'source str>,
    pub sound: Option<(wlr_audio::PlaybackOptions, crate::audio::GroupClient)>,
    /// Fit and position of the scene on every output.
    pub placement: Placement,
    /// The disk cache holding the images decoded for this scene until the
    /// presenters show a frame.
    pub images: Option<Arc<crate::image_cache::ImageCache>>,
}

/// An analysis capture source waiting for its gate.
struct HeldMonitor {
    source: String,
    gate: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

#[derive(Default)]
struct SceneMediaThumbnails {
    ids: [Option<u64>; 2],
    /// Keep only the newest images while desktop presentation is paused.
    pending: Option<[Option<Arc<ThumbnailImage>>; 2]>,
}

impl SceneMediaThumbnails {
    fn receive(&mut self, received: &Received) {
        let images = [&received.thumbnail, &received.previous_thumbnail];
        let ids = images.map(|image| image.as_ref().map(|image| image.id));
        if ids != self.ids {
            self.ids = ids;
            self.pending = Some(images.map(|image| image.as_ref().map(Arc::clone)));
        }
    }

    fn apply(&mut self, renderer: &mut SceneRenderer) -> Result<bool, RenderError> {
        let Some([current, previous]) = &self.pending else {
            return Ok(false);
        };
        fn borrow(image: &ThumbnailImage) -> MediaThumbnail<'_> {
            MediaThumbnail {
                id: image.id,
                width: image.width,
                height: image.height,
                rgba: &image.rgba,
            }
        }
        let changed = renderer.set_media_thumbnails(
            current.as_deref().map(borrow),
            previous.as_deref().map(borrow),
        )?;
        self.pending = None;
        Ok(changed)
    }
}

pub(crate) struct SceneProducer {
    desktop_paused: bool,
    continuous: bool,
    audio_reactive: bool,
    renderer: Box<SceneRenderer>,
    /// Authored camera parallax; the camera is advanced only when present.
    parallax: bool,
    pointer: ScenePointer,
    /// Pointer state waiting for a matching native present.
    pending_pointer_frame: Option<PointerFrame>,
    /// Buffer released by a superseded production or presentation.
    spare_cursor_geometry: Option<Arc<CursorGeometry>>,
    #[cfg(test)]
    cursor_geometry_allocations: usize,
    clock: Option<ActiveSceneClock>,
    monitor: Option<Box<crate::scene_audio::SceneMonitor>>,
    /// A capture not opened yet: a Shared group candidate's root opens it
    /// when the group's one capture moves to it (`permit-audio`, decision
    /// `audio/group-generation-handoff`).
    held_monitor: Option<Box<HeldMonitor>>,
    /// Sends the analysis state of `monitor` to the manager (decision `audio/analysis-enabled-by-default`).
    analysis: crate::audio::AnalysisReporter,
    sounds: Option<Box<crate::scene_audio::SceneSounds>>,
    /// Decoders of the scene's video textures; empty without any.
    videos: crate::scene_video::SceneVideos,
    scripts: Option<Box<crate::scene_script_host::Session>>,
    /// Whole-scene live SceneScript, leased from the factory.
    live: Option<crate::scene_script_host::LiveLease>,
    media_control: Option<crate::manager::WorkerControl>,
    media_revision: u64,
    media_thumbnails: Option<SceneMediaThumbnails>,
    /// Last sampled spectrum, the audio input of live scripts.
    /// Boxed: 16/32/64 stereo bands would dominate the producer's size.
    spectrum: Option<Box<wlr_content::AudioSpectrum>>,
    /// Sample and wall instants received by the most recent update.
    #[cfg(all(test, feature = "bench"))]
    pub(crate) last_update_instants: Option<(Instant, Instant)>,
}

impl SceneProducer {
    pub(crate) fn prepare(
        gpu: &Gpu,
        format: wgpu::TextureFormat,
        start: Start<'_>,
        reserved_bytes: u64,
    ) -> Result<Self, Cleanup> {
        let Start {
            scene,
            scripts,
            management,
            stop,
            monitor,
            sound,
            placement,
            // The presenters store what they hold after a frame.
            images: _,
        } = start;
        scripts
            .restore(scene)
            .map_err(|error| Cleanup::confirmed(RenderError::Input(error.to_string())))?;
        let mut live = scripts
            .lease_live()
            .map_err(|error| Cleanup::confirmed(RenderError::Input(error.to_string())))?;
        let new_renderer = |scene: &wlr_content::Scene| {
            SceneRenderer::new_with_reserved(gpu, scene, format, reserved_bytes)
        };
        let mut renderer = match &mut live {
            Some(lease) => {
                let live = lease.get();
                live.prepare_scene(scene, new_renderer)
                    .inspect(|renderer| live.attach_renderer(renderer))
            }
            None => new_renderer(scene),
        }
        .map_err(Cleanup::confirmed)?;
        let script_reads_media = live.as_mut().is_some_and(|lease| lease.get().reads_media());
        let reads_thumbnails = renderer.has_media_thumbnail_slots();
        let media_control = management
            .filter(|_| script_reads_media || reads_thumbnails)
            .cloned();
        let static_scene = proven_static_scene(scene, &renderer);
        let animated_images = renderer.has_animated_images();
        renderer.set_placement(placement);
        let clock = live_scene_clock(
            renderer.uses_particle_pool(),
            animated_images,
            management.is_some_and(crate::manager::WorkerControl::controller_audio),
        );
        let gate = management.and_then(crate::manager::WorkerControl::analysis_gate);
        let held_monitor = match (monitor, gate) {
            (Some(source), Some(gate)) => Some(Box::new(HeldMonitor {
                source: source.to_owned(),
                gate,
            })),
            _ => None,
        };
        let mut monitor = monitor
            .filter(|_| held_monitor.is_none())
            .map(crate::scene_audio::SceneMonitor::new)
            .transpose()
            .map_err(|error| Cleanup::of_preparation(&error))?;
        let mut sounds = match sound
            .map(|(options, group)| {
                let cancel = wlr_video::PrepareCancel::stopped_by(stop.shared_flag());
                crate::scene_audio::SceneSounds::new(scene, options, group, cancel)
            })
            .transpose()
        {
            Ok(sounds) => sounds.flatten(),
            Err(primary) => {
                let cleanup = monitor
                    .as_mut()
                    .map_or(Ok(()), crate::scene_audio::SceneMonitor::stop);
                return Err(Cleanup::of_preparation(&crate::cleanup::failed(
                    primary, cleanup,
                )));
            }
        };
        // Keep the existing transactional startup order: no script owner exists
        // until every fallible GPU/audio/video preparation has completed.
        let started = crate::scene_video::SceneVideos::open(
            scene,
            &renderer,
            wlr_video::PrepareCancel::stopped_by(stop.shared_flag()),
        )
        .and_then(|mut videos| match scripts.launch(scene, management, stop) {
            Ok(scripts) => Ok((videos, scripts)),
            Err(primary) => {
                crate::web::finish(Err(primary.context("script factory")), videos.stop())
            }
        });
        let (videos, scripts) = match started {
            Ok(started) => started,
            Err(primary) => {
                let monitor_result = monitor
                    .as_mut()
                    .map_or(Ok(()), crate::scene_audio::SceneMonitor::stop);
                let sound_result = sounds.as_mut().map_or(Ok(()), |sounds| sounds.stop());
                let cleanup = crate::web::finish(monitor_result, sound_result);
                if let Some(sounds) = &mut sounds {
                    sounds.finish_shutdown(cleanup.is_err());
                }
                return Err(Cleanup::of_preparation(&crate::cleanup::failed(
                    primary, cleanup,
                )));
            }
        };
        Ok(Self {
            desktop_paused: false,
            continuous: !static_scene || scripts.is_some() || animated_images,
            audio_reactive: scene.reads_audio_spectrum(),
            renderer: Box::new(renderer),
            parallax: scene.parallax.is_some(),
            pointer: ScenePointer::default(),
            pending_pointer_frame: None,
            spare_cursor_geometry: None,
            #[cfg(test)]
            cursor_geometry_allocations: 0,
            clock,
            monitor: monitor.map(Box::new),
            held_monitor,
            analysis: crate::audio::AnalysisReporter::new(management),
            sounds: sounds.map(Box::new),
            videos,
            scripts: scripts.map(Box::new),
            live,
            media_control,
            media_revision: 0,
            media_thumbnails: reads_thumbnails.then(SceneMediaThumbnails::default),
            spectrum: None,
            #[cfg(all(test, feature = "bench"))]
            last_update_instants: None,
        })
    }

    /// The host now scales media time by `rate`: thresholds sized in wall
    /// time follow it (the long-gap pause, a script tick's `frametime`).
    pub(crate) fn set_playback_rate(&mut self, rate: wlr_control::protocol::PlaybackRate) {
        if let Some(clock) = &mut self.clock {
            clock.set_playback_rate(rate);
        }
        if let Some(live) = &mut self.live {
            live.get().set_playback_rate(rate);
        }
        self.videos.set_playback_rate(rate);
    }

    /// Changes intentional activity without changing source, script or audio ownership.
    /// The host supplies elapsed time excluding policy pauses, including hosted clocks.
    pub(crate) fn set_desktop_paused(&mut self, paused: bool) -> Result<(), RenderError> {
        if self.desktop_paused == paused {
            return Ok(());
        }
        if let Some(sounds) = &mut self.sounds {
            sounds
                .set_desktop_paused(paused)
                .map_err(|error| RenderError::Input(error.to_string()))?;
        }
        if let Some(monitor) = &self.monitor {
            monitor.set_paused(paused);
        }
        if let Some(clock) = &mut self.clock {
            clock.previous = None;
        }
        self.desktop_paused = paused;
        Ok(())
    }

    /// The renderer, for user-property changes in place (`live_properties`).
    pub(crate) fn renderer_mut(&mut self) -> &mut SceneRenderer {
        &mut self.renderer
    }

    /// Supplies the applied output interval to the renderer and live scripts.
    pub(crate) fn set_frame_interval(&mut self, interval: Option<Duration>) {
        self.renderer.set_frame_interval(interval);
        if let Some(live) = &mut self.live {
            live.get().set_frame_interval(interval);
        }
    }

    /// Whether paused work is left that only polling finishes: the first
    /// frames of video textures (bounded by their preparation deadline) and
    /// a live script tick or request in flight (bounded by the tick
    /// deadline). Sound preparation and script session events wake the
    /// source themselves ([`Self::set_preparation_waker`]); an idle live
    /// worker gets no tick while paused.
    pub(crate) fn paused_work_pending(&mut self) -> bool {
        !self.videos.ready() || self.live.as_mut().is_some_and(|live| live.get().busy())
    }

    /// `waker` is woken when the sound preparation ends and by every script
    /// session event.
    pub(crate) fn set_preparation_waker(&mut self, waker: &std::task::Waker) {
        if let Some(sounds) = &self.sounds {
            sounds.set_preparation_waker(waker);
        }
        if let Some(scripts) = &mut self.scripts {
            scripts.set_event_waker(waker);
        }
    }

    pub(crate) fn presentation_tick_due(&mut self, at: Instant) -> bool {
        !self.desktop_paused
            && self
                .live
                .as_mut()
                .is_some_and(|live| live.get().presentation_tick_due(at))
    }

    pub(crate) fn release_prepared_frames(&mut self) {
        self.renderer.release_prepared_frames();
    }

    #[cfg(all(test, feature = "bench"))]
    pub(crate) fn prepared_frame_buffers(&mut self) -> usize {
        self.renderer.prepared_frame_buffers()
    }

    pub(crate) fn continuous(&self) -> bool {
        self.continuous
    }
    pub(crate) fn has_scripts(&self) -> bool {
        self.scripts.is_some()
    }
    pub(crate) fn ready(&self) -> bool {
        self.scripts
            .as_deref()
            .is_none_or(crate::scene_script_host::Session::ready)
    }
    /// Scripts are ready, sounds prepared and every video texture has a frame:
    /// the first shown frame is complete.
    pub(crate) fn prepared_for_activation(&self) -> bool {
        self.ready()
            && self
                .sounds
                .as_ref()
                .is_none_or(|sounds| sounds.prepared_for_activation())
            && self.videos.ready()
    }
    pub(crate) fn source_upload_count(&self) -> Option<u64> {
        self.renderer.source_upload_count()
    }
    /// Returns observed stable configuration; output receipts must bind actual frames.
    /// Factory configuration is immutable; animated script commits are not revisions.
    pub(crate) fn measurement_source_identity(
        &self,
    ) -> Option<wlr_platform::measurement::SourceIdentity> {
        let (session, revision) = if let Some(scripts) = &self.scripts {
            let observed = scripts.measurement_binding();
            if !observed.ready || observed.degraded {
                return None;
            }
            (observed.generation, observed.configuration_revision)
        } else {
            (self.renderer.source_generation(), 0)
        };
        Some(wlr_platform::measurement::SourceIdentity::Scene { session, revision })
    }
    pub(crate) fn measurement_script_binding(
        &self,
    ) -> Option<crate::scene_script_host::MeasurementBinding> {
        self.scripts
            .as_ref()
            .map(|scripts| scripts.measurement_binding())
    }
    pub(crate) fn measurement_renderer_generation(&self) -> u64 {
        self.renderer.source_generation()
    }
    pub(crate) fn prepared_gpu_bytes(&self) -> u64 {
        self.renderer.prepared_gpu_bytes()
    }
    pub(crate) fn update_interval(&self, audio_clock: AudioClock, cap: Duration) -> Duration {
        let audio =
            (self.monitor.is_some() || self.sounds.is_some() || audio_clock == AudioClock::Hosted)
                .then_some(Duration::from_millis(34));
        let background = self.scripts.as_ref().map_or(audio, |scripts| {
            let interval = scripts.interval();
            Some(audio.map_or(interval, |audio| audio.min(interval)))
        });
        scene_service_interval(
            background,
            cap,
            self.continuous || self.audio_reactive,
            self.live.is_some(),
        )
    }
    /// Opens a held analysis capture once its gate is open. A capture that
    /// fails to open leaves the scene without a spectrum, as at start.
    fn open_held_monitor(&mut self) {
        let Some(held) = self
            .held_monitor
            .take_if(|held| held.gate.load(std::sync::atomic::Ordering::Acquire))
        else {
            return;
        };
        match crate::scene_audio::SceneMonitor::new(&held.source) {
            Ok(monitor) => {
                monitor.set_paused(self.desktop_paused);
                self.monitor = Some(Box::new(monitor));
            }
            Err(error) => eprintln!("sound analysis capture did not open: {error:#}"),
        }
    }
    pub(crate) fn media_time(&mut self, elapsed: Duration) -> Duration {
        scene_media_time(&mut self.clock, elapsed)
    }

    #[cfg(all(test, feature = "bench"))]
    pub(crate) fn active_clock_for_test(&mut self) -> &mut ActiveSceneClock {
        self.clock.get_or_insert_with(ActiveSceneClock::default)
    }

    /// Services scripts/monitor/sounds exactly once at the source boundary.
    /// Output demand and actual native submit acknowledgements remain host-local.
    ///
    /// `frame_at` is the sample instant for `elapsed`, possibly a predicted
    /// commit. `wall` is the actual service instant for worker supervision.
    pub(crate) fn update(
        &mut self,
        elapsed: Duration,
        activity: Activity,
        frame_at: Instant,
        wall: Instant,
    ) -> Result<Option<crate::presentation::Content>, RenderError> {
        #[cfg(all(test, feature = "bench"))]
        {
            self.last_update_instants = Some((frame_at, wall));
        }
        let active = activity != Activity::Paused && !self.desktop_paused;
        self.open_held_monitor();
        // First video frames arrive before activation, paused or not, anchored
        // at the media time the next production starts from.
        self.videos
            .service(scene_media_time_now(self.clock.as_ref(), elapsed))
            .map_err(|error| RenderError::Input(format!("{error:#}")))?;
        if let Some(scripts) = &mut self.scripts {
            scripts
                .update(&mut self.renderer, active)
                .map_err(|error| RenderError::Input(error.to_string()))?;
        }
        let media = self
            .media_control
            .as_ref()
            .and_then(|control| control.media_since(self.media_revision));
        if let Some(received) = &media {
            self.media_revision = received.update.revision;
            if let Some(thumbnails) = &mut self.media_thumbnails {
                thumbnails.receive(received);
            }
        }
        if let Some(live) = &mut self.live {
            // Never blocks: polls the worker and queues the next tick.
            let live = live.get();
            let runtime = scene_media_time(&mut self.clock, elapsed);
            let inputs = Inputs {
                audio: self.spectrum.as_deref().copied(),
                media: media.filter(|_| live.reads_media()),
                ..Inputs::from_surface(&self.pointer)
            };
            let consumed = live.service(
                runtime,
                active,
                FrameInputs::from_surface(&inputs, &self.pointer, &self.renderer),
                match activity {
                    Activity::Presenting => TickSample::Presentation(frame_at),
                    Activity::Running | Activity::Paused => frame_at.into(),
                },
                wall,
                self.renderer.hit_geometry_revision(),
                |image, point| self.renderer.image_quad_point(image, point),
            );
            self.pointer.consume_edges(consumed);
        }
        if self.desktop_paused {
            // Paused: take a finished sound preparation; no tick or
            // publication. The paused source services this only on the pause
            // edge, on a preparation's wake and while `paused_work_pending`.
            if let Some(sounds) = &mut self.sounds {
                sounds
                    .update(elapsed)
                    .map_err(|error| RenderError::Input(error.to_string()))?;
            }
            return Ok(None);
        }
        let audio_changed = if let Some(monitor) = &mut self.monitor {
            let spectrum = monitor.sample(Instant::now());
            if let Some(report) = monitor.report() {
                self.analysis.report(report);
            }
            match &mut self.spectrum {
                Some(held) => **held = spectrum,
                None => self.spectrum = Some(Box::new(spectrum)),
            }
            self.renderer.set_audio_spectrum_changed(&spectrum)?
        } else {
            false
        };
        if let Some(sounds) = &mut self.sounds {
            let visual_time = scene_media_time(&mut self.clock, elapsed);
            let discontinuity = self
                .clock
                .as_mut()
                .is_some_and(|clock| std::mem::take(&mut clock.discontinuity));
            let update = if discontinuity {
                sounds.update_with_discontinuity(visual_time, true)
            } else {
                sounds.update(visual_time)
            };
            update.map_err(|error| RenderError::Input(error.to_string()))?;
        }
        let live_changed = self
            .live
            .as_mut()
            .is_some_and(|live| live.get().take_visible_change());
        let media_changed = self
            .media_thumbnails
            .as_mut()
            .map_or(Ok(false), |thumbnails| thumbnails.apply(&mut self.renderer))?;
        Ok(
            ((audio_changed || live_changed || media_changed) && !self.continuous)
                .then_some(crate::presentation::Content::Scene),
        )
    }
    pub(crate) fn has_live_image_updates(&mut self) -> bool {
        self.live
            .as_mut()
            .is_some_and(|live| live.get().has_image_updates())
    }

    /// Writes the live script state before producing a frame.
    pub(crate) fn commit_live(&mut self, gpu: &Gpu, external_bytes: u64) {
        if let Some(live) = &mut self.live {
            self.renderer.set_live_external_gpu_bytes(external_bytes);
            live.get().commit(&mut self.renderer, gpu);
        }
    }
    /// Receives this output's surface-local pointer for parallax, `g_PointerPosition` and scripts.
    pub(crate) fn surface_input(&mut self, event: wlr_platform::SurfaceInputEvent) {
        self.pointer.receive(event);
    }
    /// Clears surface-local pointer input and lets parallax ease back to center.
    pub(crate) fn clear_pointer(&mut self) {
        self.pointer.clear();
    }
    /// Maps the held pointer through the output placement and advances authored parallax.
    fn drive_pointer_and_camera(
        &mut self,
        time: Duration,
        output: Option<[u32; 2]>,
    ) -> Result<(), RenderError> {
        let Some((output, parallax_time)) = pointer_and_camera_update(output, self.parallax, time)
        else {
            return Ok(());
        };
        self.renderer
            .set_camera_sample(self.pointer.sample(), output)?;
        if let Some(time) = parallax_time {
            self.renderer.advance_camera(time)?;
        }
        Ok(())
    }
    /// Independent frame reference for the Shared host parity tests.
    #[cfg(all(test, feature = "bench"))]
    pub(crate) fn render(
        &mut self,
        gpu: &Gpu,
        output: &wgpu::Texture,
        elapsed: Duration,
        epoch: u64,
    ) -> Result<(), RenderError> {
        let time = self.media_time(elapsed);
        self.commit_live(gpu, 0);
        self.update_videos(gpu, time)?;
        let output_size = [output.width(), output.height()];
        self.drive_pointer_and_camera(time, Some(output_size))?;
        self.renderer.render(gpu, output, time, epoch)?;
        let publication = self
            .renderer
            .current_publication()
            .expect("render composes a successful production");
        let frame = self.pointer_frame(publication, output_size);
        let previous = self.pointer.present(frame);
        self.recycle_cursor_geometry(previous);
        wlr_platform::bench::count(wlr_platform::bench::Counter::Productions);
        wlr_platform::bench::count(wlr_platform::bench::Counter::Compositions);
        Ok(())
    }
    /// Produces one frame and returns a scoped handle for composing it into outputs.
    ///
    /// `camera` gives the size of the output whose pointer feeds `g_PointerPosition`
    /// and advances authored parallax before production. `None` skips both for a
    /// group of several outputs (decision `video/parallax-in-shared-passthrough`).
    /// `_epoch` is accepted for parity with the test reference frame.
    pub(crate) fn produce(
        &mut self,
        gpu: &Gpu,
        elapsed: Duration,
        _epoch: u64,
        camera: Option<[u32; 2]>,
    ) -> Result<Production, RenderError> {
        let time = self.media_time(elapsed);
        self.update_videos(gpu, time)?;
        self.drive_pointer_and_camera(time, camera)?;
        let publication = self.renderer.produce(gpu, time)?;
        if let Some(output_size) = camera {
            self.pending_pointer_frame = Some(self.pointer_frame(publication, output_size));
        } else {
            let previous = self.take_pending_cursor_geometry();
            self.recycle_cursor_geometry(previous);
        }
        wlr_platform::bench::count(wlr_platform::bench::Counter::Productions);
        Ok(Production {
            publication,
            statistics: self
                .renderer
                .production_statistics()
                .expect("the production just made current has statistics"),
        })
    }

    /// Writes each video texture's frame of active scene `time`; a decoder
    /// failure fails the production like any other source failure.
    fn update_videos(&mut self, gpu: &Gpu, time: Duration) -> Result<(), RenderError> {
        self.videos
            .update(&mut self.renderer, gpu, time)
            .map_err(|error| RenderError::Input(format!("{error:#}")))
    }

    fn pointer_frame(&mut self, publication: Publication, output_size: [u32; 2]) -> PointerFrame {
        let revision = self.renderer.hit_geometry_revision();
        let mut previous = self.take_pending_cursor_geometry();
        let cached = previous.take_if(|geometry| geometry.revision == revision);
        self.recycle_cursor_geometry(previous);
        let geometry = self.live.as_mut().and_then(|lease| {
            let live = lease.get();
            if !live.reads_pointer() {
                return None;
            }
            if let Some(geometry) = cached {
                return Some(geometry);
            }
            if let Some(geometry) = self
                .pointer
                .presented_geometry()
                .filter(|geometry| geometry.revision == revision)
            {
                return Some(Arc::clone(geometry));
            }
            if let Some(mut geometry) = self.spare_cursor_geometry.take()
                && let Some(target) = Arc::get_mut(&mut geometry)
            {
                live.refill_cursor_geometry(&self.renderer, target);
                return Some(geometry);
            }
            let mut geometry = CursorGeometry::default();
            live.refill_cursor_geometry(&self.renderer, &mut geometry);
            #[cfg(test)]
            {
                self.cursor_geometry_allocations += 1;
            }
            Some(Arc::new(geometry))
        });
        PointerFrame {
            publication,
            placement: self.pointer_placement(output_size),
            geometry,
        }
    }

    fn take_pending_cursor_geometry(&mut self) -> Option<Arc<CursorGeometry>> {
        self.pending_pointer_frame
            .take()
            .and_then(|frame| frame.geometry)
    }

    fn recycle_cursor_geometry(&mut self, geometry: Option<Arc<CursorGeometry>>) {
        // A queued edge can still need the exact projection of a displaced frame.
        if let Some(mut geometry) = geometry
            && Arc::get_mut(&mut geometry).is_some()
        {
            self.spare_cursor_geometry = Some(geometry);
        }
    }

    fn pointer_placement(&self, output_size: [u32; 2]) -> PointerPlacement {
        PointerPlacement {
            placement: self.renderer.placement(),
            scene_size: self.renderer.scene_size(),
            output_size,
            zoom: self.renderer.camera_zoom(),
        }
    }
    /// Composes the renderer's current production into `output` with the runtime
    /// camera. Variant B keeps the producer behind the source mutex, so a
    /// publication outlives the call that produced it. `pointer_output` is the
    /// size of `output` when it receives pointer input.
    pub(crate) fn compose_current(
        &mut self,
        gpu: &Gpu,
        output: &wgpu::Texture,
        publication: Publication,
        pointer_output: Option<[u32; 2]>,
    ) -> Result<(), RenderError> {
        let camera = self.renderer.camera_offset();
        self.renderer
            .compose_current(gpu, output, camera, publication)?;
        if let Some(output_size) = pointer_output {
            // Re-composition can change the fit while reusing the frame's hit geometry.
            let placement = self.pointer_placement(output_size);
            if let Some(frame) = self
                .pending_pointer_frame
                .as_mut()
                .filter(|frame| frame.publication == publication)
            {
                frame.placement = placement;
            } else if let Some(frame) = self
                .pointer
                .presented_frame()
                .filter(|frame| frame.publication == publication)
            {
                self.pending_pointer_frame = Some(PointerFrame {
                    publication,
                    placement,
                    geometry: frame.geometry.as_ref().map(Arc::clone),
                });
            }
        }
        Ok(())
    }
    /// The production [`Self::compose_current`] takes, if there is one.
    pub(crate) fn current_publication(&self) -> Option<Publication> {
        self.renderer.current_publication()
    }
    /// Work counts of the current production, `None` when none is current.
    pub(crate) fn production_statistics(&self) -> Option<ProductionStatistics> {
        self.renderer.production_statistics()
    }
    pub(crate) fn presented(&mut self, publication: Publication) {
        if let Some(frame) = self
            .pending_pointer_frame
            .take_if(|frame| frame.publication == publication)
        {
            let previous = self.pointer.present(frame);
            self.recycle_cursor_geometry(previous);
        }
        if let Some(scripts) = &mut self.scripts {
            scripts.presented();
        }
    }
    pub(crate) fn shutdown(&mut self) -> Result<(), RenderError> {
        if let Some(scripts) = self.scripts.as_ref() {
            scripts.request_stop();
        }
        // Return the live scripts to the factory for a later producer.
        self.live.take();
        let monitor_result = self
            .monitor
            .as_mut()
            .map_or(Ok(()), |monitor| monitor.stop());
        let sound_result = self.sounds.as_mut().map_or(Ok(()), |sounds| sounds.stop());
        let video_result = self.videos.stop();
        let script_result = self
            .scripts
            .as_deref_mut()
            .map_or(Ok(()), crate::scene_script_host::Session::stop_and_retire);
        let result = crate::web::finish(
            crate::web::finish(script_result, video_result),
            crate::web::finish(monitor_result, sound_result),
        );
        if let Some(sounds) = &mut self.sounds {
            sounds.finish_shutdown(result.is_err());
        }
        result.map_err(|error| RenderError::Initialization(format!("scene shutdown: {error:#}")))
    }
}

/// Pointer position and hit testing share the render placement
/// (decision `scene/script-cursor-events`).
#[cfg(test)]
pub(crate) fn script_pointer_inputs(
    surface: &ScenePointer,
    placement: Placement,
    scene_size: [u32; 2],
    output_size: Option<[u32; 2]>,
    zoom: wlr_content::CameraZoom,
) -> Inputs {
    let to_content = |uv| {
        output_size.and_then(|output| placement.surface_to_content_uv(uv, scene_size, output, zoom))
    };
    let pointer = surface.sample().and_then(to_content);
    Inputs {
        pointer,
        pointer_inside: pointer.is_some() && surface.is_inside(),
        cursor_down: surface.left_down(),
        pointer_edges: surface
            .edges()
            .map(|edge| edge.map_point(to_content))
            .collect(),
        ..Inputs::default()
    }
}

fn pointer_and_camera_update(
    output: Option<[u32; 2]>,
    parallax: bool,
    time: Duration,
) -> Option<([u32; 2], Option<Duration>)> {
    output.map(|size| (size, parallax.then_some(time)))
}

/// Normal deltas through two seconds of wall time include the supported
/// 1 FPS cadence. Longer gaps pause animation and update the source anchor.
const LONG_GAP: Duration = Duration::from_secs(2);

/// Stateful scenes restart locally on presenter creation and pause across long gaps.
#[derive(Debug)]
pub(crate) struct ActiveSceneClock {
    previous: Option<Duration>,
    pub(crate) active: Duration,
    pub(crate) discontinuity: bool,
    /// Rate of the media time it is given: [`LONG_GAP`] is wall time, so at
    /// 4× one wall second is four media seconds and a 1 FPS cadence must not
    /// read as a pause. Two bytes, kept in the padding of the struct.
    rate: wlr_control::protocol::PlaybackRate,
}

impl Default for ActiveSceneClock {
    fn default() -> Self {
        Self {
            previous: None,
            active: Duration::ZERO,
            discontinuity: false,
            rate: wlr_control::protocol::PlaybackRate::NORMAL,
        }
    }
}

impl ActiveSceneClock {
    /// Media time now runs at `rate`.
    pub(crate) fn set_playback_rate(&mut self, rate: wlr_control::protocol::PlaybackRate) {
        self.rate = rate;
    }

    pub(crate) fn sample(&mut self, elapsed: Duration) -> Duration {
        if let Some(previous) = self.previous {
            let Some(delta) = elapsed.checked_sub(previous) else {
                // Unexpected backwards live input starts a new presenter-local epoch.
                self.active = Duration::ZERO;
                self.discontinuity = true;
                self.previous = Some(elapsed);
                return self.active;
            };
            let advance = if delta > crate::playback_rate::at_least_wall(self.rate, LONG_GAP) {
                self.discontinuity = true;
                Duration::ZERO
            } else {
                delta
            };
            self.active = self.active.saturating_add(advance);
        }
        self.previous = Some(elapsed);
        self.active
    }
}

pub(crate) fn scene_media_time(
    clock: &mut Option<ActiveSceneClock>,
    elapsed: Duration,
) -> Duration {
    clock
        .as_mut()
        .map_or(elapsed, |clock| clock.sample(elapsed))
}

/// Media time of the last sample without sampling: the local active clock
/// holds still between productions; a hosted clock is `elapsed` itself.
fn scene_media_time_now(clock: Option<&ActiveSceneClock>, elapsed: Duration) -> Duration {
    clock.map_or(elapsed, |clock| clock.active)
}

pub(crate) fn live_scene_clock(
    pooled: bool,
    animated_images: bool,
    hosted_audio: bool,
) -> Option<ActiveSceneClock> {
    ((pooled || animated_images) && !hosted_audio).then(ActiveSceneClock::default)
}

// Prepared static chains and native AudioPulse can reuse the last frame until
// their inputs change (decision `perf/static-authored-chains-not-continuous`).
// Live scripts request a frame when they queue a visible change
// (decision `perf/live-script-change-driven-frames`).
fn proven_static_scene(scene: &wlr_content::Scene, renderer: &SceneRenderer) -> bool {
    use wlr_content::{AuthoredPass, ImageEffect, ImageSource};

    let images = &scene.images[..renderer.discarded_images().start];
    // Elided composition groups can retain their image index without prepared passes.
    let has_animated_uniforms = |pass: &AuthoredPass| {
        pass.uniforms
            .iter()
            .any(|uniform| !uniform.animated.is_empty())
    };

    scene.particles.is_empty()
        && scene
            .property_animations
            .iter()
            .take_while(|binding| binding.image < images.len())
            .all(|binding| binding.animations.properties.is_empty())
        && scene.sounds.is_empty()
        && scene.property_modules.is_empty()
        && scene.parallax.is_none()
        && scene.bloom.is_none()
        && scene
            .shake
            .is_none_or(|shake| shake.amplitude == 0.0 || shake.speed == 0.0)
        && images.iter().enumerate().all(|(index, image)| {
            if image
                .puppet
                .as_ref()
                .is_some_and(|puppet| puppet.is_animated())
                || image.effects.iter().any(|effect| {
                    matches!(effect, ImageEffect::AuthoredPass(pass) if has_animated_uniforms(pass))
                })
            {
                return false;
            }
            match &image.source {
                ImageSource::Texture(_) | ImageSource::TextureWithInfo { .. } => {
                    image
                        .effects
                        .iter()
                        .all(|effect| matches!(effect, ImageEffect::AudioPulse(_)))
                        || renderer.static_image_chain(index)
                }
                ImageSource::AuthoredBase(pass) => {
                    !has_animated_uniforms(pass) && renderer.static_image_chain(index)
                }
                ImageSource::Raw(source) => {
                    source.frame_count() == 1 && renderer.static_image_chain(index)
                }
                // Host playback replaces the frames.
                ImageSource::Video(_) => false,
            }
        })
}

fn scene_service_interval(
    background: Option<Duration>,
    cap: Duration,
    frame_service: bool,
    has_live_scripts: bool,
) -> Duration {
    let ordinary = if has_live_scripts {
        cap
    } else {
        Duration::from_millis(100)
    };
    let service = background.map_or(ordinary, |interval| ordinary.min(interval));
    if frame_service {
        service.min(cap)
    } else {
        service
    }
}

// Общий источник в режиме Shared требует Send:
// `SceneProducer` лежит в `Mutex` общего источника и вызывается из потока
// каждого выхода, а `Gpu` разделяется между этими потоками через `Arc`.
// `Start` берёт первый выход группы, принявший поверхность, — в своём потоке.
const _: () = {
    const fn assert_send<T: Send>() {}
    const fn assert_sync<T: Sync>() {}
    assert_send::<SceneProducer>();
    assert_send::<Gpu>();
    assert_sync::<Gpu>();
    assert_send::<Start<'static>>();
};

/// One production of the scene: its publication and the renderer's counters.
/// The production itself stays owned by the renderer, so the publication can
/// be composed later from any output thread holding the producer.
pub(crate) struct Production {
    publication: Publication,
    statistics: ProductionStatistics,
}

impl Production {
    pub(crate) fn publication(&self) -> Publication {
        self.publication
    }

    pub(crate) fn statistics(&self) -> ProductionStatistics {
        self.statistics
    }
}

#[cfg(test)]
#[path = "../tests/scene_producer/live_static.rs"]
pub(crate) mod live_static_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_changed_thumbnail_ids_queue_a_renderer_update() {
        let mut thumbnails = SceneMediaThumbnails::default();
        let image = |id| {
            Arc::new(ThumbnailImage {
                id,
                width: 1,
                height: 1,
                rgba: vec![255; 4],
                png: Vec::new(),
            })
        };
        let mut update = Received::new(
            crate::media::Update {
                revision: 1,
                snapshot: crate::media::Snapshot::default(),
                thumbnail: None,
                previous_thumbnail_id: None,
            },
            Instant::now(),
        );
        thumbnails.receive(&update);
        assert!(thumbnails.pending.is_none());

        update.thumbnail = Some(image(1));
        thumbnails.receive(&update);
        assert_eq!(thumbnails.ids, [Some(1), None]);
        assert!(thumbnails.pending.take().is_some());

        update.update.revision += 1;
        update.thumbnail = Some(image(1));
        thumbnails.receive(&update);
        assert!(thumbnails.pending.is_none());

        update.previous_thumbnail = Some(image(2));
        thumbnails.receive(&update);
        assert_eq!(thumbnails.ids, [Some(1), Some(2)]);
        update.thumbnail = None;
        thumbnails.receive(&update);
        let [current, previous] = thumbnails.pending.take().unwrap();
        assert!(current.is_none());
        assert_eq!(previous.unwrap().id, 2);
    }

    #[test]
    fn output_drives_pointer_with_or_without_parallax() {
        let output = [1920, 1080];
        let time = Duration::from_secs(1);
        assert_eq!(
            pointer_and_camera_update(Some(output), false, time),
            Some((output, None))
        );
        assert_eq!(
            pointer_and_camera_update(Some(output), true, time),
            Some((output, Some(time)))
        );
        assert_eq!(pointer_and_camera_update(None, false, time), None);
        assert_eq!(pointer_and_camera_update(None, true, time), None);
    }
}
