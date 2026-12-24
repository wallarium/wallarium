//! Deterministic playback-rate tests for the managed output actor:
//! the production actor (`Running::tick`) on injected time, simulated native
//! sinks, the real renderer datagram endpoint and the
//! renderer `MediaClock`. The stretcher is whatever `wlr_audio::tempo`
//! provides: these tests check the clock and the output->media segments,
//! never the tone.
use super::super::{
    clock::{Domain, MediaClock},
    ipc::{Identity, MAX_PACKET, Snapshot},
};
use super::*;
use std::collections::VecDeque;
use wlr_audio::{
    SimulatedOutput,
    tempo::{RATE_ONE, Segment, media_frames},
};

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
const STEP: Duration = Duration::from_micros(100);
const NATIVE_EVERY: Duration = Duration::from_millis(7);
const READER_WAKE: Duration = Duration::from_millis(5);
const SAMPLE_EVERY: Duration = Duration::from_millis(1);

struct Scenario {
    /// Initial rate (`Start::rate`).
    start: u16,
    /// `Command::SetRate` at these simulated milliseconds.
    rates: Vec<(u64, u16)>,
    /// Producer withheld in these windows (ms of simulated time).
    starve: Vec<(u64, u64)>,
    /// Native opens the actor gets, in order (a restart needs a second).
    opens: usize,
    total: Duration,
}

impl Scenario {
    fn new(total_ms: u64) -> Self {
        Self {
            start: RATE_ONE,
            rates: Vec::new(),
            starve: Vec::new(),
            opens: 1,
            total: Duration::from_millis(total_ms),
        }
    }
}

#[derive(Default)]
struct Run {
    fault: Option<(Duration, String)>,
    degraded: usize,
    recovered: usize,
    /// Every segment the actor's map ever held, in order of output frame.
    segments: Vec<Segment>,
    /// (output frames written before and after the tick in which the
    /// stretcher's rate changed, the rate).
    stretcher_changes: Vec<(u64, u64, u16)>,
    /// (time of the request, audible output frame then).
    requests: Vec<(Duration, u64)>,
    /// `Event::RateApplied` rates in order.
    applied: Vec<u16>,
    /// (time, visual media time, audible logical output frame if playing).
    samples: Vec<(Duration, Duration, Option<u64>)>,
    /// Observations the renderer received: (frame, mapping).
    observations: Vec<(u64, Option<super::super::rate::Mapping>)>,
    /// Raw clock datagrams in order.
    datagrams: Vec<Vec<u8>>,
    /// Most changes ever in flight at once (segments past the heard frame).
    max_in_flight: usize,
    /// (wall-clock logical frame, logical frame the restarted stream starts at)
    reopens: Vec<(u64, u64)>,
}

impl Run {
    /// The actor's whole map rebuilt from the segments it held. A rate
    /// change is continuous; a restarted stream (decision `audio/stall-degradation-wallclock`) starts at its first
    /// block, within a few frames of the old line.
    fn timeline(&self) -> Map {
        for pair in self.segments.windows(2) {
            let [before, segment] = pair else {
                unreachable!()
            };
            let line = before.media + media_frames(segment.output - before.output, before.rate);
            let jump = line.abs_diff(segment.media);
            assert!(
                jump == 0 || (segment.rate == before.rate && jump <= 4),
                "the map jumps {jump} frames at {segment:?}"
            );
        }
        Map(self.segments.clone())
    }
    /// Rates in order, a restart at the same rate counted once.
    fn rates(&self) -> Vec<u16> {
        let mut rates: Vec<u16> = self.segments.iter().map(|segment| segment.rate).collect();
        rates.dedup();
        rates
    }
    fn visual_at(&self, ms: u64) -> Duration {
        self.samples
            .iter()
            .rev()
            .find(|(t, _, _)| *t <= Duration::from_millis(ms))
            .map(|(_, visual, _)| *visual)
            .expect("sampled")
    }
}

/// Piecewise map over every segment the actor ever held.
struct Map(Vec<Segment>);

impl Map {
    fn segment(&self, output: u64) -> Segment {
        *self
            .0
            .iter()
            .rev()
            .find(|segment| segment.output <= output)
            .unwrap_or(&self.0[0])
    }
    fn media_at(&self, output: u64) -> u64 {
        let segment = self.segment(output);
        segment.media + media_frames(output.saturating_sub(segment.output), segment.rate)
    }
    fn rate_at(&self, output: u64) -> u16 {
        self.segment(output).rate
    }
}

fn top_up_to(actor: &mut Running, target: usize) {
    let reserve = actor.path.active_mut();
    while reserve.frames() < target && reserve.has_credit() {
        let (ordinal, media) = reserve.cursor();
        let admitted = reserve
            .admit(wlr_video::ScenePcmBlock {
                epoch: 1,
                ordinal,
                first_media_frame: media,
                samples: vec![0.25; BLOCK * 2],
            })
            .expect("test producer PCM");
        if !matches!(admitted, Admission::Accepted) {
            break;
        }
    }
}

fn frames(duration: Duration) -> u64 {
    checked_frames(duration).unwrap()
}

fn record_segments(run: &mut Run, handoff: &Handoff) {
    for segment in handoff.timeline().segments() {
        match run
            .segments
            .iter_mut()
            .find(|old| old.output == segment.output)
        {
            Some(old) => *old = *segment,
            None => run.segments.push(*segment),
        }
    }
    run.segments.sort_by_key(|segment| segment.output);
}

fn run(scenario: &Scenario) -> Run {
    let base = Instant::now();
    let key = SourceKey::new(1, 1).unwrap();
    let identity = Identity::new(1, TOKEN).unwrap();
    let (active_clock, socket) = Writer::pair(identity).unwrap();
    socket.set_nonblocking(true).unwrap();
    let sinks: Vec<_> = (0..scenario.opens)
        .map(|_| SimulatedOutput::new(base).unwrap())
        .collect();
    let outputs = sinks.iter().cloned().map(Ok).collect();
    let (active, _) = Worker::cpu_held(key);
    let (events, receiver) = mpsc::sync_channel(64);
    let domain = || Domain::from_bracket(base, 1_000_000_000_000, base).unwrap();
    let renderer_domain = domain();
    let rate = RateControl::new(scenario.start);
    let mut actor = Running {
        initial: key,
        initial_presented: true,
        initial_ready: true,
        standing_since: None,
        active,
        path: Path::Initial(
            Reserve::new(
                key,
                Gain::new(1., false).unwrap(),
                reserve_cap_frames(scenario.start),
            )
            .unwrap(),
        ),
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
        clock_domain: domain(),
        events: Events {
            sender: events,
            wake: crate::wake::Waker::new().unwrap(),
        },
        sound: SoundHub::default(),
        recovery: Recovery::simulated(outputs),
        rate,
    };

    let mut renderer = MediaClock::default();
    let mut pending = VecDeque::new();
    let mut out = Run::default();
    let mut visual = Duration::ZERO;
    let mut bytes = [0_u8; MAX_PACKET + 1];
    let mut rates: VecDeque<_> = scenario.rates.iter().copied().collect();
    let mut stretcher_rate = None;
    let mut next_tick = Duration::ZERO;
    let mut next_native = Duration::from_millis(3);
    let mut next_reader = Duration::from_millis(2);
    let mut next_sample = Duration::ZERO;
    let mut t = Duration::ZERO;
    // Logical audible frame of the playing stream.
    let audible = |actor: &Running, now: Instant| -> Option<u64> {
        if actor.path.degraded() || !actor.started {
            return None;
        }
        let handoff = actor.path.handoff()?;
        let sink = sinks.iter().rev().find(|sink| sink.started())?;
        sink.advance(now);
        Some(handoff.native_base() + frames(sink.position()))
    };
    while t <= scenario.total && out.fault.is_none() {
        let now = base + t;
        let ms = t.as_millis() as u64;
        let starving = scenario
            .starve
            .iter()
            .any(|(from, to)| (*from..*to).contains(&ms));
        if t >= next_native {
            for sink in &sinks {
                sink.refresh(now);
            }
            next_native = t + NATIVE_EVERY;
        }
        if t >= next_tick {
            while rates.front().is_some_and(|(at, _)| *at <= ms) {
                let (_, rate) = rates.pop_front().unwrap();
                let heard = audible(&actor, now).unwrap_or(0);
                out.requests.push((t, heard));
                actor
                    .command(Command::SetRate(rate))
                    .expect("valid playback rate");
            }
            let target = if starving {
                0
            } else if actor.path.degraded() {
                usize::MAX
            } else {
                // Just in time for the native lead at the target rate, plus
                // the stretcher's lookahead (`SEEK + WINDOW` media frames).
                let scale = usize::from(actor.rate.target.max(RATE_ONE));
                5 * BLOCK * scale / usize::from(RATE_ONE) + 1_280
            };
            top_up_to(&mut actor, target);
            for sink in &sinks {
                sink.set_now(now);
            }
            let reopening = actor.path.native().is_none();
            let written = actor.path.handoff().map(Handoff::next_output_frame);
            if let Err(error) = actor.tick(now).and_then(|()| actor.reap_retired()) {
                actor.fail(error);
            }
            if let Some(handoff) = actor.path.handoff() {
                record_segments(&mut out, handoff);
                let heard = handoff.heard();
                let in_flight = handoff
                    .timeline()
                    .segments()
                    .iter()
                    .filter(|segment| segment.output > heard)
                    .count();
                out.max_in_flight = out.max_in_flight.max(in_flight);
                let rate = handoff.stretcher().rate();
                if stretcher_rate.is_some_and(|old| old != rate) {
                    out.stretcher_changes.push((
                        written.unwrap_or_default(),
                        handoff.next_output_frame(),
                        rate,
                    ));
                }
                stretcher_rate = Some(rate);
                if reopening
                    && actor.path.native().is_some()
                    && let Some(episode) = actor.path.episode()
                {
                    out.reopens
                        .push((episode.wall.position(now), handoff.native_base()));
                }
            }
            while let Ok(event) = receiver.try_recv() {
                match event {
                    Event::Fault(fault) => {
                        out.fault.get_or_insert((t, fault));
                    }
                    Event::AudioHealth { health, .. } => match health {
                        AudioHealth::Degraded { .. } => out.degraded += 1,
                        AudioHealth::Recovered { .. } => out.recovered += 1,
                    },
                    Event::RateApplied { request, rate } => {
                        assert_eq!(request, key.request);
                        out.applied.push(rate);
                    }
                    _ => {}
                }
            }
            loop {
                match socket.recv(&mut bytes) {
                    Ok(count) => {
                        let datagram = bytes[..count].to_vec();
                        let snapshot =
                            Snapshot::parse(&datagram, identity).expect("valid clock datagram");
                        if let Some(clock) = snapshot.clock {
                            out.observations.push((clock.frame, clock.mapping));
                        }
                        out.datagrams.push(datagram);
                        pending.push_back(snapshot);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(error) => panic!("clock endpoint: {error}"),
                }
            }
            next_tick = t + TICK;
        }
        if t >= next_reader {
            while let Some(snapshot) = pending.pop_front() {
                renderer
                    .apply(snapshot)
                    .unwrap_or_else(|error| panic!("renderer rejects at {t:?}: {error:#}"));
            }
            next_reader += READER_WAKE;
        }
        if t >= next_sample {
            let sampled = renderer
                .sample(renderer_domain.at(now).unwrap())
                .unwrap_or_else(|error| panic!("renderer clock fault at {t:?}: {error:#}"));
            assert!(sampled >= visual, "visual time went backwards at {t:?}");
            visual = sampled;
            out.samples.push((t, sampled, audible(&actor, now)));
            next_sample += SAMPLE_EVERY;
        }
        t += STEP;
    }
    eprintln!(
        "rate-sim start={} rates={:?} starve={:?} fault={:?} degraded={} recovered={} \
         segments={:?} stretcher={:?} requests={:?} applied={:?} in_flight={} reopens={:?} \
         visual={:?}",
        scenario.start,
        scenario.rates,
        scenario.starve,
        out.fault,
        out.degraded,
        out.recovered,
        out.segments,
        out.stretcher_changes,
        out.requests,
        out.applied,
        out.max_in_flight,
        out.reopens,
        out.samples.last().map(|(_, visual, _)| visual),
    );
    out
}

/// The picture follows the actor's map of the audible frame: never ahead by
/// more than the renderer's extrapolation of one publication, never behind
/// by more than one publication period of that media.
fn assert_tracks(run: &Run, from_ms: u64) {
    let timeline = run.timeline();
    let mut checked = 0;
    let mut worst_ahead = 0_i128;
    let mut worst_behind = 0_i128;
    for (t, visual, audible) in &run.samples {
        let Some(audible) = audible else { continue };
        if *t < Duration::from_millis(from_ms) {
            continue;
        }
        let expected = frame_time(timeline.media_at(*audible));
        let error = visual.as_nanos() as i128 - expected.as_nanos() as i128;
        worst_ahead = worst_ahead.max(error);
        worst_behind = worst_behind.min(error);
        checked += 1;
    }
    eprintln!(
        "tracking: {checked} samples, ahead {:.3} ms, behind {:.3} ms",
        worst_ahead as f64 / 1e6,
        worst_behind as f64 / 1e6
    );
    assert!(checked > 1_000, "{checked} tracked samples");
    // 4x media over one 20 ms window of evidence: 80 ms of media either side.
    let bound = 4 * 20_000_000_i128;
    assert!(
        worst_ahead <= bound && worst_behind >= -bound,
        "visual off the audible map: ahead {worst_ahead} ns, behind {worst_behind} ns"
    );
}

/// Every map the renderer received is the actor's map, exactly.
fn assert_renderer_maps_match(run: &Run) {
    let timeline = run.timeline();
    let mut mapped = 0;
    for (frame, mapping) in &run.observations {
        let Some(mapping) = mapping else { continue };
        mapped += 1;
        assert_eq!(mapping.media, timeline.media_at(*frame), "media at {frame}");
        assert_eq!(mapping.rate, timeline.rate_at(*frame), "rate at {frame}");
        if let Some(next) = mapping.next {
            let segment = run
                .segments
                .iter()
                .find(|segment| segment.output == next.frame)
                .unwrap_or_else(|| panic!("published change {next:?} is no segment"));
            assert_eq!((segment.media, segment.rate), (next.media, next.rate));
        }
    }
    assert!(mapped > 0, "no mapped observation");
}

/// At 1x nothing of the playback rate reaches the renderer: the datagrams of
/// a run that also receives `SetRate(100)` are byte for byte those of a run
/// without, and carry no map.
#[test]
fn one_x_publications_are_byte_identical() {
    let plain = run(&Scenario::new(3_000));
    let mut with_commands = Scenario::new(3_000);
    with_commands.rates = vec![(500, 100), (1_000, 100), (2_000, 100)];
    let commanded = run(&with_commands);
    assert!(plain.fault.is_none() && commanded.fault.is_none());
    assert!(plain.datagrams.len() > 50, "{}", plain.datagrams.len());
    // Each simulated sink numbers its native generation from a process-wide
    // counter; everything else must match byte for byte.
    let normalize = |run: &Run| -> Vec<String> {
        run.datagrams
            .iter()
            .map(|datagram| {
                let text = std::str::from_utf8(datagram).unwrap();
                let value: serde_json::Value = serde_json::from_str(text).unwrap();
                let generation = value["cut"]["generation"].clone();
                text.replace(&format!("\"generation\":{generation}"), "\"generation\":G")
            })
            .collect()
    };
    assert_eq!(normalize(&plain), normalize(&commanded));
    for datagram in &plain.datagrams {
        let text = std::str::from_utf8(datagram).unwrap();
        assert!(
            !text.contains("\"media\"") && !text.contains("\"next\""),
            "{text}"
        );
    }
    assert!(commanded.applied.is_empty(), "{:?}", commanded.applied);
    assert_eq!(commanded.segments.len(), 1, "{:?}", commanded.segments);
    assert_tracks(&plain, 300);
}

/// A change on the fly: the stretcher and the published map change slope at
/// the same output frame O_s, one native lead ahead of the audible frame at
/// most; the picture follows the audible frame through every change,
/// continuously and never backwards (the harness asserts the latter).
#[test]
fn a_rate_change_switches_picture_and_sound_at_one_output_frame() {
    let mut scenario = Scenario::new(5_000);
    scenario.rates = vec![(1_000, 200), (2_500, 50), (3_500, 400)];
    let run = run(&scenario);
    assert!(run.fault.is_none(), "{:?}", run.fault);
    let rates = run.rates();
    assert_eq!(rates, [RATE_ONE, 200, 50, 400]);
    assert_eq!(run.applied, [200, 50, 400]);
    // Sound: the stretcher switched to each rate within the output written
    // in that tick, at the map's O_s (its exact point: the WSOLA map test).
    assert_eq!(
        run.stretcher_changes.len(),
        3,
        "{:?}",
        run.stretcher_changes
    );
    for ((before, after, rate), segment) in run.stretcher_changes.iter().zip(&run.segments[1..]) {
        assert_eq!(*rate, segment.rate);
        assert!(
            (*before..=*after).contains(&segment.output),
            "{segment:?} outside the tick's output {before}..={after}"
        );
    }
    // Applied within one native lead (plus one block) of the request.
    for ((_, heard), segment) in run.requests.iter().zip(&run.segments[1..]) {
        assert!(segment.output >= *heard, "{segment:?} behind {heard}");
        assert!(
            segment.output - heard <= START_FRAMES + BLOCK as u64,
            "{segment:?} applied {} frames after the audible {heard}",
            segment.output - heard
        );
    }
    assert!(run.max_in_flight <= 1, "{} in flight", run.max_in_flight);
    assert_renderer_maps_match(&run);
    assert_tracks(&run, 300);
    // The slope really changed: 1 s of the last stretch is 4 s of media.
    let advance = run.visual_at(4_900) - run.visual_at(3_900);
    assert!(
        advance.abs_diff(Duration::from_secs(4)) <= Duration::from_millis(100),
        "{advance:?} of media in 1 s at 4x"
    );
}

/// Requests while a change is in flight merge: the last one wins, and only
/// once the previous change is audible.
#[test]
fn rapid_rate_changes_merge_with_one_in_flight() {
    let mut scenario = Scenario::new(3_000);
    // 200 is written at once and audible only one lead later; the requests
    // in between wait and merge.
    scenario.rates = vec![(1_000, 200), (1_030, 300), (1_040, 150), (1_050, 250)];
    let run = run(&scenario);
    assert!(run.fault.is_none(), "{:?}", run.fault);
    let rates = run.rates();
    assert_eq!(rates, [RATE_ONE, 200, 250]);
    assert_eq!(run.applied, [200, 250]);
    assert!(run.max_in_flight <= 1, "{} in flight", run.max_in_flight);
    assert_renderer_maps_match(&run);
    assert_tracks(&run, 300);
}

/// A start at 2x: the map begins with that slope at frame 0 and the manager
/// hears about it once.
#[test]
fn a_start_at_two_x_runs_the_clock_at_two_x() {
    let mut scenario = Scenario::new(2_000);
    scenario.start = 200;
    let run = run(&scenario);
    assert!(run.fault.is_none(), "{:?}", run.fault);
    assert_eq!(
        run.segments,
        [Segment {
            output: 0,
            media: 0,
            rate: 200
        }]
    );
    assert_eq!(run.applied, [200]);
    assert_renderer_maps_match(&run);
    assert_tracks(&run, 300);
}

/// Hold (decision `audio/underrun-holds-clock`) at 2x: a short stall holds the picture with the
/// audio, and afterwards it follows the audible frame on the 2x map again.
#[test]
fn a_short_stall_holds_the_clock_at_two_x() {
    let mut scenario = Scenario::new(3_000);
    scenario.rates = vec![(300, 200)];
    scenario.starve = vec![(1_000, 1_300)];
    let run = run(&scenario);
    assert!(run.fault.is_none(), "{:?}", run.fault);
    assert_eq!(run.degraded, 0);
    let held = run.visual_at(1_290) - run.visual_at(1_200);
    assert!(
        held <= Duration::from_millis(40),
        "clock ran {held:?} in the hold"
    );
    assert_tracks(&run, 1_400);
}

/// Degradation and restart (decision `audio/stall-degradation-wallclock`) at 2x: the detached picture runs
/// at 2x on wall-clock time, the restarted stream opens where the map puts
/// the clock's media position, and the map stays one continuous line.
#[test]
fn a_restart_at_two_x_resynchronises_on_the_map() {
    let mut scenario = Scenario::new(5_000);
    scenario.rates = vec![(300, 200)];
    scenario.starve = vec![(1_000, 3_000)];
    scenario.opens = 2;
    let run = run(&scenario);
    assert!(run.fault.is_none(), "{:?}", run.fault);
    assert!(
        run.degraded >= 1 && run.recovered == 1,
        "{} {}",
        run.degraded,
        run.recovered
    );
    // Detached: 0.5 s of wall clock is 1 s of media.
    let detached = run.visual_at(2_500) - run.visual_at(2_000);
    assert!(
        detached.abs_diff(Duration::from_secs(1)) <= Duration::from_millis(30),
        "{detached:?} of media in 0.5 s detached at 2x"
    );
    // The seek lands within one block of media (half a block of output).
    let [(wall, start)] = run.reopens[..] else {
        panic!("{:?}", run.reopens)
    };
    assert!(start.abs_diff(wall) <= BLOCK as u64, "{wall} -> {start}");
    let rates = run.rates();
    assert_eq!(rates, [RATE_ONE, 200]);
    assert_renderer_maps_match(&run);
    assert_tracks(&run, 3_600);
}

/// A rate change while degraded starts one native lead ahead of the wall
/// clock; the detached picture changes slope there.
#[test]
fn a_rate_change_while_degraded_follows_the_wall_clock() {
    let mut scenario = Scenario::new(5_000);
    scenario.rates = vec![(2_000, 300)];
    scenario.starve = vec![(1_000, 3_000)];
    scenario.opens = 2;
    let run = run(&scenario);
    assert!(run.fault.is_none(), "{:?}", run.fault);
    let rates = run.rates();
    assert_eq!(rates, [RATE_ONE, 300]);
    assert_eq!(run.applied, [300]);
    let detached = run.visual_at(2_900) - run.visual_at(2_400);
    assert!(
        detached.abs_diff(Duration::from_millis(1_500)) <= Duration::from_millis(40),
        "{detached:?} of media in 0.5 s detached at 3x"
    );
    assert_renderer_maps_match(&run);
    assert_tracks(&run, 3_600);
}

/// Simulated wall time until a reserve full at 1x holds the depth `rate`
/// needs (`Handoff::reserve_ready`), on the actor's own path: per `TICK` the
/// producer delivers `producer_x` times real time, `fill` admits at most
/// `FILL_BLOCKS` of it, and the native sink takes one tick of output, which
/// the stretcher makes from `rate` times as much media.
fn reserve_fill_time(rate: u16, producer_x: u64) -> Duration {
    use super::super::{PREFIX_FRAMES, RESERVE_FRAMES};
    let gain = Gain::new(1., false).unwrap();
    let block = |epoch: u64, reserve: &Reserve| {
        let (ordinal, media) = reserve.cursor();
        wlr_video::ScenePcmBlock {
            epoch,
            ordinal,
            first_media_frame: media,
            samples: vec![0.25; BLOCK * 2],
        }
    };
    let fill_to = |reserve: &mut Reserve, epoch: u64, frames: usize| {
        while reserve.frames() < frames && reserve.has_credit() {
            let next = block(epoch, reserve);
            assert!(matches!(reserve.admit(next).unwrap(), Admission::Accepted));
        }
    };
    let mut active = Reserve::new(
        SourceKey::new(1, 1).unwrap(),
        gain,
        reserve_cap_frames(RATE_ONE),
    )
    .unwrap();
    fill_to(&mut active, 1, usize::MAX);
    assert!(active.frames() >= RESERVE_FRAMES);
    let mut candidate = Reserve::new(
        SourceKey::new(2, 2).unwrap(),
        gain,
        reserve_cap_frames(RATE_ONE),
    )
    .unwrap();
    fill_to(&mut candidate, 2, PREFIX_FRAMES);
    let mut handoff = Handoff::new(NonZeroU64::new(7).unwrap(), active);
    handoff.prepare(candidate).unwrap();
    handoff.request_rate(rate);

    let tick_frames = frames(TICK) as usize;
    let mut produced = 0;
    let mut admitted = 0;
    let mut due = 0;
    let mut written = 0;
    let mut t = Duration::ZERO;
    while !handoff.reserve_ready() {
        assert!(t < Duration::from_secs(60), "the reserve never fills");
        t += TICK;
        produced += tick_frames * producer_x as usize;
        let mut blocks = 0;
        while blocks < FILL_BLOCKS && admitted + BLOCK <= produced && handoff.active().has_credit()
        {
            let next = block(1, handoff.active());
            assert!(matches!(
                handoff.active_mut().admit(next).unwrap(),
                Admission::Accepted
            ));
            admitted += BLOCK;
            blocks += 1;
        }
        due += tick_frames;
        while written < due {
            match handoff
                .pump(|_, _| Ok(wlr_audio::SubmitStatus::Accepted))
                .unwrap()
            {
                Pump::Accepted { frames } => written += frames,
                other => panic!("the old sound ran dry at {t:?}: {other:?}"),
            }
        }
        handoff.hear(written as u64);
    }
    assert_eq!(
        handoff.stretcher().rate(),
        rate,
        "the old tail plays at the new rate"
    );
    t
}

/// A destructive replacement that raises the rate (decision
/// `audio/independent-rate-at-retirement`) reaches its cut within the manager's
/// bound `handoff_budget`: the actor first fills the reserve to the faster
/// rate's depth, then the replacement takes at most the wall time that depth
/// covers at 1x (`RESERVE_FRAMES`). Checked at the schema's maximum 4x and at
/// Video's 2x, with the producer at the actor's admission ceiling and at the
/// slowest producer the bound assumes (1x faster than the new rate). The
/// fixed 3 s of an unchanged rate leaves no room for the fill at 4x.
#[test]
fn a_raised_rate_fills_its_reserve_within_the_handoff_budget() {
    use super::super::{RESERVE_FRAMES, handoff_budget};
    let replacement = frame_time(RESERVE_FRAMES as u64);
    for rate in [200, wlr_audio::tempo::MAX_RATE] {
        let budget = handoff_budget(RATE_ONE, rate);
        let slowest = u64::from(rate) / u64::from(RATE_ONE) + 1;
        for producer_x in [64, slowest] {
            let fill = reserve_fill_time(rate, producer_x);
            assert!(
                fill + replacement <= budget,
                "{rate}: fill {fill:?} at {producer_x}x + replacement {replacement:?} > {budget:?}"
            );
        }
    }
    let fill = reserve_fill_time(wlr_audio::tempo::MAX_RATE, 64);
    assert!(
        fill + replacement > handoff_budget(RATE_ONE, RATE_ONE),
        "4x at the admission ceiling: fill {fill:?} + replacement {replacement:?}"
    );
}
