//! Independently created CPU producer; the output actor never mixes or joins it.
use std::{
    path::PathBuf,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use anyhow::{Result, ensure};
use wlr_video::{ScenePcmBlock, ScenePcmPoll, SceneSoundProducerCancel};

use super::{CLEANUP_BOUND, RESTART_BOUND, SERVICE_BOUND, SourceKey};

const QUEUED_BLOCKS: usize = 8;
const POLL_INTERVAL: Duration = Duration::from_millis(1);

/// Effective project properties are moved into this job once, before loading.
pub(crate) struct Recipe {
    pub assets: Option<PathBuf>,
    pub resolved: wlr_content::ResolvedProject,
}

pub(super) enum Event {
    /// Layers mode: the actor's side of every voice, sent once before `Ready`.
    Layers(super::mixer::LayerSetup),
    Ready,
    Eof,
    NoSources,
    Fault(String),
}

struct Outcome {
    clean: bool,
    fault: Option<String>,
}

/// Created only by an actual successful join. A channel event cannot forge it.
pub(super) struct JoinedProducer {
    pub(super) key: SourceKey,
    pub(super) operational_fault: Option<Arc<str>>,
}

pub(super) struct Worker {
    key: SourceKey,
    cancelled: Arc<AtomicBool>,
    prepare_cancel: wlr_video::PrepareCancel,
    producer_cancel: Arc<OnceLock<SceneSoundProducerCancel>>,
    blocks: Receiver<ScenePcmBlock>,
    events: Receiver<Event>,
    join: Option<JoinHandle<Outcome>>,
    retiring_since: Option<Instant>,
    cleanup_fault: Option<String>,
    joined_clean: bool,
    operational_fault: Option<Arc<str>>,
}

impl Worker {
    #[cfg(test)]
    pub(crate) fn cpu_held(key: SourceKey) -> (Self, mpsc::SyncSender<()>) {
        let (worker, release, _) = Self::cpu_held_with_event(key, None);
        (worker, release)
    }

    #[cfg(test)]
    pub(crate) fn cpu_no_sources(key: SourceKey) -> (Self, mpsc::SyncSender<()>) {
        let (worker, release, _) = Self::cpu_held_with_event(key, Some(Event::NoSources));
        (worker, release)
    }

    #[cfg(test)]
    pub(super) fn cpu_pcm(key: SourceKey) -> (Self, SyncSender<()>, SyncSender<ScenePcmBlock>) {
        Self::cpu_held_with_event(key, Some(Event::Ready))
    }

    #[cfg(test)]
    fn cpu_held_with_event(
        key: SourceKey,
        event: Option<Event>,
    ) -> (Self, SyncSender<()>, SyncSender<ScenePcmBlock>) {
        let (blocks, receiver) = mpsc::sync_channel(QUEUED_BLOCKS);
        let (report, events) = mpsc::sync_channel(1);
        if let Some(event) = event {
            assert!(report.try_send(event).is_ok());
        }
        let (release, gate) = mpsc::sync_channel(1);
        let join = thread::spawn(move || {
            let _ = gate.recv();
            Outcome {
                clean: true,
                fault: None,
            }
        });
        (
            Self {
                key,
                cancelled: Arc::new(AtomicBool::new(false)),
                prepare_cancel: wlr_video::PrepareCancel::new(),
                producer_cancel: Arc::new(OnceLock::new()),
                blocks: receiver,
                events,
                join: Some(join),
                retiring_since: None,
                cleanup_fault: None,
                joined_clean: false,
                operational_fault: None,
            },
            release,
            blocks,
        )
    }

    /// Complete a released test producer before the next simulated tick.
    #[cfg(test)]
    pub(super) fn join_released_cpu(&mut self) {
        assert!(self.cancelled.load(Ordering::Acquire));
        let outcome = self.join.take().unwrap().join().unwrap();
        assert!(outcome.clean && outcome.fault.is_none());
        self.joined_clean = true;
    }
    /// `rate` is the actor's playback-rate hint for wall-clock budgets in
    /// media frames (the layers' next-track lead); it never changes PCM.
    pub(super) fn spawn(
        key: SourceKey,
        recipe: impl Into<Arc<Recipe>>,
        rate: super::rate::RateHint,
    ) -> Result<Self> {
        let recipe = recipe.into();
        let cancelled = Arc::new(AtomicBool::new(false));
        let prepare_cancel = wlr_video::PrepareCancel::new();
        let (blocks_tx, blocks) = mpsc::sync_channel(QUEUED_BLOCKS);
        // At most Layers, Ready, Eof, Fault; lifecycle is not queued behind PCM.
        let (events_tx, events) = mpsc::sync_channel(4);
        let worker_cancelled = Arc::clone(&cancelled);
        let producer_cancel = Arc::new(OnceLock::new());
        let worker_producer_cancel = Arc::clone(&producer_cancel);
        // This clone shares only the same deadline and cancellation capability.
        let worker_prepare = prepare_cancel.clone();
        let join = thread::Builder::new()
            .name(format!("managed-pcm-{}", key.epoch))
            .spawn(move || {
                run(
                    Job { key, recipe, rate },
                    &worker_cancelled,
                    &worker_prepare,
                    &worker_producer_cancel,
                    blocks_tx,
                    &events_tx,
                )
            })?;
        Ok(Self {
            key,
            cancelled,
            prepare_cancel,
            producer_cancel,
            blocks,
            events,
            join: Some(join),
            retiring_since: None,
            cleanup_fault: None,
            joined_clean: false,
            operational_fault: None,
        })
    }

    pub(super) fn key(&self) -> SourceKey {
        self.key
    }

    pub(super) fn poll_event(&mut self) -> Result<Option<Event>> {
        match self.events.try_recv() {
            Ok(event) => Ok(Some(event)),
            Err(TryRecvError::Empty | TryRecvError::Disconnected) => Ok(None),
        }
    }

    pub(super) fn poll_block(&self) -> Option<ScenePcmBlock> {
        self.blocks.try_recv().ok()
    }

    /// Caller first revokes its Reserve epoch; the flag does not grant admission.
    pub(super) fn cancel(&mut self) {
        self.retiring_since.get_or_insert_with(Instant::now);
        self.cancelled.store(true, Ordering::Release);
        self.prepare_cancel.cancel();
        if let Some(cancel) = self.producer_cancel.get() {
            cancel.cancel();
        }
    }

    /// Never blocks. Timeout retains the actual worker and sticky quarantine.
    pub(super) fn poll_join(&mut self) -> Result<Option<JoinedProducer>> {
        self.poll_join_at(Instant::now())
    }
    fn poll_join_at(&mut self, now: Instant) -> Result<Option<JoinedProducer>> {
        // Join consumes a completed owner even after timeout, but a first late
        // observation cannot establish that cleanup finished within the budget.
        if !self.joined_clean
            && self.retiring_since.is_some_and(|since| {
                now.saturating_duration_since(since)
                    >= RESTART_BOUND + CLEANUP_BOUND + SERVICE_BOUND
            })
        {
            self.cleanup_fault
                .get_or_insert_with(|| "producer worker retirement deadline".into());
        }
        if self.join.as_ref().is_some_and(|join| join.is_finished()) {
            let outcome = self.join.take().expect("finished producer worker").join();
            match outcome {
                Ok(outcome) if outcome.clean => {
                    self.joined_clean = true;
                    if let Some(fault) = outcome.fault {
                        self.operational_fault.get_or_insert_with(|| fault.into());
                    }
                }
                Ok(outcome) => {
                    self.cleanup_fault.get_or_insert_with(|| {
                        outcome
                            .fault
                            .unwrap_or_else(|| "producer cleanup was not confirmed".into())
                    });
                }
                Err(_) => {
                    self.cleanup_fault
                        .get_or_insert_with(|| "producer worker panicked".into());
                }
            }
        }
        if let Some(fault) = &self.cleanup_fault {
            anyhow::bail!("{fault}");
        }
        Ok(self.joined_clean.then(|| JoinedProducer {
            key: self.key,
            operational_fault: self.operational_fault.as_ref().map(Arc::clone),
        }))
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.cancel();
        // Emergency process teardown may block. Normal actor retirement retains
        // this object until poll_join; dropping JoinHandle would detach an owner.
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

/// What one producer worker plays: its source and the actor's rate hint.
struct Job {
    key: SourceKey,
    recipe: Arc<Recipe>,
    rate: super::rate::RateHint,
}

fn run(
    job: Job,
    cancelled: &AtomicBool,
    prepare_cancel: &wlr_video::PrepareCancel,
    runtime_cancel: &OnceLock<SceneSoundProducerCancel>,
    blocks: SyncSender<ScenePcmBlock>,
    events: &SyncSender<Event>,
) -> Outcome {
    let Job { key, recipe, rate } = job;
    let rate = &rate;
    let objects = match wlr_content::load_scene_sound_tracks_from_project(
        recipe.resolved.base_root(),
        recipe.assets.as_deref(),
        recipe.resolved.project(),
        cancelled,
    ) {
        Ok(objects) => objects,
        Err(error) => {
            let fault = format!("{error:#}");
            let _ = events.try_send(Event::Fault(fault.clone()));
            return Outcome {
                clean: true,
                fault: Some(fault),
            };
        }
    };
    // A layer the mixed player cannot play (playlist, script control) moves the
    // whole scene to the layer mixer; otherwise the mixed path stays (decision `audio/two-scene-playback-paths`).
    if wants_layers(&objects) {
        return run_layers(
            key,
            objects,
            rate,
            cancelled,
            prepare_cancel,
            &blocks,
            events,
        );
    }
    let inputs = (|| -> Result<Vec<wlr_video::SceneSoundInput>> {
        let sounds: Vec<_> = objects
            .into_iter()
            .filter_map(|(layer, sound)| layer.deferred.is_none().then_some(sound))
            .collect();
        prepare_cancel.check(wlr_video::PrepareStage::Snapshot)?;
        let mut sources = Vec::new();
        for (index, sound) in sounds.into_iter().enumerate() {
            ensure!(
                !cancelled.load(Ordering::Acquire),
                "sound preparation cancelled"
            );
            if sound.start_silent {
                continue;
            }
            let random = crate::scene_audio::random_track(index, &sound);
            for asset in sound.assets {
                sources.push(crate::scene_audio::SnapshotSource {
                    source: asset.source,
                    looping: sound.playback_mode == wlr_content::SoundPlaybackMode::Loop,
                    volume: sound.volume,
                    random,
                });
            }
        }
        ensure!(
            !cancelled.load(Ordering::Acquire),
            "sound preparation cancelled"
        );
        if sources.is_empty() {
            return Ok(Vec::new());
        }
        crate::scene_audio::snapshot_inputs(sources, prepare_cancel)
    })();
    let inputs = match inputs {
        Ok(inputs) => inputs,
        Err(error) => {
            let fault = format!("{error:#}");
            let _ = events.try_send(Event::Fault(fault.clone()));
            // No decoder/probe has been created by this file/Content stage.
            return Outcome {
                clean: true,
                fault: Some(fault),
            };
        }
    };
    if inputs.is_empty() {
        let _ = events.try_send(Event::NoSources);
        return Outcome {
            clean: true,
            fault: None,
        };
    }
    // Match the owned error before any anyhow conversion. It can retain an
    // unreaped current probe and earlier decoders and must stay on this worker.
    let mut prepared = match wlr_video::SceneSoundSession::prepare_owned_snapshot_cancellable(
        inputs,
        prepare_cancel,
    ) {
        Ok(prepared) => prepared,
        Err(failure) => return drain_preparation_failure(failure, events),
    };
    let mut producer = match prepared.take_producer(key.epoch, key.media_origin_frame) {
        Ok(producer) => producer,
        Err(error) => return drain_preparation_failure(prepared.into_failure(error), events),
    };
    let _ = runtime_cancel.set(producer.cancel_handle());
    // Publish the runtime cancellation capability before Ready, then recheck a
    // historical cancellation that raced publication. No source can restart after it.
    if cancelled.load(Ordering::Acquire) {
        runtime_cancel
            .get()
            .expect("published cancellation")
            .cancel();
    }
    if events.try_send(Event::Ready).is_err() {
        cancelled.store(true, Ordering::Release);
    }
    let mut pending = None;
    let mut fault = None;
    loop {
        if cancelled.load(Ordering::Acquire) {
            break;
        }
        if let Some(block) = pending.take() {
            match blocks.try_send(block) {
                Ok(()) => {}
                Err(TrySendError::Full(block)) => {
                    pending = Some(block);
                    thread::sleep(POLL_INTERVAL);
                    continue;
                }
                Err(TrySendError::Disconnected(_)) => break,
            }
        }
        match producer.poll_block() {
            Ok(ScenePcmPoll::Block(block)) => pending = Some(block),
            Ok(ScenePcmPoll::Pending) => thread::sleep(POLL_INTERVAL),
            Ok(ScenePcmPoll::Eof) => {
                let _ = events.try_send(Event::Eof);
                // EOF does not synthesize PCM; retain ownership until controller Stop.
                while !cancelled.load(Ordering::Acquire) {
                    thread::sleep(POLL_INTERVAL);
                }
                break;
            }
            Err(error) => {
                if !cancelled.load(Ordering::Acquire) {
                    fault = Some(error.to_string());
                }
                break;
            }
        }
    }
    if let Some(error) = &fault {
        let _ = events.try_send(Event::Fault(error.clone()));
    }
    // Even after a sticky cleanup fault keep attempting all owned sources here.
    // Only this worker may Drop them after their actual workers have completed.
    let mut clean = false;
    loop {
        match producer.poll_stop() {
            Ok(true) => {
                clean = true;
                break;
            }
            Ok(false) => {}
            Err(error) => {
                fault.get_or_insert_with(|| error.to_string());
            }
        }
        if !producer.retirement_pending() {
            break;
        }
        thread::sleep(POLL_INTERVAL);
    }
    Outcome { clean, fault }
}

/// A layer the mixed player cannot play (playlist, script control) moves the
/// whole scene to the layer mixer (decision `audio/two-scene-playback-paths`).
pub(super) fn wants_layers(objects: &[(wlr_content::SoundLayer, wlr_content::SceneSound)]) -> bool {
    objects.iter().any(|(layer, _)| layer.deferred.is_some())
}

/// Opens every track of every layer on this worker; tracks without audio are
/// dropped like missing ones, a layer without tracks does not exist.
fn open_layers(
    objects: Vec<(wlr_content::SoundLayer, wlr_content::SceneSound)>,
    cancelled: &AtomicBool,
    prepare_cancel: &wlr_video::PrepareCancel,
) -> Result<Vec<super::feeder::LayerSpec<wlr_video::AudioDecoder>>> {
    let mut sources = Vec::new();
    let mut shapes = Vec::with_capacity(objects.len());
    for (layer, sound) in objects {
        shapes.push((layer, sound.assets.len()));
        for asset in sound.assets {
            sources.push(crate::scene_audio::SnapshotSource {
                source: asset.source,
                looping: false,
                volume: sound.volume,
                random: None,
            });
        }
    }
    if sources.is_empty() {
        return Ok(Vec::new());
    }
    let mut inputs = crate::scene_audio::snapshot_inputs(sources, prepare_cancel)?.into_iter();
    let mut layers = Vec::with_capacity(shapes.len());
    for (layer, count) in shapes {
        let mut tracks = Vec::with_capacity(count);
        for input in inputs.by_ref().take(count) {
            ensure!(
                !cancelled.load(Ordering::Acquire),
                "sound preparation cancelled"
            );
            match wlr_video::AudioDecoder::open_cancellable(input.input, prepare_cancel)? {
                wlr_video::AudioSource::Decoder(decoder) => tracks.push(decoder),
                wlr_video::AudioSource::NoAudio => {
                    eprintln!(
                        "scene sound layer {}: a track has no audio; skipped",
                        layer.id
                    );
                }
            }
        }
        if !tracks.is_empty() {
            layers.push(super::feeder::LayerSpec::from_layer(&layer, tracks));
        }
    }
    Ok(layers)
}

/// Layers mode: the feeder decodes every layer into its voice channel and the
/// reserve carries a silent timeline that the actor mixes the voices into.
/// The timeline never ends; a stopped scene keeps its clock running.
fn run_layers(
    key: SourceKey,
    objects: Vec<(wlr_content::SoundLayer, wlr_content::SceneSound)>,
    rate: &super::rate::RateHint,
    cancelled: &AtomicBool,
    prepare_cancel: &wlr_video::PrepareCancel,
    blocks: &SyncSender<ScenePcmBlock>,
    events: &SyncSender<Event>,
) -> Outcome {
    let layers = match open_layers(objects, cancelled, prepare_cancel) {
        Ok(layers) => layers,
        Err(error) => {
            let fault = format!("{error:#}");
            let _ = events.try_send(Event::Fault(fault.clone()));
            // Partially opened decoders were dropped (joined) on this worker.
            return Outcome {
                clean: true,
                fault: Some(fault),
            };
        }
    };
    if layers.is_empty() {
        let _ = events.try_send(Event::NoSources);
        return Outcome {
            clean: true,
            fault: None,
        };
    }
    let (mut feeder, setup) = match super::feeder::Feeder::new(layers, LAYER_SEED) {
        Ok((mut feeder, setup)) => {
            feeder.set_rate_hint(rate.clone());
            (feeder, setup)
        }
        Err(error) => {
            let fault = format!("{error:#}");
            let _ = events.try_send(Event::Fault(fault.clone()));
            return Outcome {
                clean: true,
                fault: Some(fault),
            };
        }
    };
    if events.try_send(Event::Layers(setup)).is_err() || events.try_send(Event::Ready).is_err() {
        cancelled.store(true, Ordering::Release);
    }
    let mut fault = None;
    let mut pending: Option<ScenePcmBlock> = None;
    let mut ordinal = 0_u64;
    let mut media = key.media_origin_frame;
    while !cancelled.load(Ordering::Acquire) {
        let mut progressed = match feeder.pump() {
            Ok(progressed) => progressed,
            Err(error) => {
                fault = Some(format!("{error:#}"));
                break;
            }
        };
        if pending.is_none() {
            let mut samples = feeder
                .spare()
                .filter(|buffer| buffer.capacity() >= BLOCK_SAMPLES)
                .unwrap_or_else(|| Vec::with_capacity(BLOCK_SAMPLES));
            samples.clear();
            samples.resize(BLOCK_SAMPLES, 0.);
            pending = Some(ScenePcmBlock {
                epoch: key.epoch.get(),
                ordinal,
                first_media_frame: media,
                samples,
            });
            ordinal += 1;
            media += super::BLOCK as u64;
        }
        if let Some(block) = pending.take() {
            match blocks.try_send(block) {
                Ok(()) => progressed = true,
                Err(TrySendError::Full(block)) => pending = Some(block),
                Err(TrySendError::Disconnected(_)) => break,
            }
        }
        if !progressed {
            thread::sleep(POLL_INTERVAL);
        }
    }
    if let Some(error) = &fault {
        let _ = events.try_send(Event::Fault(error.clone()));
    }
    let deadline = Instant::now() + CLEANUP_BOUND;
    let clean = loop {
        match feeder.poll_stop() {
            Ok(true) => break true,
            Ok(false) => {}
            Err(error) => {
                fault.get_or_insert_with(|| format!("{error:#}"));
            }
        }
        if Instant::now() >= deadline {
            fault.get_or_insert_with(|| "layer decoder retirement deadline".into());
            break false;
        }
        thread::sleep(POLL_INTERVAL);
    };
    Outcome { clean, fault }
}

/// Seed of every random playlist: the same in every process of a group.
const LAYER_SEED: u64 = 0x5eed_50a1_d1a7_e2ed;
const BLOCK_SAMPLES: usize = super::BLOCK * 2;

fn drain_preparation_failure(
    mut failure: wlr_video::SceneSoundPrepareFailure,
    events: &SyncSender<Event>,
) -> Outcome {
    let mut fault = failure.error().to_string();
    let _ = events.try_send(Event::Fault(fault.clone()));
    let mut clean = false;
    let mut uncertain = matches!(failure.error(), wlr_video::SceneSoundError::Cleanup(_));
    loop {
        match failure.poll_stop() {
            Ok(true) => {
                clean = !uncertain;
                break;
            }
            Ok(false) => {}
            Err(error) => {
                uncertain = true;
                // Cleanup uncertainty remains failed even after eventual reap.
                fault = format!("{}; cleanup: {error}", failure.error());
            }
        }
        if !failure.retirement_pending() {
            break;
        }
        thread::sleep(POLL_INTERVAL);
    }
    Outcome {
        clean,
        fault: Some(fault),
    }
}

#[cfg(test)]
#[path = "../../tests/managed_audio/producer.rs"]
mod tests;

#[cfg(test)]
#[path = "../../tests/managed_audio/layers_corpus.rs"]
mod layers_corpus;
