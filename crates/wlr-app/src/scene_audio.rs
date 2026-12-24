//! Authored scene MONITOR input; independent from authored sound playback.
use anyhow::{Result, ensure};
use std::{
    task::Waker,
    time::{Duration, Instant},
};
use wlr_audio::{MonitorCapture, RecentLoudness, SpectrumSnapshot, SpectrumState};
use wlr_content::AudioSpectrum;

pub fn has_consumer(scene: &wlr_content::Scene) -> bool {
    scene.reads_audio_spectrum()
}

pub struct SceneMonitor {
    capture: MonitorCapture,
    projection: Projection,
    trace: Option<MonitorTrace>,
    /// State of the last sampled snapshot.
    state: SpectrumState,
    health: crate::audio::MonitorHealth,
}
impl SceneMonitor {
    pub fn new(source: &str) -> Result<Self> {
        Ok(Self {
            capture: MonitorCapture::new(crate::audio::monitor_target(source))?,
            projection: Projection::default(),
            state: SpectrumState::Unavailable,
            health: crate::audio::MonitorHealth::default(),
            trace: MonitorTrace::configured(
                source,
                source == crate::audio::DEFAULT_MONITOR
                    && std::env::var_os("WLR_SCENE_AUDIO_TRACE").is_some_and(|value| value == "1"),
            ),
        })
    }
    pub fn sample(&mut self, now: Instant) -> AudioSpectrum {
        let snapshot = self.capture.snapshot(now);
        self.state = snapshot.state;
        let bands = self.projection.sample(snapshot, now);
        if let Some(trace) = &mut self.trace
            && trace.admit(now)
        {
            let reason = self.capture.failure_reason();
            eprintln!("{}", trace.line(now, &snapshot, &bands, reason.as_deref()));
        }
        bands
    }
    /// Analysis state for the manager status, as of the last [`Self::sample`],
    /// under the shared [`crate::audio::MonitorHealth`] policy; a new
    /// capture failure is logged once.
    pub fn report(&mut self) -> Option<crate::audio::AnalysisReport> {
        let reading = self.health.observe(self.state, self.capture.failure());
        if let Some(failure) = reading.new_failure {
            eprintln!(
                "output MONITOR unavailable; scene spectrum is zero: {}",
                failure.reason
            );
        }
        reading.report
    }
    /// Releases the capture while paused; resuming starts a new generation.
    pub fn set_paused(&self, paused: bool) {
        self.capture.set_paused(paused);
    }
    pub fn stop(&mut self) -> Result<()> {
        Ok(self.capture.stop()?)
    }
}
// Opt-in metadata witness; it never controls capture, projection or presentation.
#[derive(Default)]
struct MonitorTrace {
    last: Option<Instant>,
    records: u32,
}
impl MonitorTrace {
    const INTERVAL: Duration = Duration::from_secs(1);
    const MAX_RECORDS: u32 = 60;
    const MAX_REASON_BYTES: usize = 160;

    fn configured(source: &str, enabled: bool) -> Option<Self> {
        (source == crate::audio::DEFAULT_MONITOR && enabled).then(Self::default)
    }

    fn admit(&mut self, now: Instant) -> bool {
        if self.records >= Self::MAX_RECORDS
            || self.last.is_some_and(|last| {
                now.checked_duration_since(last)
                    .is_none_or(|elapsed| elapsed < Self::INTERVAL)
            })
        {
            return false;
        }
        self.last = Some(now);
        self.records += 1;
        true
    }

    fn line(
        &self,
        now: Instant,
        snapshot: &SpectrumSnapshot,
        bands: &AudioSpectrum,
        reason: Option<&str>,
    ) -> String {
        let age_ns = snapshot
            .captured_at
            .map(|at| wlr_audio::observation_age(now, at).as_nanos());
        let raw_max = [
            snapshot.left.iter().copied().fold(0., f32::max),
            snapshot.right.iter().copied().fold(0., f32::max),
        ];
        let reason: String = reason
            .unwrap_or("none")
            .chars()
            .take(Self::MAX_REASON_BYTES)
            .map(|value| {
                if value.is_ascii_graphic() || value == ' ' {
                    value
                } else {
                    '?'
                }
            })
            .collect();
        format!(
            "scene-audio-monitor record={} state={:?} generation={} sequence={} age_ns={age_ns:?} rms={:?} peak={:?} raw_max={raw_max:?} accepted16_left={:?} accepted16_right={:?} failure_reason={reason:?}",
            self.records,
            snapshot.state,
            snapshot.generation,
            snapshot.sequence,
            snapshot.rms,
            snapshot.peak,
            bands.bands16[0],
            bands.bands16[1],
        )
    }
}

#[derive(Default)]
struct Projection {
    generation: Option<u64>,
    sequence: u64,
    captured_at: Option<Instant>,
    loudness: RecentLoudness,
    last: Option<Instant>,
    target: AudioSpectrum,
    bands: AudioSpectrum,
}
impl Projection {
    const FRESH_FOR: Duration = Duration::from_millis(250);
    /// Units per second a level falls at. It rises at once: a window lasts 43 ms, and
    /// a beat that had to climb would be over before it reached the bounds of an effect.
    const FALL: f64 = 18.;

    fn reset_signal(&mut self, now: Instant) {
        self.captured_at = None;
        self.last = Some(now);
        self.target = AudioSpectrum::SILENT;
        self.bands = AudioSpectrum::SILENT;
    }
    /// A window published after the caller sampled `now` is fresh (age zero).
    fn fresh(at: Option<Instant>, now: Instant) -> bool {
        at.is_some_and(|at| wlr_audio::observation_age(now, at) <= Self::FRESH_FOR)
    }
    fn advance(&mut self, now: Instant) {
        if !Self::fresh(self.captured_at, now) {
            self.reset_signal(now);
            return;
        }
        if let Some(last) = self.last {
            let Some(elapsed) = now.checked_duration_since(last) else {
                return;
            };
            let step = (Self::FALL * elapsed.as_secs_f64()) as f32;
            for value in self.bands.values_mut() {
                *value -= step;
            }
            self.rise();
        }
        self.last = Some(now);
    }
    /// No level stays below its target.
    fn rise(&mut self) {
        for (value, target) in self.bands.values_mut().zip(self.target.values()) {
            *value = value.max(target);
        }
    }
    #[cfg(test)]
    fn sample64(&mut self, snapshot: SpectrumSnapshot, now: Instant) -> ([f32; 64], [f32; 64]) {
        let bands = self.sample(snapshot, now);
        (bands.bands64[0], bands.bands64[1])
    }
    fn sample(&mut self, snapshot: SpectrumSnapshot, now: Instant) -> AudioSpectrum {
        let backwards = self.last.is_some_and(|last| now < last);
        if self
            .generation
            .is_some_and(|generation| snapshot.generation < generation)
        {
            self.advance(now);
            return self.bands;
        }
        if self.generation != Some(snapshot.generation) {
            self.generation = Some(snapshot.generation);
            self.sequence = 0;
            self.reset_signal(now);
        }
        if snapshot.state != SpectrumState::Fresh
            || !Self::fresh(snapshot.captured_at, now)
            || !snapshot
                .left
                .iter()
                .chain(&snapshot.right)
                .all(|level| level.is_finite() && *level >= 0.)
        {
            self.reset_signal(now);
            return self.bands;
        }
        // Lifecycle/freshness resets take precedence even on a backwards observation.
        // Otherwise backwards time never consumes a sequence or moves the service clock.
        if backwards {
            return self.bands;
        }
        // Advance the previous destination before accepting this window's new target.
        self.advance(now);
        if snapshot.sequence > self.sequence
            && self
                .captured_at
                .is_none_or(|at| snapshot.captured_at >= Some(at))
        {
            self.sequence = snapshot.sequence;
            self.captured_at = snapshot.captured_at;
            let levels = self.loudness.levels(&snapshot);
            self.target = AudioSpectrum {
                bands16: levels.bands16,
                bands32: levels.bands32,
                bands64: levels.bands64,
            };
            self.rise();
        }
        self.bands
    }
}
// This witness is opt-in evidence, not a playback clock or control input.
#[derive(Default)]
struct ContinuityTrace {
    last: Option<Instant>,
    state: Option<(u64, wlr_audio::PlaybackState, bool, usize)>,
    records: u32,
}
impl ContinuityTrace {
    const INTERVAL: Duration = Duration::from_millis(50);
    const MAX_RECORDS: u32 = 10_000;

    fn admit(&mut self, now: Instant, snapshot: &wlr_video::SceneSoundSnapshot) -> bool {
        let state = (
            snapshot.playback.generation,
            snapshot.playback.state,
            snapshot.recovering,
            snapshot.active_streams,
        );
        let changed = self.state != Some(state);
        let due = self
            .last
            .is_none_or(|last| now.saturating_duration_since(last) >= Self::INTERVAL);
        if self.records >= Self::MAX_RECORDS || (!changed && !due) {
            return false;
        }
        self.records += 1;
        self.last = Some(now);
        self.state = Some(state);
        true
    }
    fn line(
        &self,
        before: Instant,
        after: Instant,
        snapshot: &wlr_video::SceneSoundSnapshot,
    ) -> String {
        let native = &snapshot.playback;
        format!(
            "audio-continuity record={} observation_before={before:?} observation_after={after:?} media_position_ns={} native_played_ns={:?} native_timing_at={:?} latency_ns={:?} generation={} state={:?} recovering={} active_streams={} queued_frames={} underruns={}",
            self.records,
            snapshot.media_position.as_nanos(),
            native.played.map(|v| v.as_nanos()),
            native.timing_at,
            native.latency.map(|v| v.as_nanos()),
            native.generation,
            native.state,
            snapshot.recovering,
            snapshot.active_streams,
            native.queued_frames,
            native.underruns,
        )
    }
}

/// CPU preparation is isolated from the dispatch loop; native activation follows
/// the lease and seeks to the existing visual time before the first mixer tick.
pub struct SceneSounds {
    desktop_paused: bool,
    continuity_trace: Option<ContinuityTrace>,
    prepare: Option<crate::preparation::Preparation<Result<wlr_video::PreparedSceneSound>>>,
    prepared: Option<wlr_video::PreparedSceneSound>,
    cancel: wlr_video::PrepareCancel,
    session: Option<wlr_video::SceneSoundSession>,
    group: crate::audio::GroupClient,
    options: wlr_audio::PlaybackOptions,
    prepare_cleanup: Option<std::sync::Arc<str>>,
}
impl SceneSounds {
    pub fn new(
        scene: &wlr_content::Scene,
        options: wlr_audio::PlaybackOptions,
        group: crate::audio::GroupClient,
        cancel: wlr_video::PrepareCancel,
    ) -> Result<Option<Self>> {
        let mut sources = Vec::new();
        for (index, sound) in scene.sounds.iter().enumerate() {
            cancel.check(wlr_video::PrepareStage::Snapshot)?;
            if sound.start_silent {
                continue;
            }
            let random = random_track(index, sound);
            for asset in &sound.assets {
                cancel.check(wlr_video::PrepareStage::Snapshot)?;
                ensure!(
                    sources.len() < 8,
                    "scene audio selection exceeds eight sources"
                );
                sources.push(SnapshotSource {
                    // The renderer retains the borrowed Scene. This explicit FD
                    // capability moves its exact range into the CPU worker.
                    source: asset.source.try_duplicate()?,
                    looping: sound.playback_mode == wlr_content::SoundPlaybackMode::Loop,
                    volume: sound.volume,
                    random,
                });
            }
        }
        if sources.is_empty() {
            return Ok(None);
        }
        // The worker shares only explicit cancellation/deadline ownership.
        let worker_cancel = cancel.clone();
        let prepare = crate::preparation::Preparation::spawn("scene-sound-prepare", move || {
            let inputs = snapshot_inputs(sources, &worker_cancel)?;
            match wlr_video::SceneSoundSession::prepare_owned_snapshot_cancellable(
                inputs,
                &worker_cancel,
            ) {
                Ok(prepared) => Ok(prepared),
                Err(failure) => Err(retire_preparation_failure(failure)),
            }
        })?;
        Ok(Some(Self {
            desktop_paused: false,
            continuity_trace: std::env::var_os("WLR_AUDIO_CONTINUITY_TRACE")
                .filter(|value| value != "0")
                .map(|_| ContinuityTrace::default()),
            prepare: Some(prepare),
            prepared: None,
            cancel,
            session: None,
            group,
            options,
            prepare_cleanup: None,
        }))
    }
    /// CPU decoders are available while the manager still holds native activation.
    /// Preparing or sticky cleanup uncertainty cannot retire the previous source.
    pub fn prepared_for_activation(&self) -> bool {
        self.prepare_cleanup.is_none() && (self.prepared.is_some() || self.session.is_some())
    }
    /// `waker` is woken when the preparation ends: a paused owner then
    /// services the sounds once to take the result.
    pub(crate) fn set_preparation_waker(&self, waker: &Waker) {
        if let Some(prepare) = &self.prepare {
            prepare.set_waker(waker);
        }
    }
    pub(crate) fn set_desktop_paused(&mut self, paused: bool) -> Result<()> {
        if self.desktop_paused == paused {
            return Ok(());
        }
        if let Some(session) = &mut self.session {
            if paused {
                session.pause();
            } else {
                session.start();
            }
        }
        self.desktop_paused = paused;
        Ok(())
    }
    pub fn update(&mut self, visual_time: Duration) -> Result<()> {
        self.update_with_discontinuity(visual_time, false)
    }
    pub fn update_with_discontinuity(
        &mut self,
        visual_time: Duration,
        discontinuity: bool,
    ) -> Result<()> {
        let already_active = self.session.is_some();
        if let Some(fault) = &self.prepare_cleanup {
            return Err(wlr_video::SceneSoundError::Cleanup(std::sync::Arc::clone(fault)).into());
        }
        if self
            .prepare
            .as_ref()
            .is_some_and(crate::preparation::Preparation::ended)
        {
            let result = self
                .prepare
                .take()
                .expect("finished worker")
                .join()
                .map_err(|_| anyhow::anyhow!("scene sound preparation panicked"))?;
            match result {
                Ok(prepared) => self.prepared = Some(prepared),
                Err(error) => {
                    if let Some(wlr_video::SceneSoundError::Cleanup(fault)) =
                        error.downcast_ref::<wlr_video::SceneSoundError>()
                    {
                        self.prepare_cleanup = Some(std::sync::Arc::clone(fault));
                    }
                    return Err(error);
                }
            }
        }
        if self.desktop_paused {
            return Ok(());
        }
        if self.prepared.is_some()
            && let Some(token) = self.group.poll(Instant::now())?
        {
            let session = self
                .prepared
                .as_mut()
                .expect("prepared scene sound")
                .activate(self.options.clone(), Some(token.to_owned()))?;
            self.session = Some(session);
            self.prepared = None;
        }
        if let Some(session) = &mut self.session {
            apply_scene_sound_position(already_active, visual_time, discontinuity, |position| {
                session.seek_to_media(position)
            })?;
            session.tick()?;
            if let Some(trace) = &mut self.continuity_trace {
                let before = Instant::now();
                let snapshot = session.snapshot();
                let after = Instant::now();
                if trace.admit(after, &snapshot) {
                    eprintln!("{}", trace.line(before, after, &snapshot));
                }
            }
        }
        Ok(())
    }
    pub fn finish_shutdown(&mut self, cleanup_failed: bool) {
        self.group.finish(cleanup_failed);
    }
    pub fn stop(&mut self) -> Result<()> {
        self.cancel.cancel();
        let session = self
            .session
            .as_mut()
            .map_or(Ok(()), |session| Ok(session.stop()?));
        let worker = self.prepare.take().map_or(Ok(()), |worker| {
            self.prepared = worker.retire()?;
            Ok(())
        });
        let prepared = self
            .prepared
            .as_mut()
            .map_or(Ok(()), |prepared| Ok(prepared.stop()?));
        if prepared.is_ok() {
            self.prepared = None;
        }
        let result = crate::web::finish(crate::web::finish(session, worker), prepared);
        if let Err(error) = &result
            && let Some(wlr_video::SceneSoundError::Cleanup(fault)) =
                error.downcast_ref::<wlr_video::SceneSoundError>()
        {
            self.prepare_cleanup
                .get_or_insert_with(|| std::sync::Arc::clone(fault));
        }
        if let Some(fault) = &self.prepare_cleanup {
            crate::web::finish(
                Err(wlr_video::SceneSoundError::Cleanup(std::sync::Arc::clone(fault)).into()),
                result,
            )
        } else {
            result
        }
    }
}

impl Drop for SceneSounds {
    fn drop(&mut self) {
        // Emergency ownership fallback. Normal shutdown calls stop and retains
        // its result; dropping an in-flight preparation must never detach it.
        let _ = self.stop();
    }
}

pub(crate) struct SnapshotSource {
    pub source: wlr_content::OwnedMediaRange,
    pub looping: bool,
    pub volume: f32,
    pub random: Option<wlr_video::RandomTrack>,
}

/// Random playlist of one authored sound object.
///
/// The seed depends only on authored content (object ordinal and track names),
/// so every process of an audio group derives the same schedule and a hand-over
/// continues it at the same media position. The order therefore repeats across
/// launches; that is the price of a seekable, group-consistent schedule.
pub(crate) fn random_track(
    index: usize,
    sound: &wlr_content::SceneSound,
) -> Option<wlr_video::RandomTrack> {
    if sound.playback_mode != wlr_content::SoundPlaybackMode::Random {
        return None;
    }
    // FNV-1a: stable across builds and platforms, unlike std's hasher.
    let mut seed = 0xcbf2_9ce4_8422_2325_u64;
    let mut mix = |bytes: &[u8]| {
        for byte in bytes {
            seed = (seed ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    mix(&(index as u64).to_le_bytes());
    for asset in &sound.assets {
        mix(asset.name.as_bytes());
        mix(&[0]);
    }
    Some(wlr_video::RandomTrack {
        playlist: u32::try_from(index).unwrap_or(u32::MAX),
        delay: [sound.min_time, sound.max_time],
        seed,
    })
}

/// Runs only on an owned preparation worker, with the same cancellation/deadline
/// token used by subsequent Video preparation. No encoded Vec or memfd mirror.
pub(crate) fn snapshot_inputs(
    sources: Vec<SnapshotSource>,
    control: &wlr_video::PrepareCancel,
) -> Result<Vec<wlr_video::SceneSoundInput>> {
    control.check(wlr_video::PrepareStage::Snapshot)?;
    for source in &sources {
        ensure!(
            source.volume.is_finite() && (0. ..=4.).contains(&source.volume),
            "invalid scene audio source gain"
        );
    }
    let lengths: Vec<_> = sources.iter().map(|source| source.source.len()).collect();
    let mut batch = crate::media_snapshot::MediaSnapshotBatch::open(&lengths, control)?;
    let mut inputs = Vec::with_capacity(sources.len());
    for source in sources {
        inputs.push(wlr_video::SceneSoundInput {
            input: batch.snapshot(&source.source, control)?,
            looping: source.looping,
            volume: source.volume,
            random: source.random,
        });
    }
    control.check(wlr_video::PrepareStage::Snapshot)?;
    Ok(inputs)
}

fn retire_preparation_failure(mut failure: wlr_video::SceneSoundPrepareFailure) -> anyhow::Error {
    let cancelled_index = match failure.error() {
        wlr_video::SceneSoundError::Source {
            index,
            error: wlr_video::VideoError::Cancelled,
        } => Some(*index),
        _ => None,
    };
    let operational = failure.error().to_string();
    let mut cleanup = match failure.error() {
        wlr_video::SceneSoundError::Cleanup(fault) => Some(std::sync::Arc::clone(fault)),
        _ => None,
    };
    // Keep every partial decoder/probe and the failure guard on this worker.
    // A spent deadline never turns an unfinished handle into a cleanup receipt.
    loop {
        if let Err(error) = failure.poll_stop() {
            cleanup.get_or_insert_with(|| {
                std::sync::Arc::from(format!("{}; {error}", failure.error()))
            });
        }
        if !failure.retirement_pending() {
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    match cleanup {
        Some(fault) => wlr_video::SceneSoundError::Cleanup(fault).into(),
        None => match cancelled_index {
            Some(index) => wlr_video::SceneSoundError::Source {
                index,
                error: wlr_video::VideoError::Cancelled,
            }
            .into(),
            None => anyhow::anyhow!(operational),
        },
    }
}

/// Prepared decoders already retain their initial PCM at origin zero. Seeking
/// immediately after activation would retire the fresh native owner and discard
/// that PCM. Actual repositioning, including a live rewind to zero, still seeks.
fn apply_scene_sound_position<E>(
    already_active: bool,
    visual_time: Duration,
    discontinuity: bool,
    seek: impl FnOnce(Duration) -> std::result::Result<(), E>,
) -> std::result::Result<(), E> {
    if (already_active && discontinuity) || (!already_active && !visual_time.is_zero()) {
        seek(visual_time)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monitor_trace_is_off_unless_explicitly_enabled_for_default_monitor() {
        assert!(MonitorTrace::configured("default-monitor", false).is_none());
        assert!(MonitorTrace::configured("test.monitor", true).is_none());
        assert!(MonitorTrace::configured("microphone", true).is_none());
        assert!(MonitorTrace::configured("default-monitor", true).is_some());
    }

    #[test]
    fn monitor_trace_caps_rate_records_and_rejects_backwards_time() {
        let now = Instant::now();
        let mut trace = MonitorTrace::default();
        assert!(trace.admit(now));
        assert!(!trace.admit(now));
        assert!(!trace.admit(now + Duration::from_millis(999)));
        assert!(!trace.admit(now - Duration::from_nanos(1)));
        for second in 1..60 {
            assert!(trace.admit(now + Duration::from_secs(second)));
        }
        assert!(!trace.admit(now + Duration::from_secs(60)));
        assert!(!trace.admit(now + Duration::from_secs(600)));
        assert_eq!(trace.records, 60);
    }

    #[test]
    fn monitor_trace_bounds_reason_and_preserves_projection_metadata() {
        let now = Instant::now();
        let mut snapshot = SpectrumSnapshot::zero(SpectrumState::Fresh, 7);
        snapshot.sequence = 19;
        snapshot.captured_at = Some(now - Duration::from_millis(10));
        snapshot.left[1] = 0.28;
        snapshot.right[15] = 0.28;
        snapshot.rms = [0.25, 0.5];
        snapshot.peak = [0.75, 1.];
        let mut projection = Projection::default();
        projection.sample64(snapshot, now - Duration::from_millis(10));
        let bands = projection.sample64(snapshot, now + Duration::from_millis(50));
        let mut trace = MonitorTrace::default();
        assert!(trace.admit(now));
        let reason = "\n\u{1b}é".repeat(1000);
        let line = trace.line(now, &snapshot, &projection.bands, Some(&reason));
        assert!(line.contains("generation=7 sequence=19 age_ns=Some(10000000)"));
        assert!(line.contains("rms=[0.25, 0.5] peak=[0.75, 1.0] raw_max=[0.28, 0.28]"));
        assert!(line.ends_with(&format!("failure_reason={:?}", "?".repeat(160))));
        assert!(!line.contains('\n'));
        assert!(line.len() < 2048);
        // As loud as the loudness at rest.
        assert_eq!(bands.0[1], 1.);
        assert_eq!(bands.1[15], 1.);
        assert_eq!(snapshot.sequence, 19);
        assert_eq!(snapshot.captured_at, Some(now - Duration::from_millis(10)));
        assert_eq!(projection.captured_at, snapshot.captured_at);
    }

    fn fresh_window(sequence: u64, captured_at: Instant, level: f32) -> SpectrumSnapshot {
        let mut snapshot = SpectrumSnapshot::zero(SpectrumState::Fresh, 7);
        snapshot.sequence = sequence;
        snapshot.captured_at = Some(captured_at);
        snapshot.left[1] = level;
        snapshot
    }

    #[test]
    fn window_captured_after_reader_clock_is_fresh_and_keeps_smoothing() {
        // `scene_producer` reads `Instant::now()` before the capture thread may
        // publish a newer window, so `captured_at = now + 1ms` is real and fresh.
        let start = Instant::now();
        let mut projection = Projection::default();
        let old = fresh_window(1, start - Duration::from_millis(10), 0.28);
        projection.sample64(old, start);
        assert_eq!(
            projection
                .sample64(old, start + Duration::from_millis(50))
                .0[1],
            1.,
            "settled on the first window"
        );

        let now = start + Duration::from_millis(66);
        let newer = fresh_window(2, now + Duration::from_millis(1), 0.07);
        let (left, _) = projection.sample64(newer, now);
        assert_eq!(
            left[1], 1.,
            "a window from the future must not zero the bands"
        );
        let target = projection.target.bands64[0][1];
        assert!(
            (target - 0.261).abs() < 0.01,
            "and becomes the target: {target}"
        );
        assert_eq!(projection.captured_at, newer.captured_at);

        // Smoothing continues from 1 toward the target instead of restarting from zero.
        let later = now + Duration::from_millis(16);
        let (left, _) = projection.sample64(newer, later);
        let step = (Projection::FALL * 0.016) as f32;
        assert!(
            (left[1] - (1. - step)).abs() < 1e-6,
            "smoothing restarted: {} instead of {}",
            left[1],
            1. - step
        );
    }

    #[test]
    fn monitor_trace_reports_future_window_as_age_zero() {
        let now = Instant::now();
        let snapshot = fresh_window(3, now + Duration::from_millis(1), 0.5);
        let line = MonitorTrace::default().line(now, &snapshot, &AudioSpectrum::SILENT, None);
        assert!(line.contains("age_ns=Some(0)"), "{line}");
    }

    #[test]
    fn initial_zero_preserves_prepared_audio_but_reposition_and_live_rewind_still_seek() {
        let nonzero = Duration::from_nanos(123_456_789);
        for (already_active, position, discontinuity, expected) in [
            (false, Duration::ZERO, false, None),
            (false, nonzero, false, Some(nonzero)),
            (true, Duration::ZERO, true, Some(Duration::ZERO)),
            (true, Duration::ZERO, false, None),
        ] {
            let mut seek_calls = Vec::new();
            apply_scene_sound_position(already_active, position, discontinuity, |at| {
                seek_calls.push(at);
                Ok::<_, ()>(())
            })
            .unwrap();
            assert_eq!(seek_calls, expected.into_iter().collect::<Vec<_>>());
        }
        let result = apply_scene_sound_position(true, Duration::ZERO, true, |_| Err("seek failed"));
        assert_eq!(
            result,
            Err("seek failed"),
            "real reposition failure must propagate"
        );
    }
    fn continuity_snapshot() -> wlr_video::SceneSoundSnapshot {
        wlr_video::SceneSoundSnapshot {
            playback: wlr_audio::PlaybackSnapshot::default(),
            recovering: false,
            active_streams: 1,
            media_position: Duration::from_millis(123),
        }
    }
    #[test]
    fn continuity_witness_bounds_regular_rate_and_total_including_state_changes() {
        let now = Instant::now();
        let mut trace = ContinuityTrace::default();
        let mut snapshot = continuity_snapshot();
        assert!(trace.admit(now, &snapshot));
        assert!(!trace.admit(now + Duration::from_millis(49), &snapshot));
        assert!(trace.admit(now + Duration::from_millis(50), &snapshot));
        snapshot.playback.generation += 1;
        assert!(trace.admit(now + Duration::from_millis(51), &snapshot));
        snapshot.recovering = true;
        assert!(trace.admit(now + Duration::from_millis(52), &snapshot));
        for generation in 2..=ContinuityTrace::MAX_RECORDS + 2 {
            snapshot.playback.generation = u64::from(generation);
            trace.admit(now + Duration::from_secs(1), &snapshot);
        }
        assert_eq!(trace.records, ContinuityTrace::MAX_RECORDS);
        snapshot.playback.state = wlr_audio::PlaybackState::Failed;
        assert!(!trace.admit(now + Duration::from_secs(300), &snapshot));
    }
    #[test]
    fn continuity_witness_formats_clock_bracket_and_unavailable_native_fields() {
        let now = Instant::now();
        let mut trace = ContinuityTrace::default();
        let snapshot = continuity_snapshot();
        assert!(trace.admit(now, &snapshot));
        let line = trace.line(now, now + Duration::from_micros(1), &snapshot);
        assert!(line.contains("observation_before=Instant {"));
        assert!(line.contains("observation_after=Instant {"));
        assert!(line.contains("media_position_ns=123000000"));
        assert!(line.contains("native_played_ns=None native_timing_at=None latency_ns=None"));
        assert!(line.contains("queued_frames=0 underruns=0"));
        assert!(!line.contains('\n'));
    }

    #[test]
    fn scene_projection_preserves_channels_and_timestamp_without_old_generation_revival() {
        let now = Instant::now();
        let mut value = SpectrumSnapshot::zero(SpectrumState::Fresh, 3);
        value.sequence = 1;
        value.captured_at = Some(now);
        value.left[1] = 0.28;
        value.right[15] = 0.28;
        let mut projection = Projection::default();
        let bands = projection.sample64(value, now);
        assert_eq!(bands.0[1], 1.);
        assert_eq!(bands.1[15], 1.);
        assert_eq!(bands.1[1], 0.);
        assert_eq!(
            projection.sample64(value, now + Duration::from_millis(251)),
            ([0.; 64], [0.; 64])
        );
        let unavailable = SpectrumSnapshot::zero(SpectrumState::Unavailable, 4);
        assert_eq!(
            projection.sample64(unavailable, now + Duration::from_millis(252)),
            ([0.; 64], [0.; 64])
        );
        assert_eq!(
            projection.sample64(value, now + Duration::from_millis(253)),
            ([0.; 64], [0.; 64])
        );
    }

    #[test]
    fn all_resolutions_share_admission_smoothing_and_reset() {
        let now = Instant::now();
        let mut value = SpectrumSnapshot::zero(SpectrumState::Fresh, 1);
        value.sequence = 1;
        value.captured_at = Some(now);
        value.left[60..].fill(0.28);
        value.right[1] = 0.28;
        let mut projection = Projection::default();
        // A beat is there in the frame that hears it.
        let beat = projection.sample(value, now);
        assert_eq!(beat.bands16[0][15], 1.);
        assert_eq!(beat.bands32[1][0], 1.);
        assert_eq!(beat.bands64[0][63], 1.);
        assert_eq!(beat.bands64[0][1], 0.);
        // 18 units/s: silence takes 0.18 off every resolution in 10 ms.
        let mut silence = SpectrumSnapshot::zero(SpectrumState::Fresh, 1);
        silence.sequence = 2;
        silence.captured_at = Some(now + Duration::from_millis(40));
        projection.sample(silence, now + Duration::from_millis(40));
        let fading = projection.sample(silence, now + Duration::from_millis(50));
        for level in [
            fading.bands16[0][15],
            fading.bands32[1][0],
            fading.bands64[0][63],
        ] {
            assert!((level - 0.82).abs() < 1e-5, "{level}");
        }
        // A band that is not a level rejects the window and resets to silence.
        let mut invalid = value;
        invalid.sequence = 3;
        invalid.captured_at = Some(now + Duration::from_millis(100));
        invalid.left[5] = f32::NAN;
        assert_eq!(
            projection.sample(invalid, now + Duration::from_millis(110)),
            AudioSpectrum::SILENT
        );
    }

    #[test]
    fn levels_do_not_depend_on_the_rate_of_frames() {
        let now = Instant::now();
        let window = |sequence: u64| {
            let mut value = SpectrumSnapshot::zero(SpectrumState::Fresh, 1);
            value.sequence = sequence;
            value.captured_at = Some(now + Duration::from_millis(40) * (sequence - 1) as u32);
            value.left = [[0.5, 0.1, 0.3, 0.][sequence as usize % 4]; 64];
            value
        };
        let run = |rate: u64| {
            let mut projection = Projection::default();
            // Every window is met at the same time, whatever frames are in between.
            for sequence in 1..=20 {
                let start = 40_000 * (sequence - 1);
                let frames = 40 * rate / 1000;
                for frame in 0..frames {
                    let at = now + Duration::from_micros(start + frame * 40_000 / frames);
                    projection.sample(window(sequence), at);
                }
            }
            projection.sample(window(20), now + Duration::from_millis(790))
        };
        let slow = run(50);
        assert!(slow.bands16[0][0] > 0.1);
        for (a, b) in slow.values().zip(run(200).values()) {
            assert!((a - b).abs() < 1e-5, "{a} {b}");
        }
    }
    #[test]
    fn duplicate_reordered_stale_hole_and_generation_never_extend_freshness() {
        let now = Instant::now();
        let mut p = Projection::default();
        let mut s = SpectrumSnapshot::zero(SpectrumState::Fresh, 2);
        s.sequence = 5;
        s.captured_at = Some(now);
        s.left = [0.28; 64];
        p.sample64(s, now);
        p.sample64(s, now + Duration::from_millis(60));
        let mut duplicate = s;
        duplicate.captured_at = Some(now + Duration::from_millis(200));
        duplicate.left.fill(0.);
        assert_eq!(
            p.sample64(duplicate, now + Duration::from_millis(200)).0,
            [1.; 64]
        );
        assert_eq!(p.captured_at, Some(now));
        assert_eq!(p.sequence, 5);
        let mut reordered = duplicate;
        reordered.sequence = 4;
        p.sample64(reordered, now + Duration::from_millis(201));
        assert_eq!(p.sequence, 5);
        assert_eq!(
            p.sample64(s, now + Duration::from_millis(251)),
            ([0.; 64], [0.; 64])
        );
        let mut next = s;
        next.sequence = 6;
        next.captured_at = Some(now + Duration::from_millis(252));
        p.sample64(next, now + Duration::from_millis(252));
        let mut hole = SpectrumSnapshot::zero(SpectrumState::Unavailable, 2);
        hole.sequence = 6;
        assert_eq!(
            p.sample64(hole, now + Duration::from_millis(253)),
            ([0.; 64], [0.; 64])
        );
        assert_eq!(
            p.sample64(next, now + Duration::from_millis(254)),
            ([0.; 64], [0.; 64])
        );
        assert!(
            p.captured_at.is_none(),
            "duplicate after hole cannot revive"
        );
        let newer = SpectrumSnapshot::zero(SpectrumState::Unavailable, 3);
        p.sample64(newer, now + Duration::from_millis(255));
        assert_eq!(
            p.sample64(next, now + Duration::from_millis(256)),
            ([0.; 64], [0.; 64])
        );
        assert_eq!(p.generation, Some(3));
    }
    #[test]
    fn backwards_service_time_does_not_retarget_or_double_elapsed() {
        let now = Instant::now();
        let mut p = Projection::default();
        let mut s = SpectrumSnapshot::zero(SpectrumState::Fresh, 1);
        s.sequence = 1;
        s.captured_at = Some(now);
        s.left = [0.28; 64];
        p.sample64(s, now);
        let bands = p.sample64(s, now + Duration::from_millis(10));
        let mut newer = s;
        newer.sequence = 2;
        newer.left.fill(0.);
        assert_eq!(p.sample64(newer, now + Duration::from_millis(5)), bands);
        assert_eq!(p.sequence, 1);
        p.sample64(newer, now + Duration::from_millis(20));
        assert_eq!(p.sequence, 2);
        let later = p.sample64(newer, now + Duration::from_millis(30));
        assert!((later.0[0] - 0.82).abs() < 1e-5);
    }
}

#[cfg(test)]
#[path = "scene_audio_tests.rs"]
mod daily_tests;

#[cfg(test)]
#[path = "../tests/scene_audio/snapshot.rs"]
mod snapshot_tests;
