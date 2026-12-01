//! Playlist logic on synthetic tracks; no threads, no FFmpeg.
use super::*;

/// A track of `frames` frames whose left sample is `base + frame`.
#[derive(Debug)]
pub(crate) struct Counter {
    pub base: f32,
    pub frames: usize,
    pub at: usize,
    pub restarts: usize,
}

impl Counter {
    pub(crate) fn new(base: f32, frames: usize) -> Self {
        Self {
            base,
            frames,
            at: 0,
            restarts: 0,
        }
    }
}

impl Track for Counter {
    fn poll(&mut self) -> Result<TrackPoll> {
        if self.at == self.frames {
            return Ok(TrackPoll::Eof);
        }
        let end = (self.at + 100).min(self.frames);
        let block = (self.at..end)
            .flat_map(|frame| [(self.base + frame as f32) / 1e6, 0.])
            .collect();
        self.at = end;
        Ok(TrackPoll::Block(block))
    }
    fn restart(&mut self) -> Result<()> {
        self.at = 0;
        self.restarts += 1;
        Ok(())
    }
    fn respawn(&self) -> Result<Self> {
        Ok(Self::new(self.base, self.frames))
    }
    fn poll_stop(&mut self) -> Result<bool> {
        Ok(true)
    }
}

fn layer(id: u64, tracks: Vec<Counter>, mode: Mode) -> LayerSpec<Counter> {
    LayerSpec {
        id: LayerId(id),
        tracks,
        mode,
        volume: 1.,
        start_silent: false,
    }
}

/// Drain one voice: left samples of PCM, `None` per silence frame, and End.
fn drain(
    setup: &LayerSetup,
    feeder: &mut Feeder<Counter>,
    limit: usize,
) -> (Vec<Option<f32>>, bool) {
    let mut out = Vec::new();
    while out.len() < limit {
        feeder.pump().unwrap();
        match setup.voices[0].chunks.try_recv() {
            Ok(Chunk::Pcm { samples, .. }) => {
                out.extend(
                    samples
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|frame| Some(frame[0])),
                );
            }
            Ok(Chunk::Silence { frames, .. }) => {
                out.extend(std::iter::repeat_n(None, frames as usize));
            }
            Ok(Chunk::End { .. }) => return (out, true),
            Err(_) => {}
        }
    }
    (out, false)
}

#[test]
fn loop_concatenates_tracks_in_order_and_wraps_without_a_gap() {
    let (mut feeder, setup) = Feeder::new(
        vec![layer(
            1,
            vec![Counter::new(0., 250), Counter::new(1000., 130)],
            Mode::Loop,
        )],
        1,
    )
    .unwrap();
    let (out, ended) = drain(&setup, &mut feeder, 2 * 380 + 10);
    assert!(!ended);
    let expected: Vec<_> = (0..250)
        .map(|f| f as f32)
        .chain((0..130).map(|f| 1000. + f as f32))
        .cycle()
        .take(out.len())
        .map(|value| Some(value / 1e6))
        .collect();
    assert_eq!(
        out, expected,
        "no gap, no repeat, no reorder at either boundary"
    );
}

#[test]
fn single_plays_the_playlist_once_then_ends() {
    let (mut feeder, setup) = Feeder::new(
        vec![layer(
            1,
            vec![Counter::new(0., 120), Counter::new(500., 80)],
            Mode::Single,
        )],
        1,
    )
    .unwrap();
    let (out, ended) = drain(&setup, &mut feeder, 10_000);
    assert!(ended);
    assert_eq!(out.len(), 200);
    assert_eq!(out[119], Some(119. / 1e6));
    assert_eq!(out[120], Some(500. / 1e6));
}

#[test]
fn random_alternates_tracks_with_bounded_pauses() {
    // 1..2 ms pauses: 48..96 frames.
    let (mut feeder, setup) = Feeder::new(
        vec![layer(
            1,
            vec![
                Counter::new(0., 50),
                Counter::new(1000., 50),
                Counter::new(2000., 50),
            ],
            Mode::Random {
                min: 0.001,
                max: 0.002,
            },
        )],
        7,
    )
    .unwrap();
    let (out, _) = drain(&setup, &mut feeder, 4_000);
    let mut plays = Vec::new();
    let mut gaps = Vec::new();
    let mut gap = 0;
    for frame in &out {
        match frame {
            None => gap += 1,
            Some(value) => {
                if gap > 0 {
                    gaps.push(gap);
                    gap = 0;
                }
                let track = (value * 1e6).round() as usize / 1000;
                if plays
                    .last()
                    .is_none_or(|(last, len)| *last != track || *len == 50)
                {
                    plays.push((track, 0));
                }
                plays.last_mut().unwrap().1 += 1;
            }
        }
    }
    assert!(plays.len() >= 10);
    let complete = &plays[..plays.len() - 1];
    assert!(complete.iter().all(|(_, len)| *len == 50), "whole tracks");
    assert!(
        plays.windows(2).all(|pair| pair[0].0 != pair[1].0),
        "never twice in a row"
    );
    assert!(gaps.iter().all(|gap| (48..=96).contains(gap)), "{gaps:?}");
    assert_eq!(
        gaps.len(),
        plays.len() - 1,
        "a pause between every two plays"
    );
}

#[test]
fn rewind_restarts_the_playlist_as_a_new_generation() {
    let (mut feeder, setup) =
        Feeder::new(vec![layer(1, vec![Counter::new(0., 1000)], Mode::Loop)], 1).unwrap();
    feeder.pump().unwrap();
    setup
        .rewinds
        .send(Rewind {
            voice: 0,
            generation: 4,
            skip: 0,
        })
        .unwrap();
    let mut chunks = Vec::new();
    for _ in 0..4 {
        feeder.pump().unwrap();
        while let Ok(chunk) = setup.voices[0].chunks.try_recv() {
            chunks.push(chunk);
        }
    }
    let first_new = chunks
        .iter()
        .find_map(|chunk| match chunk {
            Chunk::Pcm {
                generation: 4,
                samples,
            } => Some(samples[0]),
            _ => None,
        })
        .expect("new generation");
    assert_eq!(first_new, 0., "starts at the first frame");
}

/// A track whose every start withholds its first block for `delay` frames of
/// a shared output clock: a cold FFmpeg start under load. Its left sample is
/// the frame index.
#[derive(Debug)]
struct SlowStart {
    frames: usize,
    at: usize,
    clock: std::sync::Arc<std::sync::atomic::AtomicU64>,
    delay: u64,
    release: u64,
}

impl SlowStart {
    fn new(
        frames: usize,
        clock: &std::sync::Arc<std::sync::atomic::AtomicU64>,
        delay: u64,
    ) -> Self {
        Self {
            frames,
            at: 0,
            clock: std::sync::Arc::clone(clock),
            delay,
            release: clock.load(std::sync::atomic::Ordering::Acquire) + delay,
        }
    }
}

impl Track for SlowStart {
    fn poll(&mut self) -> Result<TrackPoll> {
        if self.clock.load(std::sync::atomic::Ordering::Acquire) < self.release {
            return Ok(TrackPoll::Pending);
        }
        if self.at == self.frames {
            return Ok(TrackPoll::Eof);
        }
        let end = (self.at + 480).min(self.frames);
        let block = (self.at..end)
            .flat_map(|frame| [frame as f32, 0.])
            .collect();
        self.at = end;
        Ok(TrackPoll::Block(block))
    }
    fn restart(&mut self) -> Result<()> {
        self.at = 0;
        self.release = self.clock.load(std::sync::atomic::Ordering::Acquire) + self.delay;
        Ok(())
    }
    fn respawn(&self) -> Result<Self> {
        Ok(Self::new(self.frames, &self.clock, self.delay))
    }
    fn poll_stop(&mut self) -> Result<bool> {
        Ok(true)
    }
}

/// The feeder analogue of the producer's loop test: the output consumes one
/// 480-frame block per step and never waits, every track start takes half a
/// loop of that clock. The ~240 ms voice lookahead cannot hide a start made
/// at the boundary; a start made a loop earlier is long released.
#[test]
fn loop_boundaries_never_wait_for_a_slow_track_start() {
    const LENGTH: usize = 48_000;
    let clock = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let track = SlowStart::new(LENGTH, &clock, LENGTH as u64 / 2);
    // The first start was made during preparation, long before playback.
    clock.store(LENGTH as u64, std::sync::atomic::Ordering::Release);
    let (mut feeder, setup) = Feeder::new(
        vec![LayerSpec {
            id: LayerId(1),
            tracks: vec![track],
            mode: Mode::Loop,
            volume: 1.,
            start_silent: false,
        }],
        1,
    )
    .unwrap();
    let mut played = 0_usize;
    while played < 4 * LENGTH + 480 {
        feeder.pump().unwrap();
        match setup.voices[0].chunks.try_recv() {
            Ok(Chunk::Pcm { samples, .. }) => {
                for frame in samples.as_chunks::<2>().0 {
                    assert_eq!(frame[0], (played % LENGTH) as f32, "no gap or skip");
                    played += 1;
                }
            }
            other => panic!(
                "voice starved at frame {played} (loop {} of {LENGTH} frames): {other:?}",
                played / LENGTH
            ),
        }
        clock.fetch_add(480, std::sync::atomic::Ordering::AcqRel);
    }
}

/// A 480-frame-block track on the output clock: each start withholds its
/// blocks for `start_delay`, and a respawned instance (`hold_eof`) withholds
/// its EOF `eof_delay` after its last block, as an FFmpeg slow to exit.
struct Paced {
    frames: usize,
    at: usize,
    clock: std::sync::Arc<std::sync::atomic::AtomicU64>,
    start_delay: u64,
    release: u64,
    eof_delay: u64,
    eof_due: Option<u64>,
    hold_eof: bool,
    hint: bool,
}

impl Paced {
    fn new(
        frames: usize,
        clock: &std::sync::Arc<std::sync::atomic::AtomicU64>,
        start_delay: u64,
        eof_delay: u64,
        hint: bool,
    ) -> Self {
        Self {
            frames,
            at: 0,
            clock: std::sync::Arc::clone(clock),
            start_delay,
            release: clock.load(std::sync::atomic::Ordering::Acquire) + start_delay,
            eof_delay,
            eof_due: None,
            hold_eof: false,
            hint,
        }
    }
    fn now(&self) -> u64 {
        self.clock.load(std::sync::atomic::Ordering::Acquire)
    }
}

impl Track for Paced {
    fn poll(&mut self) -> Result<TrackPoll> {
        if self.now() < self.release {
            return Ok(TrackPoll::Pending);
        }
        if self.at == self.frames {
            if self.hold_eof {
                let due = *self.eof_due.get_or_insert(self.now() + self.eof_delay);
                if self.now() < due {
                    return Ok(TrackPoll::Pending);
                }
            }
            return Ok(TrackPoll::Eof);
        }
        let end = (self.at + 480).min(self.frames);
        let block = (self.at..end)
            .flat_map(|frame| [frame as f32, 0.])
            .collect();
        self.at = end;
        Ok(TrackPoll::Block(block))
    }
    fn restart(&mut self) -> Result<()> {
        self.at = 0;
        self.eof_due = None;
        self.release = self.now() + self.start_delay;
        Ok(())
    }
    fn respawn(&self) -> Result<Self> {
        let mut track = Self::new(
            self.frames,
            &self.clock,
            self.start_delay,
            self.eof_delay,
            self.hint,
        );
        track.hold_eof = self.eof_delay > 0;
        Ok(track)
    }
    fn poll_stop(&mut self) -> Result<bool> {
        Ok(true)
    }
    fn length_hint(&self) -> Option<u64> {
        self.hint.then_some(self.frames as u64)
    }
}

/// Play `loops` loops of a one-track layer, one 480-frame step of the clock
/// per output block; panics when the voice starves.
fn play_paced(
    feeder: &mut Feeder<Paced>,
    setup: &LayerSetup,
    clock: &std::sync::atomic::AtomicU64,
    length: usize,
    loops: usize,
) {
    let mut played = 0_usize;
    while played < loops * length + 480 {
        feeder.pump().unwrap();
        match setup.voices[0].chunks.try_recv() {
            Ok(Chunk::Pcm { samples, .. }) => {
                for frame in samples.as_chunks::<2>().0 {
                    assert_eq!(frame[0], (played % length) as f32, "no gap or skip");
                    played += 1;
                }
            }
            other => panic!(
                "voice starved at frame {played} (loop {} of {length} frames): {other:?}",
                played / length
            ),
        }
        clock.fetch_add(480, std::sync::atomic::Ordering::AcqRel);
    }
}

fn paced_layer(track: Paced) -> (Feeder<Paced>, LayerSetup) {
    Feeder::new(
        vec![LayerSpec {
            id: LayerId(1),
            tracks: vec![track],
            mode: Mode::Loop,
            volume: 1.,
            start_silent: false,
        }],
        1,
    )
    .unwrap()
}

/// The feeder twin of the producer's exit regression (decision `audio/loop-boundary-last-block-swap`): every
/// standby holds its EOF for half a loop after its last block. The first
/// boundary ends on the opened instance's EOF and measures the track; from
/// the second on, a boundary that waits for the EOF starves the voice.
#[test]
fn loop_boundaries_never_wait_for_the_previous_track_exit() {
    const LENGTH: usize = 48_000;
    let clock = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let track = Paced::new(LENGTH, &clock, 0, LENGTH as u64 / 2, false);
    let (mut feeder, setup) = paced_layer(track);
    play_paced(&mut feeder, &setup, &clock, LENGTH, 4);
    assert_eq!(feeder.feeds[0].lengths, [Some(LENGTH as u64)]);
}

/// The next track's standby starts only the lead before the end of the
/// current one (decision `audio/loop-boundary-last-block-swap`), and a start latency shorter than the lead
/// still gives a seamless boundary. Lead L/4, latency L/8, length hint known
/// from the start.
#[test]
fn standby_starts_only_the_lead_before_the_end() {
    const LENGTH: usize = 48_000;
    let lead = LENGTH as u64 / 4;
    let clock = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let mut track = Paced::new(LENGTH, &clock, lead / 2, 0, true);
    // The opened instance was started during preparation.
    track.release = 0;
    let (mut feeder, setup) = paced_layer(track);
    feeder.feeds[0].lead = lead;
    play_paced(&mut feeder, &setup, &clock, LENGTH, 4);
    let started = &feeder.feeds[0].started_at;
    assert!(started.len() >= 4, "one start per loop: {started:?}");
    assert!(
        started
            .iter()
            .all(|&position| (LENGTH as u64 - lead..=LENGTH as u64).contains(&position)),
        "every start within the lead before the end: {started:?}"
    );
}

#[test]
fn invalid_layers_are_rejected() {
    assert!(Feeder::<Counter>::new(Vec::new(), 1).is_err());
    let mut loud = layer(1, vec![Counter::new(0., 10)], Mode::Loop);
    loud.volume = 4.5;
    assert!(Feeder::new(vec![loud], 1).is_err());
    let bad = layer(
        1,
        vec![Counter::new(0., 10)],
        Mode::Random { min: 2., max: 1. },
    );
    assert!(Feeder::new(vec![bad], 1).is_err());
}

/// A track whose left sample is `base + frame`, counting every frame any of
/// its instances decoded.
#[derive(Debug)]
struct Counted {
    base: f32,
    frames: usize,
    at: usize,
    decoded: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl Track for Counted {
    fn poll(&mut self) -> Result<TrackPoll> {
        if self.at == self.frames {
            return Ok(TrackPoll::Eof);
        }
        let end = (self.at + 100).min(self.frames);
        let block = (self.at..end)
            .flat_map(|frame| [self.base + frame as f32, 0.])
            .collect();
        self.decoded
            .fetch_add((end - self.at) as u64, std::sync::atomic::Ordering::Relaxed);
        self.at = end;
        Ok(TrackPoll::Block(block))
    }
    fn restart(&mut self) -> Result<()> {
        self.at = 0;
        Ok(())
    }
    fn respawn(&self) -> Result<Self> {
        Ok(Self {
            at: 0,
            decoded: std::sync::Arc::clone(&self.decoded),
            ..*self
        })
    }
    fn poll_stop(&mut self) -> Result<bool> {
        Ok(true)
    }
}

/// Review B5 of train G: a loop resumed after a restart at a position many
/// cycles in decodes at most two cycles (the first measures them), not every
/// cycle it played, and lands on the same frame of its playlist.
#[test]
fn a_resumed_loop_skips_whole_cycles_without_decoding_them() {
    let decoded = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let track = |base: f32, frames: usize| Counted {
        base,
        frames,
        at: 0,
        decoded: std::sync::Arc::clone(&decoded),
    };
    let (mut feeder, setup) = Feeder::new(
        vec![LayerSpec {
            id: LayerId(1),
            tracks: vec![track(0., 1_000), track(10_000., 700)],
            mode: Mode::Loop,
            volume: 1.,
            start_silent: false,
        }],
        1,
    )
    .unwrap();
    // A restarted producer: the lengths are not measured yet.
    let cycle = 1_700_u64;
    setup
        .rewinds
        .send(Rewind {
            voice: 0,
            generation: 4,
            skip: 5_000 * cycle + 1_234,
        })
        .unwrap();
    let mut first = None;
    for _ in 0..100_000 {
        feeder.pump().unwrap();
        while let Ok(chunk) = setup.voices[0].chunks.try_recv() {
            if let Chunk::Pcm {
                generation: 4,
                samples,
            } = chunk
            {
                first.get_or_insert(samples[0]);
            }
        }
        if first.is_some() {
            break;
        }
    }
    // Frame 1_234 of the cycle is frame 234 of the second track.
    assert_eq!(first, Some(10_234.), "resumed at the same playlist frame");
    let decoded = decoded.load(std::sync::atomic::Ordering::Relaxed);
    assert!(
        decoded <= 2 * cycle + 1_234 + 24 * 100,
        "decoded {decoded} frames to resume"
    );
}

/// A random layer resumed past its first track joins at the next pause: the
/// rewind drew a new sequence, so the rest of the skip is in no heard track.
#[test]
fn a_resumed_random_layer_drops_the_skip_past_its_first_track() {
    let decoded = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let (mut feeder, setup) = Feeder::new(
        vec![LayerSpec {
            id: LayerId(1),
            tracks: vec![Counted {
                base: 0.,
                frames: 1_000,
                at: 0,
                decoded: std::sync::Arc::clone(&decoded),
            }],
            mode: Mode::Random { min: 0., max: 0. },
            volume: 1.,
            start_silent: false,
        }],
        1,
    )
    .unwrap();
    setup
        .rewinds
        .send(Rewind {
            voice: 0,
            generation: 4,
            skip: 1_000_000,
        })
        .unwrap();
    let mut first = None;
    for _ in 0..100_000 {
        feeder.pump().unwrap();
        while let Ok(chunk) = setup.voices[0].chunks.try_recv() {
            if let Chunk::Pcm {
                generation: 4,
                samples,
            } = chunk
            {
                first.get_or_insert(samples[0]);
            }
        }
        if first.is_some() {
            break;
        }
    }
    assert_eq!(first, Some(0.), "the next track plays from its start");
    let decoded = decoded.load(std::sync::atomic::Ordering::Relaxed);
    assert!(
        decoded <= 2_000 + 24 * 100,
        "decoded {decoded} frames to resume"
    );
}
