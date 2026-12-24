//! Deterministic closed loop of the hosted media clock: the production output
//! actor (`Running::tick`) on injected time, a simulated native sink whose
//! timing thread may refresh evidence between the actor's `now` and its
//! snapshot, the real renderer datagram endpoint and the renderer
//! `MediaClock`. No sleeps, no audio device, no dependence on host load.
//!
//! Regression for decisions `manager/evidence-newer-than-tick-race`, `manager/evidence-age-saturates`, `manager/renderer-freshness-from-contract`, `manager/evidence-race-test-coverage`: evidence newer than the actor tick was
//! dropped as missing, the due period was spent on a re-send of the old
//! observation, and renderers saw a clock older than the publisher contract.
use super::super::{
    PREFIX_FRAMES,
    clock::{Domain, MediaClock},
    ipc::{Identity, MAX_PACKET, Snapshot},
};
use super::*;
use crate::shared_host::{clock::SourceClock, single::ClockPolicy};
use std::{collections::VecDeque, os::unix::net::UnixDatagram};
use wlr_audio::SimulatedOutput;

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
/// Publisher contract for the renderer (decision `manager/evidence-race-test-coverage`): every observation the
/// renderer holds is at most 100 ms old. The renderer's own late bound
/// (`FRESH_NS`, 120 ms) is looser and only decides when visuals hold.
const AGE_BOUND_NS: u64 = 2 * SERVICE_BOUND.as_nanos() as u64;
const SIMULATED: Duration = Duration::from_secs(6);
const STEP: Duration = Duration::from_micros(100);
const READER_WAKE: Duration = Duration::from_millis(5);
const READER_PHASE: Duration = Duration::from_millis(2);
const SAMPLE_EVERY: Duration = Duration::from_millis(1);
/// Policy pause windows (start, end) in simulated milliseconds, all < 2 s.
const PAUSES: [(u64, u64); 3] = [(1_500, 2_200), (3_300, 3_360), (4_200, 5_100)];

/// Deterministic xorshift; the schedule is identical on every run.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, bound: u64) -> u64 {
        self.next() % bound
    }
}

/// Releases the held producer before the actor's emergency join on unwind.
struct Gate(SyncSender<()>);
impl Drop for Gate {
    fn drop(&mut self) {
        let _ = self.0.try_send(());
    }
}

fn top_up(actor: &mut Running, ordinal: &mut u64) {
    let reserve = actor
        .path
        .handoff_mut()
        .expect("active handoff")
        .active_mut();
    while reserve.has_credit() {
        let admitted = reserve
            .admit(wlr_video::ScenePcmBlock {
                epoch: 1,
                ordinal: *ordinal,
                first_media_frame: *ordinal * BLOCK as u64,
                samples: vec![0.25; BLOCK * 2],
            })
            .expect("simulated producer PCM");
        assert!(matches!(admitted, Admission::Accepted));
        *ordinal += 1;
    }
}

fn drain(
    socket: &UnixDatagram,
    identity: Identity,
    deliver_at: Instant,
    out: &mut VecDeque<(Instant, Snapshot)>,
) {
    let mut bytes = [0_u8; MAX_PACKET + 1];
    loop {
        match socket.recv(&mut bytes) {
            Ok(count) => out.push_back((
                deliver_at,
                Snapshot::parse(&bytes[..count], identity).expect("valid clock datagram"),
            )),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return,
            Err(error) => panic!("clock endpoint: {error}"),
        }
    }
}

fn continuation_recipe(fixture: &str) -> Recipe {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/scenes")
        .join(fixture);
    Recipe {
        assets: None,
        resolved: wlr_content::resolve_project(&path, &Default::default()).unwrap(),
    }
}

#[test]
fn actor_start_applies_desktop_mute_to_its_first_native_output() {
    let key = SourceKey::new(1, 1).unwrap();
    let (clock, _receiver) = Writer::pair(Identity::new(1, TOKEN).unwrap()).unwrap();
    let (sender, _events) = mpsc::sync_channel(64);
    let mut actor = Running::new(
        Start {
            key,
            gain: Gain::new(1., false).unwrap(),
            recipe: continuation_recipe("text-unicode"),
            group: crate::audio::GroupClient::cpu_held(),
            sink: None,
            clock,
            rate: wlr_audio::tempo::RATE_ONE,
            muted: true,
            layers: None,
        },
        Events {
            sender,
            wake: crate::wake::Waker::new().unwrap(),
        },
    )
    .unwrap();
    let sink = SimulatedOutput::new(Instant::now()).unwrap();
    actor.recovery.opener = Opener::Simulated(VecDeque::from([Ok(sink.clone())]));
    let _output = actor.recovery.open(None, "cpu-test-only").unwrap();
    assert_eq!(sink.gain(), (1., true));
    assert!(!sink.started());
}

struct HandoffRig {
    // Fields drop in order: release the test producer before dropping its owner.
    active_gate: Gate,
    actor: Running,
    events: Receiver<Event>,
    clock: UnixDatagram,
    sink: SimulatedOutput,
    now: Instant,
    ordinal: u64,
}

impl HandoffRig {
    fn new(gain: Gain) -> Self {
        Self::on_device(gain, Duration::ZERO)
    }

    fn on_device(gain: Gain, latency: Duration) -> Self {
        let now = Instant::now();
        let key = SourceKey::new(1, 1).unwrap();
        let (active, release) = Worker::cpu_held(key);
        let (active_clock, clock) = Writer::pair(Identity::new(1, TOKEN).unwrap()).unwrap();
        clock.set_nonblocking(true).unwrap();
        let (sender, events) = mpsc::sync_channel(64);
        let sink = SimulatedOutput::new(now).unwrap();
        sink.set_device_latency(latency);
        sink.capture();
        let mut recovery = Recovery::simulated(vec![Ok(sink.clone())]);
        recovery.source = Source::Recipe(Arc::new(continuation_recipe("text-unicode")));
        let actor = Running {
            initial: key,
            initial_presented: true,
            initial_ready: true,
            standing_since: None,
            active,
            path: Path::Initial(Reserve::new(key, gain, RESERVE_CAP_FRAMES).unwrap()),
            candidate: None,
            retired: Vec::new(),
            group: crate::audio::GroupClient::cpu_held(),
            sink: None,
            started: false,
            pause: Pause::Off,
            stopped: false,
            fault: None,
            clock_at: None,
            cut_deadline: None,
            retirement_requested: None,
            cancelling: None,
            last_cancelled: None,
            finish: None,
            active_request: key.request,
            active_clock,
            stall: Stall::default(),
            clock_domain: Domain::from_bracket(now, 1_000_000_000_000, now).unwrap(),
            events: Events {
                sender,
                wake: crate::wake::Waker::new().unwrap(),
            },
            sound: SoundHub::default(),
            recovery,
            rate: RateControl::default(),
        };
        let mut rig = Self {
            active_gate: Gate(release),
            actor,
            events,
            clock,
            sink,
            now,
            ordinal: 0,
        };
        for _ in 0..4 {
            rig.tick(true);
        }
        assert!(rig.sink.started());
        assert!(matches!(rig.events.try_recv().unwrap(), Event::Cut(cut) if cut.request() == 1));
        rig
    }

    fn tick(&mut self, refill: bool) {
        self.now += TICK;
        self.sink.set_now(self.now);
        self.sink.refresh(self.now);
        self.actor.recovery.simulated_now = Some(self.now);
        if refill {
            let reserve = self.actor.path.active_mut();
            while reserve.has_credit() {
                let first_media_frame = self.ordinal * BLOCK as u64;
                let samples = (first_media_frame..first_media_frame + BLOCK as u64)
                    .flat_map(|frame| {
                        let sample = counter_sample(frame);
                        [sample, -sample]
                    })
                    .collect();
                let block = wlr_video::ScenePcmBlock {
                    epoch: self.actor.active.key().epoch.get(),
                    ordinal: self.ordinal,
                    first_media_frame,
                    samples,
                };
                assert!(matches!(reserve.admit(block).unwrap(), Admission::Accepted));
                self.ordinal += 1;
            }
        }
        self.actor.tick(self.now).unwrap();
    }

    fn prepare(&mut self, request: u64, recipe: Recipe, gain: Gain) -> (SourceKey, UnixDatagram) {
        let key = SourceKey::new(request, request).unwrap();
        let renderer = self.prepare_source(key, recipe, gain, true);
        (key, renderer)
    }

    fn prepare_source(
        &mut self,
        key: SourceKey,
        recipe: Recipe,
        gain: Gain,
        continuation: bool,
    ) -> UnixDatagram {
        let (clock, renderer) =
            Writer::pair(Identity::new(key.request.get(), TOKEN).unwrap()).unwrap();
        renderer.set_nonblocking(true).unwrap();
        self.actor
            .command(Command::Prepare(Box::new(Preparation {
                key,
                gain,
                recipe,
                clock,
                continuation,
                layers: None,
            })))
            .unwrap();
        renderer
    }

    fn expect_refused(&self, key: SourceKey) {
        assert!(
            matches!(self.events.try_recv().unwrap(), Event::CandidateFailed { request, .. }
            if request == key.request)
        );
        assert!(
            matches!(self.events.try_recv().unwrap(), Event::CandidateCancelled { request, epoch }
            if request == key.request && epoch == key.epoch)
        );
        assert!(self.events.try_recv().is_err());
    }

    fn expect_original_clock(&self, cut: CutReceipt) {
        assert_eq!(self.actor.active_clock.identity().request, cut.request);
        assert_eq!(self.actor.active_clock.cut_receipt(), Some(cut));
        assert_eq!(self.actor.active.key().epoch, cut.producer_epoch);
        assert!(self.actor.candidate.is_none() && self.actor.retired.is_empty());
    }

    fn expect_ready(&self, key: SourceKey) {
        assert!(
            matches!(self.events.try_recv().unwrap(), Event::CandidateReady(request) if request == key.request)
        );
        assert!(
            matches!(self.events.try_recv().unwrap(), Event::ReserveReady(request) if request == key.request)
        );
    }

    fn open_cut_window(&mut self, key: SourceKey, epoch: NonZeroU64) {
        assert!(
            matches!(self.events.try_recv().unwrap(), Event::ProducerJoined { request, epoch: joined }
            if request == key.request && joined == epoch)
        );
        self.actor
            .command(Command::VisualWithdrawn(key.request))
            .unwrap();
        self.actor
            .command(Command::VisualWindow {
                request: key.request,
                deadline: self.now + Duration::from_millis(90),
            })
            .unwrap();
    }

    fn finish_cut(&mut self, key: SourceKey, epoch: NonZeroU64) -> CutReceipt {
        self.open_cut_window(key, epoch);
        self.actor
            .command(Command::FreshSubmit(key.request))
            .unwrap();
        for _ in 0..10 {
            self.tick(true);
            if let Ok(event) = self.events.try_recv() {
                let Event::Cut(receipt) = event else {
                    panic!("expected continuation cut")
                };
                return receipt;
            }
        }
        panic!("the continuation never submitted a cut fragment");
    }
}

impl HandoffRig {
    /// Plays for `time`; once a second the actor misses 90 ms, which the lead
    /// has to outlast on any device.
    fn play_with_stalls(&mut self, time: Duration) {
        const STALL: Duration = Duration::from_millis(90);
        let end = self.now + time;
        while self.now < end {
            let next = self.now + Duration::from_secs(1) - STALL;
            while self.now < next {
                self.tick(true);
                assert!(
                    self.sink.unread() <= MAX_OUTPUT_LEAD,
                    "{:?} of PCM ahead of the server",
                    self.sink.unread()
                );
            }
            self.now += STALL;
        }
        self.tick(true);
        assert!(self.actor.fault.is_none(), "{:?}", self.actor.fault);
    }
}

/// Decision `audio/lead-from-server-read`: a Bluetooth device that plays 145 ms late took
/// almost the whole lead, and the sound broke several times a second.
#[test]
fn the_latency_of_the_device_takes_nothing_from_the_lead() {
    for latency in [0, 60, 100, 145, 200, 300].map(Duration::from_millis) {
        let mut rig = HandoffRig::on_device(Gain::new(1., false).unwrap(), latency);
        rig.play_with_stalls(Duration::from_secs(5));
        assert_eq!(rig.sink.underruns(), 0, "device latency {latency:?}");
    }
}

#[test]
fn the_lead_follows_a_device_latency_that_changes_while_playing() {
    let mut rig = HandoffRig::new(Gain::new(1., false).unwrap());
    for latency in [0, 145, 0].map(Duration::from_millis) {
        rig.sink.set_device_latency(latency);
        rig.play_with_stalls(Duration::from_secs(3));
        assert_eq!(rig.sink.underruns(), 0, "after a change to {latency:?}");
    }
}

fn counter_sample(frame: u64) -> f32 {
    // Exactly representable, nonzero, and unique over the simulated cut.
    (frame as f32 + 1.) / 262_144.
}

fn replacement_cut(muted: bool, timing_gap: bool) {
    const VOLUME: f32 = 0.26;
    let mut rig = HandoffRig::new(Gain::new(VOLUME, muted).unwrap());
    let initial = rig.actor.active.key();
    let candidate = SourceKey::new(2, 2).unwrap();
    let (worker, release, blocks) = Worker::cpu_pcm(candidate);
    let _candidate_gate = Gate(release);
    rig.actor.recovery.replacement_worker = Some(worker);
    let _renderer = rig.prepare_source(
        candidate,
        continuation_recipe("text-unicode"),
        Gain::new(VOLUME, false).unwrap(),
        false,
    );

    let mut ordinal = 0;
    let mut feed = || {
        for _ in 0..FILL_BLOCKS {
            let sample = if ordinal == 0 { -0.25 } else { 0.25 };
            let block = wlr_video::ScenePcmBlock {
                epoch: candidate.epoch.get(),
                ordinal,
                first_media_frame: candidate.media_origin_frame + ordinal * BLOCK as u64,
                samples: vec![sample; BLOCK * 2],
            };
            match blocks.try_send(block) {
                Ok(()) => ordinal += 1,
                Err(TrySendError::Full(_)) => break,
                Err(TrySendError::Disconnected(_)) => panic!("replacement PCM receiver closed"),
            }
        }
    };
    for _ in 0..PREFIX_FRAMES.div_ceil(FILL_BLOCKS * BLOCK) {
        feed();
        rig.tick(true);
    }
    rig.expect_ready(candidate);
    rig.actor
        .command(Command::RetireProducer(candidate.request))
        .unwrap();
    feed();
    rig.tick(true);
    assert_eq!(
        rig.actor.path.handoff().unwrap().stage(),
        Some(CutStage::RetiringProducer)
    );
    rig.active_gate.0.try_send(()).unwrap();
    rig.actor.active.join_released_cpu();
    feed();
    rig.tick(false);

    if timing_gap {
        // The sink keeps consuming PCM while it stops reporting new positions.
        rig.sink.delay_timing_until(rig.now + 3 * SERVICE_BOUND);
        for _ in 0..(SERVICE_BOUND.as_millis() / TICK.as_millis() + 1) {
            feed();
            rig.tick(false);
        }
        let snapshot = rig.actor.path.native().unwrap().snapshot();
        assert_eq!(snapshot.state, PlaybackState::Playing);
        assert!(snapshot.played.is_some() && observed_frame(&snapshot, rig.now).unwrap().is_none());
    }

    rig.open_cut_window(candidate, initial.epoch);
    let boundary = rig.actor.path.handoff().unwrap().next_output_frame();
    rig.actor
        .command(Command::FreshSubmit(candidate.request))
        .unwrap();
    for _ in 0..10 {
        feed();
        rig.tick(false);
        match rig.events.try_recv() {
            Ok(Event::Cut(receipt)) => {
                assert_eq!(receipt.request, candidate.request);
                assert_eq!(receipt.producer_epoch, candidate.epoch);
                assert_eq!(receipt.media_origin_frame, candidate.media_origin_frame);
                assert_eq!(receipt.output_frame, boundary);
                assert_eq!(rig.actor.active.key(), candidate);
                let samples = rig.sink.take_captured();
                let first = receipt.output_frame as usize * 2;
                let last_old_sample = if muted {
                    0.
                } else {
                    counter_sample(receipt.output_frame - 1) * VOLUME
                };
                assert_eq!(samples[first - 2], last_old_sample);
                assert_eq!(&samples[first..first + 2], &[-0.25 * VOLUME; 2]);
                assert_eq!(rig.sink.underruns(), 0);
                return;
            }
            Err(mpsc::TryRecvError::Empty) => {}
            Ok(Event::Fault(reason)) => panic!("replacement faulted: {reason}"),
            _ => panic!("expected replacement cut"),
        }
    }
    panic!("no replacement cut within 50 ms (muted: {muted}, timing gap: {timing_gap})");
}

#[test]
fn replacement_cuts_to_the_first_pcm_block_with_muted_and_unmuted_active_sources() {
    for muted in [true, false] {
        replacement_cut(muted, false);
    }
}

#[test]
fn replacement_cuts_while_the_native_position_is_stale() {
    for muted in [true, false] {
        replacement_cut(muted, true);
    }
}

#[test]
fn continuation_cuts_the_renderer_at_the_next_pcm_frame_without_a_new_producer() {
    let mut rig = HandoffRig::new(Gain::new(1., false).unwrap());
    let initial = rig.actor.active.key();
    let native_generation = rig.actor.path.handoff().unwrap().native_generation();
    let (candidate, renderer) = rig.prepare(
        2,
        continuation_recipe("text-unicode"),
        Gain::new(0.5, false).unwrap(),
    );
    assert!(rig.actor.candidate.as_ref().unwrap().replacement.is_none());
    rig.tick(true);
    rig.expect_ready(candidate);
    rig.actor
        .command(Command::RetireProducer(candidate.request))
        .unwrap();
    rig.tick(true);
    let receipt = rig.finish_cut(candidate, initial.epoch);
    let first_new_gain_frame = rig.actor.path.active().cursor().1;
    assert_eq!(receipt.request(), 2);
    assert_eq!(receipt.media_origin_frame, receipt.output_frame);
    assert!(first_new_gain_frame > receipt.output_frame);
    assert!(first_new_gain_frame - receipt.output_frame <= RESERVE_CAP_FRAMES as u64);
    assert_eq!(receipt.producer_epoch, initial.epoch);
    assert_eq!(rig.actor.active.key(), initial);
    assert_eq!(
        rig.actor.path.handoff().unwrap().native_generation(),
        native_generation
    );
    assert!(rig.actor.retired.is_empty() && rig.events.try_recv().is_err());
    assert!(rig.clock.send(b"old clock writer has retired").is_err());

    for _ in 0..40 {
        rig.tick(true);
    }
    assert_eq!(rig.sink.underruns(), 0);
    assert!(rig.sink.position() > frame_time(receipt.output_frame));
    let mut packets = VecDeque::new();
    drain(
        &renderer,
        Identity::new(2, TOKEN).unwrap(),
        rig.now,
        &mut packets,
    );
    let mut media = MediaClock::default();
    let mut saw_cut = false;
    for (_, snapshot) in packets {
        media.apply(snapshot).unwrap();
        if snapshot.cut.is_some() && !saw_cut {
            assert_eq!(snapshot.cut, Some(receipt));
            assert_eq!(
                media
                    .sample(rig.actor.clock_domain.at(rig.now).unwrap())
                    .unwrap(),
                frame_time(receipt.media_origin_frame)
            );
            saw_cut = true;
        }
    }
    assert!(saw_cut, "the renderer received the nonzero media origin");

    let heard_new_block = frame_time(first_new_gain_frame + BLOCK as u64);
    let remaining = heard_new_block.saturating_sub(rig.sink.position());
    for _ in 0..remaining.as_nanos().div_ceil(TICK.as_nanos()) {
        rig.tick(true);
    }
    assert_eq!(rig.sink.underruns(), 0);
    assert!(rig.sink.position() >= heard_new_block);
    let samples = rig.sink.take_captured();
    assert!(samples.len() / 2 > first_new_gain_frame as usize);
    let (frames, _) = samples.as_chunks::<2>();
    for (frame, &stereo) in frames.iter().enumerate() {
        let frame = frame as u64;
        let gain = if frame < first_new_gain_frame {
            1.
        } else {
            0.5
        };
        let sample = counter_sample(frame) * gain;
        assert_eq!(
            stereo,
            [sample, -sample],
            "wrong PCM or gain at output frame {frame}"
        );
    }
}

#[test]
fn continuation_keeps_a_rate_change_at_retirement() {
    let mut rig = HandoffRig::new(Gain::new(1., true).unwrap());
    let (candidate, renderer) = rig.prepare(
        2,
        continuation_recipe("text-unicode"),
        Gain::new(1., false).unwrap(),
    );
    rig.tick(true);
    rig.expect_ready(candidate);
    rig.actor
        .command(Command::RetireProducer(candidate.request))
        .unwrap();
    rig.actor.command(Command::SetRate(150)).unwrap();
    rig.tick(true);
    let epoch = rig.actor.active.key().epoch;
    let cut = rig.finish_cut(candidate, epoch);
    let cut_frame = cut.output_frame as usize;
    assert_eq!(
        rig.actor.path.handoff().unwrap().media_at(cut.output_frame),
        cut.media_origin_frame
    );
    assert_ne!(cut.media_origin_frame, 0);

    let mut packets = VecDeque::new();
    let identity = Identity::new(2, TOKEN).unwrap();
    drain(&renderer, identity, rig.now, &mut packets);
    for _ in 0..40 {
        rig.tick(true);
        drain(&renderer, identity, rig.now, &mut packets);
    }
    assert!(
        matches!(rig.events.try_recv().unwrap(), Event::RateApplied { request, rate: 150 }
        if request == candidate.request)
    );
    assert_eq!(rig.sink.underruns(), 0);
    let samples = rig.sink.take_captured();
    assert!(samples[..cut_frame * 2].iter().all(|sample| *sample == 0.));

    let mut media = MediaClock::default();
    let mut saw_new_rate = false;
    for (at, snapshot) in packets {
        if let Some(clock) = snapshot.clock
            && let Some(mapping) = clock.mapping
        {
            if clock.frame < cut.output_frame {
                assert_eq!(mapping.media, cut.media_origin_frame);
            }
            saw_new_rate |= mapping.rate == 150;
        }
        media.apply(snapshot).unwrap();
        assert!(
            media
                .sample(rig.actor.clock_domain.at(at).unwrap())
                .unwrap()
                >= frame_time(snapshot.cut.map_or(0, |cut| cut.media_origin_frame))
        );
    }
    assert!(saw_new_rate, "the candidate clock received the new rate");
}

#[test]
fn continuation_refuses_different_recipes_and_a_finishing_source() {
    let gain = Gain::new(1., false).unwrap();
    let mut rig = HandoffRig::new(gain);
    let original = rig.actor.active_clock.cut_receipt().unwrap();
    let mut other_assets = continuation_recipe("text-unicode");
    other_assets.assets = Some("other-assets".into());
    for (request, recipe) in [
        (2, continuation_recipe("layered-anchors")),
        (3, other_assets),
    ] {
        let (key, _clock) = rig.prepare(request, recipe, gain);
        rig.expect_refused(key);
        rig.expect_original_clock(original);
        let before = rig.sink.position();
        rig.tick(true);
        assert!(rig.sink.position() > before);
    }

    rig.actor.path.active_mut().mark_eof();
    let (key, _clock) = rig.prepare(4, continuation_recipe("text-unicode"), gain);
    rig.expect_refused(key);
    rig.expect_original_clock(original);
    let final_frame = rig.ordinal * BLOCK as u64;
    let unplayed = frame_time(final_frame) - rig.sink.position();
    for _ in 0..unplayed.as_nanos().div_ceil(TICK.as_nanos()) {
        rig.tick(false);
        if rig.actor.finish.is_some() {
            break;
        }
    }
    assert!(matches!(rig.actor.finish, Some(Finish::Draining)));
    assert!(
        matches!(rig.events.try_recv().unwrap(), Event::Draining { request, output_frame, .. }
            if request == original.request && output_frame == final_frame)
    );
    let (key, _clock) = rig.prepare(5, continuation_recipe("text-unicode"), gain);
    rig.expect_refused(key);
    rig.expect_original_clock(original);
    let before = rig.sink.position();
    rig.tick(false);
    assert!(
        rig.sink.position() > before,
        "the native tail keeps playing"
    );
    assert_eq!(rig.sink.underruns(), 0);
}

#[test]
fn cancelling_a_continuation_keeps_the_live_source_and_clock() {
    let mut rig = HandoffRig::new(Gain::new(1., false).unwrap());
    let original = rig.actor.active_clock.cut_receipt().unwrap();
    let publication_ticks = SERVICE_BOUND.as_nanos().div_ceil(TICK.as_nanos());
    for _ in 0..publication_ticks {
        rig.tick(true);
    }
    let (candidate, renderer) = rig.prepare(
        2,
        continuation_recipe("text-unicode"),
        Gain::new(0., true).unwrap(),
    );
    rig.tick(true);
    rig.expect_ready(candidate);
    let before = rig.actor.active_clock.observation().unwrap();
    rig.actor
        .command(Command::CancelPreparation(candidate.request))
        .unwrap();
    assert!(
        matches!(rig.events.try_recv().unwrap(), Event::CandidateCancelled { request, epoch }
        if request == candidate.request && epoch == candidate.epoch)
    );
    assert!(
        renderer
            .send(b"cancelled clock writer has retired")
            .is_err()
    );
    for _ in 0..publication_ticks {
        rig.tick(true);
    }
    rig.expect_original_clock(original);
    assert!(rig.actor.active_clock.observation().unwrap().frame > before.frame);
    assert_eq!(rig.sink.underruns(), 0);
    assert!(rig.events.try_recv().is_err());
    let samples = rig.sink.take_captured();
    let (frames, _) = samples.as_chunks::<2>();
    for (frame, &stereo) in frames.iter().enumerate() {
        let sample = counter_sample(frame as u64);
        assert_eq!(
            stereo,
            [sample, -sample],
            "wrong media at output frame {frame}"
        );
    }
}

struct ClockRig {
    // Drop the gate first so the held producer can join even on unwind.
    _gate: Gate,
    actor: Running,
    sink: SimulatedOutput,
    socket: UnixDatagram,
    events: Receiver<Event>,
    identity: Identity,
    domain: Domain,
    base: Instant,
}

impl ClockRig {
    fn new() -> Self {
        let base = Instant::now();
        let key = SourceKey::new(1, 1).unwrap();
        let identity = Identity::new(1, TOKEN).unwrap();
        let (active_clock, socket) = Writer::pair(identity).unwrap();
        socket.set_nonblocking(true).unwrap();
        let sink = SimulatedOutput::new(base).unwrap();
        let output =
            AudioOutput::open_simulated(&sink, super::super::NATIVE_BUFFER, UNDERRUN_POLICY)
                .unwrap();
        let generation = NonZeroU64::new(output.snapshot().generation).unwrap();
        let (active, release) = Worker::cpu_held(key);
        let (events, event_receiver) = mpsc::sync_channel(64);
        // Actor and renderer share one fixed monotonic mapping of simulated time.
        let domain = || Domain::from_bracket(base, 1_000_000_000_000, base).unwrap();
        let renderer_domain = domain();
        let actor = Running {
            initial: key,
            initial_presented: true,
            initial_ready: true,
            standing_since: None,
            active,
            candidate: None,
            retired: Vec::new(),
            path: Path::Started(Box::new(Started {
                handoff: Handoff::new(
                    generation,
                    Reserve::new(key, Gain::new(1., false).unwrap(), RESERVE_CAP_FRAMES).unwrap(),
                ),
                native: Some(output),
                episode: None,
            })),
            group: crate::audio::GroupClient::cpu_held(),
            sink: None,
            started: false,
            pause: Pause::Off,
            stopped: false,
            fault: None,
            clock_at: None,
            cut_deadline: None,
            retirement_requested: None,
            cancelling: None,
            last_cancelled: None,
            finish: None,
            active_request: key.request,
            active_clock,
            stall: Stall::default(),
            clock_domain: domain(),
            events: Events {
                sender: events,
                wake: crate::wake::Waker::new().unwrap(),
            },
            sound: SoundHub::default(),
            recovery: Recovery::simulated(Vec::new()),
            rate: RateControl::default(),
        };
        Self {
            _gate: Gate(release),
            actor,
            sink,
            socket,
            events: event_receiver,
            identity,
            domain: renderer_domain,
            base,
        }
    }

    fn service(&mut self, now: Instant, ordinal: &mut u64, renderer: &mut MediaClock) {
        self.sink.set_now(now);
        self.sink.refresh(now);
        top_up(&mut self.actor, ordinal);
        self.actor.tick(now).unwrap();
        self.actor.reap_retired().unwrap();
        let mut pending = VecDeque::new();
        drain(&self.socket, self.identity, now, &mut pending);
        for (_, snapshot) in pending {
            renderer.apply(snapshot).unwrap();
        }
    }
}

#[test]
fn renderer_clock_stays_fresh_with_actor_and_sink_on_simulated_time() {
    let mut rig = ClockRig::new();
    let ClockRig {
        actor,
        sink,
        socket,
        events: event_receiver,
        identity,
        domain: renderer_domain,
        base,
        ..
    } = &mut rig;
    let (base, identity) = (*base, *identity);

    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let mut ordinal = 0_u64;
    let mut renderer = MediaClock::default();
    let mut pending = VecDeque::new();
    let mut latest_at: Option<u64> = None;
    let mut visual = Duration::ZERO;
    let mut max_age_ns = 0_u64;
    let mut first_violation = None;
    let mut publications = 0_u64;
    let mut races = 0_u64;
    let mut races_on_publication = 0_u64;
    let mut paused = false;
    let mut next_tick = Duration::ZERO;
    let mut next_native = Duration::from_millis(3);
    let mut next_reader = READER_PHASE;
    let mut next_sample = Duration::ZERO;
    let mut t = Duration::ZERO;
    while t <= SIMULATED {
        let now = base + t;
        // Native timing thread on its own cadence (4-12 ms).
        if t >= next_native {
            sink.refresh(now);
            next_native = t + Duration::from_millis(4 + rng.below(9));
        }
        // Output actor tick: TICK plus occasional scheduling delay.
        if t >= next_tick {
            let ms = t.as_millis() as u64;
            let want_paused = PAUSES.iter().any(|(from, to)| (*from..*to).contains(&ms));
            if want_paused != paused {
                paused = want_paused;
                sink.set_now(now);
                actor
                    .command(Command::Pause(paused))
                    .expect("policy pause command");
            }
            top_up(actor, &mut ordinal);
            // The next native refresh may land after `now` was read and
            // before the actor's snapshot: evidence newer than the tick.
            let mut deliver_at = now;
            {
                sink.set_now(now);
                if sink.started() && rng.below(10) < 4 {
                    let at = now + Duration::from_micros(50 + rng.below(850));
                    sink.refresh_before_next_snapshot(at);
                    deliver_at = at;
                    next_native = at.duration_since(base) + Duration::from_millis(4 + rng.below(9));
                    races += 1;
                }
            }
            let raced = deliver_at > now;
            let before = actor.clock_at;
            if let Err(error) = actor.tick(now).and_then(|()| actor.reap_retired()) {
                panic!("actor fault at {:?}: {error:#}", t);
            }
            if actor.clock_at != before {
                publications += 1;
                races_on_publication += u64::from(raced);
            }
            while let Ok(event) = event_receiver.try_recv() {
                if let Event::Fault(fault) = event {
                    panic!("actor fault event at {t:?}: {fault}");
                }
            }
            drain(socket, identity, deliver_at, &mut pending);
            next_tick = t + TICK + Duration::from_millis(rng.below(4) / 3);
        }
        // Renderer reader wakes every 5 ms and applies arrived datagrams.
        if t >= next_reader {
            while pending.front().is_some_and(|(at, _)| *at <= now) {
                let (_, snapshot) = pending.pop_front().unwrap();
                if let Some(clock) = snapshot.clock {
                    latest_at = Some(clock.at);
                }
                renderer
                    .apply(snapshot)
                    .expect("renderer accepts publication");
            }
            next_reader += READER_WAKE;
        }
        // Renderer samples far faster than any frame cadence.
        if t >= next_sample {
            let now_ns = renderer_domain.at(now).unwrap();
            let sampled = renderer
                .sample(now_ns)
                .unwrap_or_else(|error| panic!("renderer clock fault at {t:?}: {error:#}"));
            assert!(sampled >= visual, "visual time went backwards at {t:?}");
            visual = sampled;
            if let Some(at) = latest_at {
                let age = now_ns.saturating_sub(at);
                max_age_ns = max_age_ns.max(age);
                if age > AGE_BOUND_NS && first_violation.is_none() {
                    first_violation = Some((t, age));
                }
            }
            next_sample += SAMPLE_EVERY;
        }
        t += STEP;
    }
    sink.advance(base + SIMULATED);
    eprintln!(
        "clock-sim simulated={SIMULATED:?} publications={publications} races={races} \
         races_on_publication={races_on_publication} max_age_ms={:.3} \
         first_violation={first_violation:?} audible={:?} visual={visual:?}",
        max_age_ns as f64 / 1e6,
        sink.position(),
    );
    assert!(
        first_violation.is_none() && max_age_ns <= AGE_BOUND_NS,
        "renderer clock older than {} ms: first at {:?}, max age {:.3} ms",
        AGE_BOUND_NS / 1_000_000,
        first_violation,
        max_age_ns as f64 / 1e6
    );
    assert!(actor.fault.is_none(), "{:?}", actor.fault);
    assert_eq!(sink.underruns(), 0, "simulated native underrun");
    // Coverage: the race actually hit due publication ticks, and the loop ran
    // long enough for ~20 publications per second.
    assert!(
        races_on_publication >= 10,
        "{races_on_publication} raced publications"
    );
    assert!(publications >= 100, "{publications} publications");
    // The renderer clock tracked the audible position, not just stayed fresh.
    assert!(sink.position() > Duration::from_secs(3));
    assert!(
        visual.abs_diff(sink.position()) <= Duration::from_millis(20),
        "visual {visual:?} vs audible {:?}",
        sink.position()
    );
}

#[test]
fn paused_actor_publishes_the_clock_at_the_paused_period() {
    let mut rig = ClockRig::new();
    let mut renderer = MediaClock::default();
    let mut ordinal = 0;
    let play = Duration::from_secs(1);
    let pause = Duration::from_secs(3);
    let period = Duration::from_millis(500);
    let mut now = rig.base;
    let paused_at = now + play;
    while now < paused_at {
        rig.service(now, &mut ordinal, &mut renderer);
        now += TICK;
    }
    let mut visual = renderer.sample(rig.domain.at(now).unwrap()).unwrap();
    assert!(visual > Duration::ZERO, "renderer has a playing clock");

    rig.sink.set_now(now);
    rig.actor.command(Command::Pause(true)).unwrap();
    // The pause command itself wakes the actor, just like in run.
    rig.service(now, &mut ordinal, &mut renderer);
    let paused_position = rig.sink.position();
    let resume_at = now + pause;
    let mut next_tick = now + rig.actor.next_wait(now);
    let mut paused_ticks = 1;
    while now < resume_at {
        now = (now + TICK).min(next_tick).min(resume_at);
        if now == next_tick {
            rig.service(now, &mut ordinal, &mut renderer);
            paused_ticks += 1;
            next_tick = now + rig.actor.next_wait(now);
        }
        let sampled = renderer
            .sample(rig.domain.at(now).unwrap())
            .expect("renderer clock remains available throughout the pause");
        assert!(sampled >= visual, "paused visual time went backwards");
        visual = sampled;
    }
    assert!(
        paused_ticks <= pause.as_millis() / period.as_millis() + 2,
        "{paused_ticks} actor ticks in a {pause:?} pause"
    );
    let last_published = rig
        .actor
        .clock_at
        .expect("clock published during the pause");
    assert_eq!(rig.actor.next_wait(last_published), period);
    assert_eq!(rig.sink.position(), paused_position);

    rig.sink.set_now(now);
    rig.actor.command(Command::Pause(false)).unwrap();
    assert_eq!(rig.actor.next_wait(now), TICK);
    loop {
        rig.service(now, &mut ordinal, &mut renderer);
        if now == resume_at + play {
            break;
        }
        now += TICK;
    }
    let resumed = renderer.sample(rig.domain.at(now).unwrap()).unwrap();
    assert!(resumed > visual, "renderer clock advances after resume");
    assert!(
        resumed.abs_diff(rig.sink.position()) <= Duration::from_millis(20),
        "visual {resumed:?} vs audible {:?}",
        rig.sink.position()
    );
    assert!(rig.actor.fault.is_none(), "{:?}", rig.actor.fault);
    for event in rig.events.try_iter() {
        if let Event::Fault(fault) = event {
            panic!("actor fault event: {fault}");
        }
    }
}

/// Audible-minus-visual distance and wakeups over repeated desktop pauses.
#[derive(Debug, Default)]
struct PauseRun {
    /// After each resume, once playback has run for a while (audible minus visual, ms).
    lag_ms: Vec<f64>,
    /// Largest renderer clock position past the audible one, ms.
    max_ahead_ms: f64,
    /// Largest age of a running observation while paused, ms.
    max_running_age_ms: f64,
    /// Largest move of the picture while it is paused, ms.
    max_paused_move_ms: f64,
    /// Actor wakes during the last second of each pause.
    steady_wakes: Vec<u32>,
}

/// The manager pauses the picture, then the sound 1 ms later; the server goes
/// on playing for `stop_delay`. The actor waits as `run` does (`next_wait`).
fn pause_run(stop_delay: Duration, pauses: u64, pause: Duration, rate: u16) -> PauseRun {
    const STEP: Duration = Duration::from_millis(1);
    let play = Duration::from_millis(733);
    let mut rig = ClockRig::new();
    rig.sink.delay_stop(stop_delay);
    if rate != wlr_audio::tempo::RATE_ONE {
        rig.actor.command(Command::SetRate(rate)).unwrap();
    }
    let mut renderer = MediaClock::default();
    let mut picture = SourceClock::new(rig.base, ClockPolicy::GROUP).with_rate(
        wlr_control::protocol::PlaybackRate::from_hundredths(rate).expect("rate on the grid"),
    );
    let mut ordinal = 0;
    let mut run = PauseRun::default();
    let mut shown = Duration::ZERO;
    let (mut paused, mut sound_paused, mut frozen, mut wakes) = (false, false, None, 0);
    let mut next_tick = rig.base;
    let mut toggle_at = rig.base + play;
    let mut toggled_at = rig.base;
    let mut cycles = 0;
    let mut now = rig.base;
    let ms = |to: Duration, from: Duration| (to.as_secs_f64() - from.as_secs_f64()) * 1e3;
    loop {
        rig.sink.advance(now);
        let observed_ns = rig.domain.at(now).unwrap();
        if now == toggle_at {
            if !paused && cycles > 0 {
                let frame = saturating_frames(rig.sink.position());
                let audible = frame_time(rig.actor.path.handoff().unwrap().media_at(frame));
                run.lag_ms.push(ms(audible, shown));
                if cycles == pauses {
                    return run;
                }
            }
            let observed = renderer.sample(observed_ns).unwrap();
            paused = !paused;
            picture.hosted_elapsed(observed, paused);
            picture.set_paused(now, paused);
            if paused {
                frozen = None;
                toggle_at = now + pause;
            } else {
                run.steady_wakes.push(wakes);
                cycles += 1;
                // Vary the phase between the pause and the 50 ms publications.
                toggle_at = now + play + Duration::from_millis(cycles * 7 % 50);
            }
            wakes = 0;
            toggled_at = now;
        }
        if now.duration_since(rig.base).as_millis().is_multiple_of(5) {
            rig.sink.refresh(now);
        }
        rig.sink.set_now(now);
        // The sound hears of a change one step after the picture.
        let command = paused != sound_paused && now > toggled_at;
        if command {
            sound_paused = paused;
            rig.actor.command(Command::Pause(paused)).unwrap();
        }
        if command || now >= next_tick {
            top_up(&mut rig.actor, &mut ordinal);
            rig.actor.tick(now).unwrap();
            let mut pending = VecDeque::new();
            drain(&rig.socket, rig.identity, now, &mut pending);
            for (_, snapshot) in pending {
                renderer.apply(snapshot).unwrap();
            }
            next_tick = now + rig.actor.next_wait(now);
            if paused && toggle_at - now <= Duration::from_secs(1) {
                wakes += 1;
            }
        }
        let sample = renderer
            .sample_with_lead(observed_ns, Duration::ZERO)
            .unwrap();
        shown = picture.hosted_visual(sample);
        let frame = saturating_frames(rig.sink.position());
        let audible = frame_time(rig.actor.path.handoff().unwrap().media_at(frame));
        run.max_ahead_ms = run.max_ahead_ms.max(ms(sample.position, audible));
        if paused {
            run.max_paused_move_ms = run
                .max_paused_move_ms
                .max(ms(shown, *frozen.get_or_insert(shown)));
            if let Some(last) = rig.actor.active_clock.observation()
                && last.running
            {
                let age = (observed_ns.saturating_sub(last.at)) as f64 / 1e6;
                run.max_running_age_ms = run.max_running_age_ms.max(age);
            }
        }
        now += STEP;
    }
}

/// A server that plays on after the pause request must neither move the picture
/// away from the sound nor add up over many pauses, and the renderer must hear
/// of the stop at once instead of extrapolating a sound that is gone.
#[test]
fn repeated_pauses_keep_the_picture_with_the_sound() {
    const PAUSES: u64 = 20;
    for rate in [100, 200] {
        for stop_delay in [0, 10, 30, 80].map(Duration::from_millis) {
            // 20 ms ends before the slower servers have stopped at all.
            for pause in [20, 60, 400, 1_500].map(Duration::from_millis) {
                let run = pause_run(stop_delay, PAUSES, pause, rate);
                let case = format!("rate {rate}, stop after {stop_delay:?}, pause {pause:?}");
                assert_eq!(run.lag_ms.len() as u64, PAUSES);
                for (index, lag) in run.lag_ms.iter().enumerate() {
                    assert!(
                        lag.abs() <= 10.,
                        "{case}: the picture is {lag:.1} ms behind after {} pauses",
                        index + 1
                    );
                }
                assert!(
                    run.max_paused_move_ms <= 0.,
                    "{case}: the paused picture moved {:.1} ms",
                    run.max_paused_move_ms
                );
                assert!(
                    run.max_ahead_ms <= 10. * f64::from(rate) / 100.,
                    "{case}: the renderer clock ran {:.1} ms past the sound",
                    run.max_ahead_ms
                );
                assert!(
                    run.max_running_age_ms <= 60.,
                    "{case}: paused with a {:.1} ms old running clock",
                    run.max_running_age_ms
                );
                if pause > Duration::from_secs(1) {
                    assert!(
                        run.steady_wakes.iter().all(|wakes| *wakes <= 3),
                        "{case}: wakes in the last second of a pause {:?}",
                        run.steady_wakes
                    );
                }
            }
        }
    }
}

#[test]
fn a_pause_keeps_the_tick_until_the_stopped_sound_is_published() {
    let mut rig = ClockRig::new();
    let mut renderer = MediaClock::default();
    let mut ordinal = 0;
    let stop_delay = Duration::from_millis(80);
    rig.sink.delay_stop(stop_delay);
    let mut now = rig.base;
    while now < rig.base + Duration::from_millis(500) {
        rig.service(now, &mut ordinal, &mut renderer);
        now += TICK;
    }
    let paused_at = now;
    rig.sink.set_now(now);
    rig.actor.command(Command::Pause(true)).unwrap();
    rig.service(now, &mut ordinal, &mut renderer);
    assert!(!rig.actor.active_clock.observation().unwrap().running);
    while rig.actor.next_wait(now) == TICK {
        now += TICK;
        assert!(now <= paused_at + stop_delay + 2 * SERVICE_BOUND);
        rig.service(now, &mut ordinal, &mut renderer);
    }
    assert!(now >= paused_at + stop_delay);
    // The renderer holds the position where the sound stopped.
    let stopped = renderer.sample(rig.domain.at(now).unwrap()).unwrap();
    assert!(stopped.abs_diff(rig.sink.position()) <= frame_time(1));
    // A repeated pause changes nothing; a resume is heard on the next tick.
    rig.actor.command(Command::Pause(true)).unwrap();
    assert!(rig.actor.next_wait(now) > SERVICE_BOUND);
    rig.sink.set_now(now);
    rig.actor.command(Command::Pause(false)).unwrap();
    assert_eq!(rig.actor.next_wait(now), TICK);
    now += TICK;
    rig.service(now, &mut ordinal, &mut renderer);
    assert!(rig.actor.active_clock.observation().unwrap().running);
}

#[test]
fn a_pause_before_the_first_sound_settles_without_a_clock() {
    let mut rig = ClockRig::new();
    let mut renderer = MediaClock::default();
    let mut ordinal = 0;
    let mut now = rig.base;
    rig.actor.command(Command::Pause(true)).unwrap();
    for _ in 0..30 {
        rig.service(now, &mut ordinal, &mut renderer);
        now += TICK;
    }
    assert!(rig.actor.next_wait(now) > SERVICE_BOUND);
    assert!(!rig.sink.started());
}

#[test]
fn a_pause_of_degraded_sound_stops_the_renderer_clock_at_once() {
    let mut rig = ClockRig::new();
    let mut renderer = MediaClock::default();
    let mut ordinal = 0;
    let mut now = rig.base;
    while now < rig.base + Duration::from_millis(500) {
        rig.service(now, &mut ordinal, &mut renderer);
        now += TICK;
    }
    let frame = rig.actor.active_clock.observation().unwrap().frame;
    let started = rig.actor.path.started_mut().unwrap();
    started.native = None;
    started.episode = Some(Episode {
        reason: DegradeReason::BackendUnavailable,
        since: now,
        attempt: 1,
        wall: Wall {
            frame,
            at: now,
            running: true,
        },
        phase: Phase::Backoff {
            until: now + Duration::from_secs(10),
        },
        failures: VecDeque::new(),
    });
    rig.actor.clock_at = None;
    rig.service(now, &mut ordinal, &mut renderer);
    now += TICK;
    rig.actor.command(Command::Pause(true)).unwrap();
    rig.service(now, &mut ordinal, &mut renderer);
    let frozen = renderer.sample(rig.domain.at(now).unwrap()).unwrap();
    assert!(rig.actor.next_wait(now) > SERVICE_BOUND);
    let later = now + Duration::from_millis(450);
    assert_eq!(
        renderer.sample(rig.domain.at(later).unwrap()).unwrap(),
        frozen,
        "the paused wall clock does not run in the renderer"
    );
}

#[test]
fn paused_wait_keeps_tick_while_work_is_pending() {
    let gain = Gain::new(1., false).unwrap();
    let mut rig = HandoffRig::new(gain);
    rig.actor.command(Command::Pause(true)).unwrap();
    for _ in 0..=SERVICE_BOUND.as_millis() / TICK.as_millis() {
        rig.tick(true);
    }
    let idle_wait = rig.actor.next_wait(rig.now);
    // A continuation can only be prepared while playing.
    rig.actor.command(Command::Pause(false)).unwrap();
    let _candidate_clock = rig.prepare(2, continuation_recipe("text-unicode"), gain);
    assert!(rig.actor.candidate.is_some());
    rig.actor.command(Command::Pause(true)).unwrap();
    assert_eq!(rig.actor.next_wait(rig.now), TICK);
    assert!(idle_wait > TICK, "the idle actor can sleep longer");
}

#[test]
fn paused_wait_respects_the_backoff_deadline() {
    let mut rig = ClockRig::new();
    let now = rig.base;
    rig.actor.command(Command::Pause(true)).unwrap();
    rig.actor.pause = Pause::Settled;
    rig.actor.clock_at = Some(now);
    let until = now + Duration::from_millis(250);
    let started = rig.actor.path.started_mut().unwrap();
    started.native = None;
    started.episode = Some(Episode {
        reason: DegradeReason::BackendUnavailable,
        since: now,
        attempt: 1,
        wall: Wall {
            frame: 0,
            at: now,
            running: false,
        },
        phase: Phase::Backoff { until },
        failures: VecDeque::new(),
    });
    assert_eq!(rig.actor.next_wait(now), until - now);
    assert_eq!(rig.actor.next_wait(until - TICK / 2), TICK / 2);
    assert_eq!(rig.actor.next_wait(until), Duration::ZERO);
}

/// Keeps the CPU reserve at `target` frames: a producer that is only just in
/// time, so withholding it starves the native stream within one lead.
fn top_up_to(actor: &mut Running, ordinal: &mut u64, target: usize) {
    let reserve = actor
        .path
        .handoff_mut()
        .expect("active handoff")
        .active_mut();
    while reserve.frames() < target && reserve.has_credit() {
        let admitted = reserve
            .admit(wlr_video::ScenePcmBlock {
                epoch: 1,
                ordinal: *ordinal,
                first_media_frame: *ordinal * BLOCK as u64,
                samples: vec![0.25; BLOCK * 2],
            })
            .expect("simulated producer PCM");
        assert!(matches!(admitted, Admission::Accepted));
        *ordinal += 1;
    }
}

struct UnderrunRun {
    fault: Option<String>,
    fault_at: Option<Duration>,
    underruns: u64,
    audible: Duration,
    visual: Duration,
    /// Largest visual-minus-audible excess observed by the renderer.
    max_ahead: Duration,
    /// (window start, visual advance across the window) per starvation.
    held: Vec<(Duration, Duration)>,
}

/// The production actor on simulated time against a sink with the `Hold`
/// underrun contract. The producer is withheld in `starve` windows
/// (milliseconds since the native start); the first timing reply arrives only
/// `evidence_after` after the start (a slow first server timing).
fn underrun_run(evidence_after: Duration, starve: &[(u64, u64)], total: Duration) -> UnderrunRun {
    underrun_run_frozen(evidence_after, starve, None, total)
}

/// As [`underrun_run`], plus an optional system-wide freeze `(ms since the
/// native start, length)`: nothing runs, the sink consumes nothing and no
/// timing reply arrives, then everything continues.
fn underrun_run_frozen(
    evidence_after: Duration,
    starve: &[(u64, u64)],
    freeze: Option<(u64, Duration)>,
    total: Duration,
) -> UnderrunRun {
    let mut pending_freeze = freeze;
    let base = Instant::now();
    let key = SourceKey::new(1, 1).unwrap();
    let identity = Identity::new(1, TOKEN).unwrap();
    let (active_clock, socket) = Writer::pair(identity).unwrap();
    socket.set_nonblocking(true).unwrap();
    let sink = SimulatedOutput::new(base).unwrap();
    let output =
        AudioOutput::open_simulated(&sink, super::super::NATIVE_BUFFER, UNDERRUN_POLICY).unwrap();
    let generation = NonZeroU64::new(output.snapshot().generation).unwrap();
    let (active, release) = Worker::cpu_held(key);
    let (events, event_receiver) = mpsc::sync_channel(64);
    let domain = || Domain::from_bracket(base, 1_000_000_000_000, base).unwrap();
    let renderer_domain = domain();
    let mut actor = Running {
        initial: key,
        initial_presented: true,
        initial_ready: true,
        standing_since: None,
        active,
        candidate: None,
        retired: Vec::new(),
        path: Path::Started(Box::new(Started {
            handoff: Handoff::new(
                generation,
                Reserve::new(key, Gain::new(1., false).unwrap(), RESERVE_CAP_FRAMES).unwrap(),
            ),
            native: Some(output),
            episode: None,
        })),
        group: crate::audio::GroupClient::cpu_held(),
        sink: None,
        started: false,
        pause: Pause::Off,
        stopped: false,
        fault: None,
        clock_at: None,
        cut_deadline: None,
        retirement_requested: None,
        cancelling: None,
        last_cancelled: None,
        finish: None,
        active_request: key.request,
        active_clock,
        stall: Stall::default(),
        clock_domain: domain(),
        events: Events {
            sender: events,
            wake: crate::wake::Waker::new().unwrap(),
        },
        sound: SoundHub::default(),
        recovery: Recovery::simulated(Vec::new()),
        rate: RateControl::default(),
    };
    let _gate = Gate(release);

    let mut ordinal = 0_u64;
    let mut renderer = MediaClock::default();
    let mut pending = VecDeque::new();
    let mut run = UnderrunRun {
        fault: None,
        fault_at: None,
        underruns: 0,
        audible: Duration::ZERO,
        visual: Duration::ZERO,
        max_ahead: Duration::ZERO,
        held: Vec::new(),
    };
    let mut window_visual: Option<(Duration, Duration)> = None;
    let mut started_at: Option<Duration> = None;
    let mut next_tick = Duration::ZERO;
    let mut next_native = Duration::from_millis(3);
    let mut next_reader = READER_PHASE;
    let mut next_sample = Duration::ZERO;
    let mut t = Duration::ZERO;
    while t <= total && run.fault.is_none() {
        if let Some((from, gap)) = pending_freeze
            && started_at.is_some_and(|at| t >= at + Duration::from_millis(from))
        {
            sink.freeze(base + t, gap);
            t += gap;
            pending_freeze = None;
        }
        let now = base + t;
        let since_start = started_at.map(|at| t - at);
        let starving = since_start.is_some_and(|s| {
            let ms = s.as_millis() as u64;
            starve.iter().any(|(from, to)| (*from..*to).contains(&ms))
        });
        if t >= next_native {
            sink.refresh(now);
            next_native = t + Duration::from_millis(7);
        }
        if t >= next_tick {
            top_up_to(
                &mut actor,
                &mut ordinal,
                if starving { 0 } else { 2 * BLOCK },
            );
            sink.set_now(now);
            if let Err(error) = actor.tick(now).and_then(|()| actor.reap_retired()) {
                run.fault = Some(format!("{error:#}"));
                run.fault_at = since_start;
            }
            while let Ok(event) = event_receiver.try_recv() {
                if let Event::Fault(fault) = event {
                    run.fault.get_or_insert(fault);
                    run.fault_at = run.fault_at.or(since_start);
                }
            }
            if actor.started && started_at.is_none() {
                started_at = Some(t);
                sink.delay_timing_until(now + evidence_after);
            }
            drain(&socket, identity, now, &mut pending);
            next_tick = t + TICK;
        }
        if t >= next_reader {
            while pending.front().is_some_and(|(at, _)| *at <= now) {
                let (_, snapshot) = pending.pop_front().unwrap();
                renderer
                    .apply(snapshot)
                    .expect("renderer accepts publication");
            }
            next_reader += READER_WAKE;
        }
        if t >= next_sample {
            let sampled = renderer
                .sample(renderer_domain.at(now).unwrap())
                .unwrap_or_else(|error| panic!("renderer clock fault at {t:?}: {error:#}"));
            assert!(sampled >= run.visual, "visual time went backwards at {t:?}");
            run.visual = sampled;
            sink.advance(now);
            run.max_ahead = run.max_ahead.max(sampled.saturating_sub(sink.position()));
            match (starving, window_visual) {
                (true, None) => window_visual = Some((since_start.unwrap(), sampled)),
                (false, Some((from, before))) => {
                    run.held.push((from, sampled - before));
                    window_visual = None;
                }
                _ => {}
            }
            next_sample += SAMPLE_EVERY;
        }
        t += STEP;
    }
    sink.advance(base + t.min(total));
    run.underruns = sink.underruns();
    run.audible = sink.position();
    eprintln!(
        "underrun-sim evidence_after={evidence_after:?} starve={starve:?} freeze={freeze:?} fault={:?} at={:?} \
         underruns={} audible={:?} visual={:?} max_ahead={:?} held={:?}",
        run.fault, run.fault_at, run.underruns, run.audible, run.visual, run.max_ahead, run.held
    );
    run
}

/// Release-B live failure (decision `audio/underrun-holds-clock`): the server ran dry ~80 ms after the
/// native start and the actor retired the stream. Here the producer is
/// withheld at the start and mid-play, and the first server timing reply is
/// a second late, so the actor cannot measure the lead from the audible
/// position. Every underrun must be silence with a held clock, then a resume
/// as soon as PCM exists again (not when timing finally arrives).
#[test]
fn startup_and_mid_play_underruns_hold_the_clock_and_recover() {
    let run = underrun_run(
        Duration::from_secs(1),
        &[(0, 300), (2_000, 2_300)],
        Duration::from_secs(4),
    );
    assert!(run.fault.is_none(), "{:?}", run.fault);
    assert!(run.underruns >= 2, "{} underruns", run.underruns);
    // Never ahead of the actually audible position by more than one
    // publication period of extrapolation (renderer contract, decision `manager/renderer-freshness-from-contract`).
    assert!(
        run.max_ahead <= 2 * SERVICE_BOUND,
        "visual ran {:?} ahead of audio",
        run.max_ahead
    );
    // Across each 300 ms starvation the clock advanced at most by what was
    // still queued natively (one 100 ms lead) plus one publication period.
    assert_eq!(run.held.len(), 2, "{:?}", run.held);
    for (from, advance) in &run.held {
        assert!(
            *advance <= MAX_OUTPUT_LEAD + SERVICE_BOUND,
            "clock ran {advance:?} during the starvation at {from:?}"
        );
    }
    // Audio resumed right after each starvation: of ~3.9 s since the native
    // start only the two dry spells (~2 x 200 ms) are missing. Waiting for the
    // late timing reply instead would lose another ~0.7 s.
    assert!(
        run.audible >= Duration::from_millis(3_350),
        "{:?}",
        run.audible
    );
    assert!(
        run.visual.abs_diff(run.audible) <= Duration::from_millis(20),
        "visual {:?} vs audible {:?}",
        run.visual,
        run.audible
    );
}

/// Live start underrun (decision `audio/underrun-holds-clock`, release C): the stream is running but
/// the server's first timing reply is late. Without audible-position evidence
/// the actor must keep feeding against what it has written, not stop: a
/// producer that keeps up never lets the server run dry on start.
#[test]
fn late_first_timing_on_start_never_starves_the_server() {
    for late in [50, 150, 300, 1_000] {
        let run = underrun_run(Duration::from_millis(late), &[], Duration::from_secs(2));
        assert!(
            run.fault.is_none(),
            "first timing +{late} ms: {:?}",
            run.fault
        );
        assert_eq!(run.underruns, 0, "first timing +{late} ms");
        assert!(
            run.max_ahead <= 2 * SERVICE_BOUND,
            "first timing +{late} ms: visual ran {:?} ahead of audio",
            run.max_ahead
        );
    }
}

/// A system-wide stall (seen live: 500 ms) while running is a held clock with
/// a warning, on start and in the middle, not `SuspendGap`, up to just under
/// the two-second bound. Past it the stream resyncs (`wlr-audio` sim and
/// playback tests) and the renderer itself has lost the clock.
#[test]
fn a_dispatch_gap_holds_the_clock_under_its_bound() {
    for (at, gap) in [(20, 700), (2_000, 700), (1_000, 1_900)] {
        let run = underrun_run_frozen(
            Duration::ZERO,
            &[],
            Some((at, Duration::from_millis(gap))),
            Duration::from_secs(4),
        );
        assert!(
            run.fault.is_none(),
            "{gap} ms gap at {at} ms: {:?}",
            run.fault
        );
        assert!(
            run.max_ahead <= 2 * SERVICE_BOUND,
            "{gap} ms gap at {at} ms: visual ran {:?} ahead of audio",
            run.max_ahead
        );
        // Audio resumed after the gap: only the freeze itself is missing.
        assert!(
            run.audible >= Duration::from_millis(3_800 - gap),
            "{gap} ms gap at {at} ms: audible {:?}",
            run.audible
        );
    }
}
