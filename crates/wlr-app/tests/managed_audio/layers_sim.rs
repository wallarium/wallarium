//! The production output actor (`Running::tick`) with the layer mixer on a
//! simulated sink and injected time: the feeder runs on synthetic tracks, the
//! test plays the renderer end of the clock socket (script states in, clock
//! and end reports out) and inspects the PCM the sink accepted. No sleeps,
//! no device, no FFmpeg; every run is identical.
use super::super::{
    clock::Domain,
    feeder::{Feeder, LayerSpec, Mode, Track, TrackPoll},
    ipc::{Identity, MAX_PACKET, Snapshot},
    mixer::{LayerId, Mixer, RAMP_FRAMES},
    sound_ipc::{self, LayerUpdate},
};
use super::*;
use std::os::unix::net::UnixDatagram;
use wlr_audio::SimulatedOutput;
use wlr_script::{SoundPlayState, SoundState};

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
const STEP: Duration = Duration::from_millis(1);

/// `frames` frames of `base + step * frame` on both channels, in 480-frame blocks.
#[derive(Debug)]
struct Synth {
    base: f32,
    step: f32,
    frames: usize,
    at: usize,
}

fn synth(base: f32, step: f32, frames: usize) -> Synth {
    Synth {
        base,
        step,
        frames,
        at: 0,
    }
}

impl Synth {
    fn value(&self, frame: usize) -> f32 {
        self.base + self.step * frame as f32
    }
}

impl Track for Synth {
    fn poll(&mut self) -> Result<TrackPoll> {
        if self.at == self.frames {
            return Ok(TrackPoll::Eof);
        }
        let end = (self.at + BLOCK).min(self.frames);
        let block = (self.at..end)
            .flat_map(|frame| [self.value(frame); 2])
            .collect();
        self.at = end;
        Ok(TrackPoll::Block(block))
    }
    fn restart(&mut self) -> Result<()> {
        self.at = 0;
        Ok(())
    }
    fn respawn(&self) -> Result<Self> {
        Ok(synth(self.base, self.step, self.frames))
    }
    fn poll_stop(&mut self) -> Result<bool> {
        Ok(true)
    }
}

fn spec(id: u64, tracks: Vec<Synth>, mode: Mode, volume: f32, silent: bool) -> LayerSpec<Synth> {
    LayerSpec {
        id: LayerId(id),
        tracks,
        mode,
        volume,
        start_silent: silent,
    }
}

/// Releases the held producer before the actor's emergency join on unwind.
struct Gate(SyncSender<()>);
impl Drop for Gate {
    fn drop(&mut self) {
        let _ = self.0.try_send(());
    }
}

/// Fields drop in declaration order: the gate first, so the held producer
/// thread is released before the actor's `Worker` joins it.
struct Harness {
    gate: Gate,
    base: Instant,
    t: Duration,
    sink: SimulatedOutput,
    actor: Running,
    feeder: Option<Feeder<Synth>>,
    renderer: UnixDatagram,
    identity: Identity,
    /// Every clock observation (`frame`, `running`) the renderer received.
    clock: Vec<(u64, bool)>,
    ended: Vec<Vec<(u64, u32)>>,
    events: Receiver<Event>,
    /// The timeline producer withholds PCM (a stall).
    starving: bool,
    /// Layers of the producer a restart spawns; the test plays that producer.
    respawn: Option<fn() -> Vec<LayerSpec<Synth>>>,
    /// The sink a restarted stream opens on.
    restarted: Option<SimulatedOutput>,
}

/// Wall-clock bound of one simulated run: the loop never sleeps, so a run
/// this slow is a livelock, reported instead of holding the test slot.
const WALL_BOUND: Duration = Duration::from_secs(30);

impl Harness {
    fn new(layers: Option<Vec<LayerSpec<Synth>>>) -> Self {
        Self::resumed(layers, super::super::Resume::default())
    }

    /// The actor of a source shown again where `resume` says it stood.
    fn resumed(layers: Option<Vec<LayerSpec<Synth>>>, resume: super::super::Resume) -> Self {
        let base = Instant::now();
        let key = SourceKey::new(1, 1).unwrap().starting_at(resume.position);
        let identity = Identity::new(1, TOKEN).unwrap();
        let (active_clock, renderer) = Writer::pair(identity).unwrap();
        renderer.set_nonblocking(true).unwrap();
        let sink = SimulatedOutput::new(base).unwrap();
        sink.capture();
        let output =
            AudioOutput::open_simulated(&sink, super::super::NATIVE_BUFFER, UNDERRUN_POLICY)
                .unwrap();
        let generation = NonZeroU64::new(output.snapshot().generation).unwrap();
        let (active, release) = Worker::cpu_held(key);
        let (events, event_receiver) = mpsc::sync_channel(64);
        let mut reserve = source_reserve(
            key,
            Gain::new(1., false).unwrap(),
            wlr_audio::tempo::RATE_ONE,
            resume.layers,
        )
        .unwrap();
        let feeder = match layers {
            Some(layers) => {
                let (mut feeder, setup) = Feeder::new(layers, 11).unwrap();
                reserve.attach_layers(setup);
                // As in production: the producer worker keeps pumping while the
                // timeline prefix fills and the stream opens, so every voice
                // channel is full (VOICE_CHUNKS, ~240 ms) before the first mix,
                // more than the 150 ms start lead mixed up front (decision `audio/startup-underrun-low-headroom`).
                while feeder.pump().unwrap() {}
                Some(feeder)
            }
            None => {
                reserve.settle_layers();
                None
            }
        };
        let actor = Running {
            initial: key,
            initial_presented: true,
            initial_ready: true,
            standing_since: None,
            active,
            candidate: None,
            retired: Vec::new(),
            path: Path::Started(Box::new(Started {
                handoff: Handoff::new(generation, reserve),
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
            clock_domain: Domain::from_bracket(base, 1_000_000_000_000, base).unwrap(),
            events: Events {
                sender: events,
                wake: crate::wake::Waker::new().unwrap(),
            },
            sound: SoundHub::default(),
            recovery: Recovery::simulated(Vec::new()),
            rate: RateControl::default(),
        };
        Self {
            gate: Gate(release),
            base,
            t: Duration::ZERO,
            sink,
            actor,
            feeder,
            renderer,
            identity,
            clock: Vec::new(),
            ended: Vec::new(),
            events: event_receiver,
            starving: false,
            respawn: None,
            restarted: None,
        }
    }

    /// A stall may restart the producer (decision `audio/stall-degradation-wallclock`): the
    /// restarted stream opens on the returned sink and `layers` are the
    /// restarted producer's.
    fn restartable(&mut self, layers: fn() -> Vec<LayerSpec<Synth>>) -> SimulatedOutput {
        let sink = SimulatedOutput::new(self.base).unwrap();
        sink.capture();
        self.actor.recovery = Recovery::simulated(vec![Ok(sink.clone())]);
        self.respawn = Some(layers);
        self.restarted = Some(sink.clone());
        // A restart retires the held worker; its join must not wait for the test's end.
        let _ = self.gate.0.try_send(());
        sink
    }

    /// The timeline producer: silence in layers mode, `value` on the mixed path.
    fn top_up(&mut self, value: f32) {
        if self.starving {
            return;
        }
        let reserve = self.actor.path.active_mut();
        while reserve.has_credit() {
            let (ordinal, first_media_frame) = reserve.cursor();
            let admitted = reserve
                .admit(wlr_video::ScenePcmBlock {
                    epoch: 1,
                    ordinal,
                    first_media_frame,
                    samples: vec![value; BLOCK * 2],
                })
                .unwrap();
            assert!(matches!(admitted, Admission::Accepted));
        }
    }

    /// The restarted producer reports its layers, as `ProducerEvent::Layers` does.
    fn attach_restarted_layers(&mut self) {
        let Some(layers) = self.respawn else {
            return;
        };
        let reserve = self.actor.path.active_mut();
        if reserve.mixer().is_some() {
            return;
        }
        let (mut feeder, setup) = Feeder::new(layers(), 11).unwrap();
        reserve.attach_layers(setup);
        while feeder.pump().unwrap() {}
        self.feeder = Some(feeder);
    }

    fn run_until(&mut self, until: Duration, timeline: f32) {
        let wall = Instant::now();
        while self.t < until {
            assert!(
                wall.elapsed() < WALL_BOUND,
                "simulated run stuck at {:?} after {WALL_BOUND:?} of wall time",
                self.t
            );
            let now = self.base + self.t;
            for sink in std::iter::once(&self.sink).chain(&self.restarted) {
                sink.set_now(now);
                if self.t.as_millis().is_multiple_of(5) {
                    sink.refresh(now);
                }
            }
            if let Some(feeder) = &mut self.feeder {
                feeder.pump().unwrap();
            }
            self.top_up(timeline);
            if let Err(error) = self.actor.tick(now) {
                panic!("actor fault at {:?}: {error:#}", self.t);
            }
            assert!(self.actor.fault.is_none(), "{:?}", self.actor.fault);
            self.attach_restarted_layers();
            while let Ok(event) = self.events.try_recv() {
                if let Event::Fault(fault) = event {
                    panic!("actor fault event at {:?}: {fault}", self.t);
                }
            }
            self.receive();
            self.t += STEP;
        }
        for sink in std::iter::once(&self.sink).chain(&self.restarted) {
            sink.advance(self.base + self.t);
        }
    }

    fn receive(&mut self) {
        let mut bytes = [0_u8; MAX_PACKET + 1];
        // Nonblocking socket: the loop ends at WouldBlock; bounded anyway.
        for _ in 0..1_024 {
            let Ok(count) = self.renderer.recv(&mut bytes) else {
                return;
            };
            let bytes = &bytes[..count];
            if let Some(ended) = sound_ipc::parse_ended(bytes, self.identity).unwrap() {
                self.ended.push(ended);
                continue;
            }
            let snapshot = Snapshot::parse(bytes, self.identity).unwrap();
            if let Some(clock) = snapshot.clock {
                self.clock.push((clock.frame, clock.running));
            }
        }
    }

    /// The renderer's script reached `state` for `layer`.
    fn script(&mut self, layer: u64, state: SoundPlayState, volume: f64, starts: u32) {
        let update = LayerUpdate {
            layer,
            state: SoundState {
                state,
                volume,
                starts,
            },
        };
        let bytes = sound_ipc::encode_update(self.identity, &update).unwrap();
        self.renderer.send(&bytes).unwrap();
    }

    /// Left channel of every frame the sink accepted.
    fn left(&self) -> Vec<f32> {
        self.sink
            .take_captured()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|frame| {
                assert_eq!(frame[0], frame[1], "channels stay paired");
                frame[0]
            })
            .collect()
    }
}

#[test]
fn two_layers_are_mixed_into_one_stream_with_their_volumes() {
    let mut rig = Harness::new(Some(vec![
        spec(1, vec![synth(0.25, 0., 4_800)], Mode::Loop, 1., false),
        spec(2, vec![synth(0.125, 0., 4_800)], Mode::Loop, 2., false),
    ]));
    rig.run_until(Duration::from_secs(2), 0.);
    let left = rig.left();
    assert!(left.len() > 48_000);
    let wrong = left.iter().position(|sample| *sample != 0.5);
    assert!(
        wrong.is_none(),
        "0.25 + 2 × 0.125; frame {wrong:?} of {} is {:?}, starved {:?}",
        left.len(),
        wrong.map(|at| &left[at..(at + 8).min(left.len())]),
        rig.actor
            .path
            .handoff()
            .and_then(|handoff| handoff.active().mixer().map(Mixer::stats)),
    );
    assert_eq!(rig.sink.underruns(), 0);
    assert!(rig.sink.position() > Duration::from_millis(1_800));
}

#[test]
fn a_loop_crosses_its_track_boundaries_without_a_gap() {
    let first = synth(0., 1e-5, 7_000);
    let second = synth(0.5, -1e-5, 3_000);
    let expected: Vec<f32> = (0..7_000)
        .map(|frame| first.value(frame))
        .chain((0..3_000).map(|frame| second.value(frame)))
        .collect();
    let mut rig = Harness::new(Some(vec![spec(
        1,
        vec![first, second],
        Mode::Loop,
        1.,
        false,
    )]));
    rig.run_until(Duration::from_secs(2), 0.);
    let left = rig.left();
    assert!(left.len() > 4 * expected.len());
    for (frame, sample) in left.iter().enumerate() {
        assert_eq!(*sample, expected[frame % expected.len()], "frame {frame}");
    }
    assert_eq!(rig.sink.underruns(), 0);
}

#[test]
fn stop_fades_out_and_play_restarts_the_track_from_its_start() {
    let mut rig = Harness::new(Some(vec![spec(
        9,
        vec![synth(0.1, 1e-5, 48_000)],
        Mode::Loop,
        1.,
        false,
    )]));
    rig.run_until(Duration::from_millis(500), 0.);
    rig.script(9, SoundPlayState::Stopped, 1., 0);
    rig.run_until(Duration::from_millis(1_000), 0.);
    rig.script(9, SoundPlayState::Playing, 1., 1);
    rig.run_until(Duration::from_millis(1_500), 0.);
    let left = rig.left();
    let ramp = RAMP_FRAMES as usize;
    // Playing: the counter from the track start.
    let stop = left
        .iter()
        .enumerate()
        .position(|(frame, sample)| *sample != 0.1 + 1e-5 * frame as f32)
        .expect("stop takes effect");
    assert!(stop > 20_000, "stop arrived at ~500 ms, heard at {stop}");
    // A fade of RAMP frames, monotone, to silence.
    let fade = &left[stop..stop + ramp];
    assert!(fade.windows(2).all(|pair| pair[1] < pair[0]));
    assert!(
        fade[ramp - 1].abs() < 1e-6,
        "stop at {stop}: fade tail {:?}, after {:?}",
        &fade[ramp - 3..],
        &left[stop + ramp..stop + ramp + 3]
    );
    let restart = stop
        + ramp
        + left[stop + ramp..]
            .iter()
            .position(|sample| *sample != 0.)
            .expect("play takes effect");
    assert!(restart > stop + 20_000, "silent while stopped");
    // Fade-in, then the track from its first frame: a restart, not a resume.
    let rising = &left[restart..restart + ramp];
    assert!(rising.windows(2).all(|pair| pair[1] > pair[0]));
    for offset in ramp..ramp + 1_000 {
        let expected = 0.1 + 1e-5 * offset as f32;
        assert!(
            (left[restart + offset] - expected).abs() < 1e-6,
            "offset {offset}: {} vs {expected}",
            left[restart + offset]
        );
    }
    assert_eq!(rig.sink.underruns(), 0);
}

#[test]
fn set_volume_is_smoothed_over_the_ramp() {
    let mut rig = Harness::new(Some(vec![spec(
        4,
        vec![synth(0.5, 0., 48_000)],
        Mode::Loop,
        1.,
        false,
    )]));
    rig.run_until(Duration::from_millis(300), 0.);
    rig.script(4, SoundPlayState::Playing, 0.25, 0);
    rig.run_until(Duration::from_millis(600), 0.);
    let left = rig.left();
    let from = left.iter().position(|sample| *sample != 0.5).unwrap();
    let ramp = RAMP_FRAMES as usize;
    let transition = &left[from..from + ramp];
    let step = 0.375 / RAMP_FRAMES as f32;
    assert!(
        transition
            .windows(2)
            .all(|pair| (pair[0] - pair[1] - step).abs() < 1e-6),
        "linear, no jump"
    );
    assert!(
        left[from + ramp - 1..]
            .iter()
            .all(|sample| (sample - 0.125).abs() < 1e-6)
    );
}

#[test]
fn stopped_layers_write_silence_and_the_clock_runs_without_underrun() {
    let mut rig = Harness::new(Some(vec![
        spec(1, vec![synth(0.25, 0., 4_800)], Mode::Loop, 1., true),
        spec(2, vec![synth(0.25, 0., 4_800)], Mode::Single, 1., true),
    ]));
    rig.run_until(Duration::from_secs(3), 0.);
    let left = rig.left();
    assert!(left.len() > 3 * 46_000);
    assert!(left.iter().all(|sample| *sample == 0.));
    assert_eq!(rig.sink.underruns(), 0, "silence is not an underrun");
    assert!(rig.sink.position() > Duration::from_millis(2_800));
    let (frame, running) = *rig.clock.last().expect("clock published");
    assert!(running, "the media clock runs");
    assert!(frame > 2 * 48_000, "clock at frame {frame}");
}

#[test]
fn a_single_layer_reports_its_natural_end_with_the_start_number() {
    let mut rig = Harness::new(Some(vec![spec(
        178,
        vec![synth(0.25, 0., 9_600)],
        Mode::Single,
        1.,
        true,
    )]));
    rig.run_until(Duration::from_millis(200), 0.);
    assert!(rig.ended.is_empty());
    rig.script(178, SoundPlayState::Playing, 1., 1);
    rig.run_until(Duration::from_millis(800), 0.);
    let left = rig.left();
    let played = left.iter().filter(|sample| **sample != 0.).count();
    assert_eq!(played, 9_600, "the track once, then silence");
    assert_eq!(rig.ended.last().expect("end report"), &[(178, 1)]);
    // Ended plays are re-sent periodically while the renderer may miss one.
    let reports = rig.ended.len();
    rig.run_until(Duration::from_millis(1_400), 0.);
    assert!(rig.ended.len() > reports);
}

#[test]
fn the_mixed_path_is_one_voice_and_passes_through_unchanged() {
    let mut rig = Harness::new(None);
    rig.run_until(Duration::from_secs(1), 0.25);
    let left = rig.left();
    assert!(left.len() > 40_000);
    assert!(left.iter().all(|sample| *sample == 0.25));
    // Script control of a mixed source is ignored, never fatal.
    rig.script(1, SoundPlayState::Stopped, 1., 0);
    rig.run_until(Duration::from_millis(1_200), 0.25);
    assert!(rig.left().iter().all(|sample| *sample == 0.25));
}

/// Loop layer `1` is a counter, its value is its playlist position; single
/// layer `2` is a 100 ms intro at 0.5.
fn intro_and_counter() -> Vec<LayerSpec<Synth>> {
    vec![
        spec(1, vec![synth(0., 1e-6, 480_000)], Mode::Loop, 1., false),
        spec(2, vec![synth(0.5, 0., 4_800)], Mode::Single, 1., false),
    ]
}

/// A stall long enough to restart the producer (decision `audio/stall-degradation-wallclock`):
/// the single that already ended stays silent, the loop goes on from its
/// position at the picture's time instead of its start, and the end report survives.
#[test]
fn a_restart_keeps_an_ended_single_silent_and_the_loop_position() {
    let mut rig = Harness::new(Some(intro_and_counter()));
    let restarted = rig.restartable(intro_and_counter);
    rig.run_until(Duration::from_millis(1_000), 0.);
    let before = rig.left();
    assert!(
        before[..4_800].iter().all(|sample| *sample >= 0.5),
        "the intro plays once at the start"
    );
    assert!(before[4_800..].iter().all(|sample| *sample < 0.45));
    assert!(
        before.len() > 40_000,
        "{} frames before the stall",
        before.len()
    );
    // The ~2.4 s reserve plays out, the hold lasts 0.5 s, then the restart.
    rig.starving = true;
    rig.run_until(Duration::from_millis(5_000), 0.);
    assert!(rig.actor.path.degraded(), "the stall degraded");
    rig.starving = false;
    rig.run_until(Duration::from_millis(6_500), 0.);
    assert!(!rig.actor.path.degraded(), "recovered");
    // Logical frame of the restarted stream's first frame.
    let base = rig.actor.path.handoff().unwrap().native_base() as f32;
    assert!(base > 4. * 48_000., "restarted at frame {base}");
    let after = restarted.take_captured();
    let after: Vec<f32> = after
        .as_chunks::<2>()
        .0
        .iter()
        .map(|frame| frame[0])
        .collect();
    assert!(
        after.len() > 20_000,
        "{} frames after the restart",
        after.len()
    );
    let replayed = after.iter().position(|sample| *sample >= 0.45);
    assert!(
        replayed.is_none(),
        "the ended single played again at {replayed:?}"
    );
    // The loop goes on from the picture's position at the reopen, not from
    // its start nor from where it was heard last: the stall ran it forward.
    // Its decode to that position starts at the reopen, so the voice joins
    // silent for the start lead and then fades in at the reopen's frame.
    let start = after
        .iter()
        .position(|sample| *sample != 0.)
        .expect("the loop plays");
    let ramp = RAMP_FRAMES as usize;
    let at = start + ramp;
    let resumed = after[at] / 1e-6 - ramp as f32;
    assert!(
        (resumed - base).abs() <= BLOCK as f32,
        "the loop resumed at frame {resumed}, the stream reopened at logical frame {base}"
    );
    assert!(start < 24_000, "the loop joined {start} frames late");
    for offset in at..at + 1_000 {
        let step = after[offset + 1] - after[offset];
        assert!((step - 1e-6).abs() < 1e-7, "frame {offset}: step {step}");
    }
    assert_eq!(rig.ended.last().expect("end report"), &[(2, 0)]);
}

/// A parked scene shown again gets a new actor: its sound starts at the
/// picture's media time, the ended single stays silent, the loop goes on from
/// the picture's position and the old end is still the last one reported.
#[test]
fn a_new_actor_resumes_the_layers_where_the_picture_stands() {
    let mut parked = Harness::new(Some(intro_and_counter()));
    parked.run_until(Duration::from_millis(1_000), 0.);
    let layers = parked.actor.path.active().carried_layers();
    assert!(layers.is_some());
    // The picture ran on without sound while its successor launched, or it
    // stands behind the PCM already mixed for the device.
    for stood in [1_300, 950] {
        let resume = super::super::Resume {
            position: Duration::from_millis(stood),
            layers: layers.clone(),
        };
        let mut shown = Harness::resumed(Some(intro_and_counter()), resume);
        shown.run_until(Duration::from_millis(500), 0.);
        let origin = stood * 48;
        let cut = shown.actor.active_clock.cut_receipt().expect("cut");
        assert_eq!((cut.output_frame, cut.media_origin_frame), (0, origin));
        assert_eq!(shown.actor.media_frame(480).unwrap(), origin + 480);
        let heard = shown.left();
        assert!(
            heard.iter().all(|sample| *sample < 0.45),
            "the ended single stays silent"
        );
        let ramp = RAMP_FRAMES as usize;
        for at in [ramp, ramp + 5_000] {
            let position = f64::from(heard[at]) / 1e-6;
            let expected = origin as f64 + at as f64;
            assert!(
                (position - expected).abs() <= 2.,
                "stood at {stood} ms, frame {at}: loop at {position}, expected {expected}"
            );
        }
        assert_eq!(shown.ended.last().expect("end report"), &[(2, 0)]);
    }
}

impl Harness {
    /// Before the first native open: the source is filled but not reported
    /// ready, its stream will open on the returned sink.
    fn unopened(layers: Vec<LayerSpec<Synth>>) -> (Self, SimulatedOutput) {
        let mut rig = Self::new(None);
        let sink = SimulatedOutput::new(rig.base).unwrap();
        sink.capture();
        rig.actor.recovery = Recovery::simulated(vec![Ok(sink.clone())]);
        rig.restarted = Some(sink.clone());
        let gain = Gain::new(1., false).unwrap();
        let mut reserve = Reserve::new(rig.actor.initial, gain, RESERVE_CAP_FRAMES).unwrap();
        let (mut feeder, setup) = Feeder::new(layers, 11).unwrap();
        reserve.attach_layers(setup);
        while feeder.pump().unwrap() {}
        rig.feeder = Some(feeder);
        rig.actor.path = Path::Initial(reserve);
        rig.actor.initial_ready = false;
        (rig, sink)
    }
}

/// The desktop pauses an output before its sound opened: nothing sounds
/// however long it lasts, it is no failure to start, and the sound plays from
/// the source's first frame after the pause.
#[test]
fn a_pause_before_the_stream_opens_loses_nothing_of_the_sound() {
    let (mut rig, sink) = Harness::unopened(intro_and_counter());
    rig.actor.command(Command::Pause(true)).unwrap();
    rig.run_until(START_LIMIT * 2, 0.);
    assert!(rig.actor.active_clock.cut_receipt().is_some(), "opened");
    assert_eq!(sink.position(), Duration::ZERO, "silent while paused");
    assert!(
        rig.clock
            .iter()
            .all(|(frame, running)| *frame == 0 && !running)
    );
    assert!(!rig.actor.path.degraded(), "a pause is no failure");

    sink.set_now(rig.base + rig.t);
    rig.actor.command(Command::Pause(false)).unwrap();
    let resumed = START_LIMIT * 2 + Duration::from_millis(500);
    rig.run_until(resumed, 0.);
    assert!(!rig.actor.path.degraded());
    assert!(sink.position() > Duration::from_millis(400), "it plays");
    let heard: Vec<f32> = sink
        .take_captured()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|frame| frame[0])
        .collect();
    // The single of the first 100 ms, whole, and then the loop's counter.
    let ramp = RAMP_FRAMES as usize;
    assert!(heard[ramp..4_800].iter().all(|sample| *sample >= 0.5));
    let at = 6_000;
    assert!((heard[at] / 1e-6 - at as f32).abs() <= 2., "{}", heard[at]);
}

/// A decoder that hangs before the first sound does not hold the picture for
/// long: it goes on by itself, the status hears why, and a restarted source
/// joins it where it is.
#[test]
fn a_sound_that_does_not_start_in_time_releases_its_picture() {
    let (mut rig, sink) = Harness::unopened(intro_and_counter());
    rig.respawn = Some(intro_and_counter);
    let _ = rig.gate.0.try_send(());
    rig.starving = true;
    rig.run_until(START_LIMIT - Duration::from_millis(50), 0.);
    assert!(rig.actor.active_clock.cut_receipt().is_none(), "standing");
    assert!(!rig.actor.path.degraded());
    rig.run_until(START_LIMIT + Duration::from_millis(500), 0.);
    let episode = rig.actor.path.episode().expect("degraded");
    assert_eq!(episode.reason, DegradeReason::Starved);
    let (frame, running) = *rig.clock.last().expect("the picture's clock");
    assert!(running && frame > 19_200, "the picture runs: {frame}");
    rig.starving = false;
    rig.run_until(START_LIMIT + Duration::from_millis(1_500), 0.);
    assert!(!rig.actor.path.degraded(), "the sound joined");
    assert!(sink.position() > Duration::from_millis(300));
    assert!(rig.actor.path.handoff().unwrap().native_base() > 19_200);
}

/// A scene without sound that says so only after its picture went on alone
/// ends the actor as an early answer does: there is no failure to report.
#[test]
fn a_source_without_sound_may_say_so_after_the_picture_went_on() {
    let (mut rig, _sink) = Harness::unopened(intro_and_counter());
    let _ = rig.gate.0.try_send(());
    rig.starving = true;
    rig.run_until(START_LIMIT + Duration::from_millis(100), 0.);
    assert!(rig.actor.path.degraded(), "the picture runs");
    let (silent, _gate) = Worker::cpu_no_sources(rig.actor.active.key());
    rig.actor.active = silent;
    rig.actor.tick(rig.base + rig.t).expect("not a fault");
    assert!(matches!(rig.events.try_recv(), Ok(Event::NoSources(request)) if request.get() == 1));
    assert!(rig.actor.stopped && rig.actor.fault.is_none());
}

/// A finite sound that is over where its picture stands has nothing to play:
/// the actor says so instead of never becoming ready.
#[test]
fn a_source_over_where_it_starts_reports_no_sources() {
    let mut rig = Harness::new(None);
    let key = rig.actor.initial.starting_at(Duration::from_secs(60));
    let gain = Gain::new(1., false).unwrap();
    let mut over = Reserve::new(key, gain, RESERVE_CAP_FRAMES).unwrap();
    over.mark_eof();
    rig.actor.path = Path::Initial(over);
    rig.actor.initial_ready = false;
    rig.actor.tick(rig.base).unwrap();
    assert!(matches!(rig.events.try_recv(), Ok(Event::NoSources(_))));
    assert!(rig.actor.stopped);
}

/// A loop counter long enough not to wrap within the run at 2x.
fn long_counter() -> Vec<LayerSpec<Synth>> {
    vec![spec(
        1,
        vec![synth(0., 1e-6, 1_920_000)],
        Mode::Loop,
        1.,
        false,
    )]
}

/// The layers carried across a restart (decision `audio/stall-degradation-wallclock`)
/// seek in media frames: at 2x the playing loop goes on from the media frame
/// the map puts the reopen at, not from the output frame (merge check of
/// carry_layers with the playback rate).
#[test]
fn a_restart_at_two_x_resumes_the_loop_at_the_media_frame() {
    let mut rig = Harness::new(Some(long_counter()));
    let rate = 200;
    rig.actor.rate = RateControl::new(rate);
    {
        let handoff = rig.actor.path.handoff_mut().unwrap();
        handoff.request_rate(rate);
        handoff.active_mut().set_cap(reserve_cap_frames(rate));
    }
    let restarted = rig.restartable(long_counter);
    rig.run_until(Duration::from_millis(1_000), 0.);
    rig.starving = true;
    rig.run_until(Duration::from_millis(5_000), 0.);
    assert!(rig.actor.path.degraded(), "the stall degraded");
    rig.starving = false;
    rig.run_until(Duration::from_millis(6_500), 0.);
    assert!(!rig.actor.path.degraded(), "recovered");
    let handoff = rig.actor.path.handoff().unwrap();
    assert_eq!(handoff.audible_rate(), rate);
    let base = handoff.native_base();
    let after: Vec<f32> = restarted
        .take_captured()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|frame| frame[0])
        .collect();
    assert!(
        after.len() > 20_000,
        "{} frames after the restart",
        after.len()
    );
    let start = after
        .iter()
        .position(|sample| *sample != 0.)
        .expect("the loop plays");
    // As at 1x, the voice joins silent while the feeder decodes to the
    // position and then goes on from the reopen's media frame; from there it
    // runs at the rate, within the stretcher's window.
    let reopen = handoff.media_at(base) as f64;
    let joined = handoff.media_at(base + start as u64) as f64;
    let at = start + 4 * RAMP_FRAMES as usize;
    for offset in (at..after.len()).step_by(997) {
        let heard = f64::from(after[offset]) / 1e-6;
        let expected = reopen + handoff.media_at(base + offset as u64) as f64 - joined;
        assert!(
            (heard - expected).abs() <= 2. * BLOCK as f64,
            "output frame {offset} after the reopen at {base}: loop at {heard}, expected {expected}"
        );
    }
    // A skip counted in output frames would resume near the output frame.
    assert!(
        reopen > 1.9 * base as f64,
        "media {reopen} at output frame {base}"
    );
}
