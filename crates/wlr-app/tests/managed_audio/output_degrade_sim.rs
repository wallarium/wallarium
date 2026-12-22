//! Starvation rule (decision `audio/stall-degradation-wallclock`), deterministic: the production output actor
//! (`Running::tick`) on injected time, simulated native sinks with the `Hold`
//! contract, the real renderer datagram endpoint and the renderer
//! `MediaClock`. The producer is the test: it fills the active reserve (to its
//! cap while the actor restarts the path, "just in time" otherwise) or
//! withholds PCM in starvation windows. Native opens come from a list, a
//! failed open is a backend that is unavailable.
use super::super::{
    clock::{Domain, MediaClock},
    ipc::{Identity, MAX_PACKET, Snapshot},
};
use super::*;
use std::collections::VecDeque;
use wlr_audio::SimulatedOutput;

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
const STEP: Duration = Duration::from_micros(100);
const NATIVE_EVERY: Duration = Duration::from_millis(7);
const READER_WAKE: Duration = Duration::from_millis(5);
const SAMPLE_EVERY: Duration = Duration::from_millis(1);

/// One native open the actor will get, in order.
enum Open {
    Ok,
    Fail(&'static str),
}

struct Scenario {
    /// Producer withheld in these windows (ms of simulated time).
    starve: Vec<(u64, u64)>,
    opens: Vec<Open>,
    total: Duration,
}

#[derive(Default)]
struct Run {
    fault: Option<(Duration, String)>,
    /// (time, reason, attempt, since_ms)
    degraded: Vec<(Duration, DegradeReason, u32, u64)>,
    /// (time, degraded_ms, attempts)
    recovered: Vec<(Duration, u64, u32)>,
    cuts: usize,
    /// (time, wall-clock logical frame, logical frame the new stream starts at)
    reopens: Vec<(Duration, u64, u64)>,
    opened_muted: Vec<bool>,
    /// Renderer visual time sampled every millisecond.
    visual: Vec<(Duration, Duration)>,
    /// Raw clock datagrams that carried the `detached` flag.
    detached_datagrams: usize,
    /// Logical audible time of the last opened stream at the end.
    audible: Duration,
    underruns: u64,
}

impl Run {
    fn visual_at(&self, ms: u64) -> Duration {
        self.visual
            .iter()
            .rev()
            .find(|(t, _)| *t <= Duration::from_millis(ms))
            .map(|(_, visual)| *visual)
            .expect("sampled")
    }
    fn last_visual(&self) -> Duration {
        self.visual.last().expect("sampled").1
    }
}

/// The test producer: admit constant PCM to the active reserve up to `target`.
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

fn run(scenario: Scenario) -> Run {
    run_with_mute(scenario, None)
}

fn run_with_mute(scenario: Scenario, mute_at: Option<Duration>) -> Run {
    let base = Instant::now();
    let key = SourceKey::new(1, 1).unwrap();
    let identity = Identity::new(1, TOKEN).unwrap();
    let (active_clock, socket) = Writer::pair(identity).unwrap();
    socket.set_nonblocking(true).unwrap();
    let mut sinks = Vec::new();
    let outputs = scenario
        .opens
        .iter()
        .map(|open| match open {
            Open::Ok => {
                let sink = SimulatedOutput::new(base).unwrap();
                sinks.push(sink.clone());
                Ok(sink)
            }
            Open::Fail(reason) => Err((*reason).to_owned()),
        })
        .collect();
    // A held worker whose gate is already released, like `Source::Held`: a
    // restart retires it, and its join must not wait for the test's end
    // (the cleanup deadline runs on real time).
    let (active, _) = Worker::cpu_held(key);
    let (events, receiver) = mpsc::sync_channel(64);
    let domain = || Domain::from_bracket(base, 1_000_000_000_000, base).unwrap();
    let renderer_domain = domain();
    // The actor starts before its first native open, as in production.
    let mut actor = Running {
        initial: key,
        initial_presented: true,
        initial_ready: true,
        standing_since: None,
        active,
        path: Path::Initial(
            Reserve::new(key, Gain::new(1., false).unwrap(), RESERVE_CAP_FRAMES).unwrap(),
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
        rate: RateControl::default(),
    };

    let mut renderer = MediaClock::default();
    let mut pending = VecDeque::new();
    let mut run = Run::default();
    let mut visual = Duration::ZERO;
    let mut bytes = [0_u8; MAX_PACKET + 1];
    let mut next_tick = Duration::ZERO;
    let mut next_native = Duration::from_millis(3);
    let mut next_reader = Duration::from_millis(2);
    let mut next_sample = Duration::ZERO;
    let mut mute_at = mute_at;
    let mut t = Duration::ZERO;
    while t <= scenario.total && run.fault.is_none() {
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
            if mute_at.is_some_and(|at| t >= at) {
                actor.command(Command::SetMuted(true)).unwrap();
                assert!(actor.path.native().is_some() && sinks[0].gain().1);
                mute_at = None;
            }
            let target = if starving {
                0
            } else if actor.path.degraded() {
                RESERVE_CAP_FRAMES
            } else {
                2 * BLOCK
            };
            top_up_to(&mut actor, target);
            for sink in &sinks {
                sink.set_now(now);
            }
            let reopening = actor.path.native().is_none();
            if let Err(error) = actor.tick(now).and_then(|()| actor.reap_retired()) {
                actor.fail(error);
            }
            if reopening && actor.path.native().is_some() {
                run.opened_muted
                    .push(sinks[run.opened_muted.len()].gain().1);
            }
            if reopening
                && actor.path.native().is_some()
                && let Some(episode) = actor.path.episode()
            {
                run.reopens.push((
                    t,
                    episode.wall.position(now),
                    actor.path.handoff().unwrap().native_base(),
                ));
            }
            while let Ok(event) = receiver.try_recv() {
                match event {
                    Event::Fault(fault) => {
                        run.fault.get_or_insert((t, fault));
                    }
                    Event::Cut(_) => run.cuts += 1,
                    Event::AudioHealth { health, .. } => match health {
                        AudioHealth::Degraded {
                            reason,
                            since_ms,
                            attempt,
                        } => run.degraded.push((t, reason, attempt, since_ms)),
                        AudioHealth::Recovered {
                            degraded_ms,
                            attempts,
                        } => run.recovered.push((t, degraded_ms, attempts)),
                    },
                    _ => {}
                }
            }
            loop {
                match socket.recv(&mut bytes) {
                    Ok(count) => {
                        let datagram = &bytes[..count];
                        if datagram.windows(8).any(|window| window == b"detached") {
                            run.detached_datagrams += 1;
                        }
                        pending.push_back(
                            Snapshot::parse(datagram, identity).expect("valid clock datagram"),
                        );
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
            run.visual.push((t, sampled));
            next_sample += SAMPLE_EVERY;
        }
        t += STEP;
    }
    for sink in &sinks {
        sink.advance(base + t);
        run.underruns += sink.underruns();
    }
    let started_at = actor
        .path
        .handoff()
        .map_or(0, |handoff| handoff.native_base());
    if let Some(sink) = sinks.last() {
        run.audible = frame_time(started_at) + sink.position();
    }
    eprintln!(
        "degrade-sim starve={:?} fault={:?} degraded={:?} recovered={:?} reopens={:?} \
         cuts={} detached_datagrams={} underruns={} audible={:?} visual={:?}",
        scenario.starve,
        run.fault,
        run.degraded,
        run.recovered,
        run.reopens,
        run.cuts,
        run.detached_datagrams,
        run.underruns,
        run.audible,
        run.visual.last().map(|(_, visual)| visual)
    );
    run
}

fn ms(value: u64) -> Duration {
    Duration::from_millis(value)
}

#[test]
fn native_reopen_keeps_desktop_mute_while_playback_time_advances() {
    let run = run_with_mute(
        Scenario {
            starve: vec![(1_000, 4_000)],
            opens: vec![Open::Ok, Open::Ok],
            total: Duration::from_secs(6),
        },
        Some(ms(500)),
    );
    assert!(run.fault.is_none(), "{:?}", run.fault);
    assert_eq!(run.opened_muted, [false, true]);
    assert_eq!(run.recovered.len(), 1);
    assert!(run.audible > ms(5_000));
}

/// A short stall (0.3 s) stays a Hold: the clock waits for the sound, no
/// degradation is reported, the picture and the audio stay in sync. The
/// healthy path publishes no `detached` flag at all (byte-identical clock).
#[test]
fn a_short_stall_holds_the_clock_without_degrading() {
    let run = run(Scenario {
        starve: vec![(1_000, 1_300)],
        opens: vec![Open::Ok],
        total: Duration::from_secs(3),
    });
    assert!(run.fault.is_none(), "{:?}", run.fault);
    assert!(run.degraded.is_empty(), "{:?}", run.degraded);
    assert!(run.recovered.is_empty(), "{:?}", run.recovered);
    assert!(run.underruns >= 1, "the stall really ran the server dry");
    assert_eq!(run.detached_datagrams, 0);
    assert_eq!(run.cuts, 1);
    // The picture held while the server was dry instead of running ahead.
    let held = run.visual_at(1_290) - run.visual_at(1_200);
    assert!(held <= ms(20), "clock ran {held:?} through the hold");
    assert!(
        run.last_visual().abs_diff(run.audible) <= ms(20),
        "visual {:?} vs audible {:?}",
        run.last_visual(),
        run.audible
    );
}

/// A long stall (3 s): Hold for 0.5 s, then Degraded; the picture runs on
/// wall-clock time, monotonic; the restarted stream opens at the clock's
/// position (the seek lands within one block) and Recovered follows once.
#[test]
fn a_long_stall_degrades_runs_on_wall_clock_and_resynchronises() {
    let run = run(Scenario {
        starve: vec![(1_000, 4_000)],
        opens: vec![Open::Ok, Open::Ok],
        total: Duration::from_secs(6),
    });
    assert!(run.fault.is_none(), "{:?}", run.fault);
    // The server ran dry once the 150 ms lead and the 20 ms reserve played
    // (~1170 ms); the hold lasted DEGRADE_AFTER, then one Degraded.
    assert_eq!(run.degraded.len(), 1, "{:?}", run.degraded);
    let (at, reason, attempt, since_ms) = run.degraded[0];
    assert_eq!((reason, attempt, since_ms), (DegradeReason::Starved, 1, 0));
    assert!(
        at >= ms(1_000) + MAX_OUTPUT_LEAD + DEGRADE_AFTER && at <= ms(1_740),
        "degraded at {at:?}"
    );
    // Before it the clock held (synchronisation first).
    let held = run.visual_at(1_640) - run.visual_at(1_250);
    assert!(held <= ms(20), "clock ran {held:?} through the hold");
    // Degraded: the picture does not stand, it follows wall-clock time.
    let ran = run.visual_at(3_900) - run.visual_at(1_800);
    assert!(
        ran.abs_diff(ms(2_100)) <= ms(10),
        "picture advanced {ran:?} over 2.1 s of wall-clock time"
    );
    // Resynchronised by a seek to the clock position, within one block.
    assert_eq!(run.reopens.len(), 1, "{:?}", run.reopens);
    let (reopened, wall, start) = run.reopens[0];
    assert!(
        reopened >= ms(4_000) && reopened <= ms(4_020),
        "{reopened:?}"
    );
    assert!(
        wall.abs_diff(start) <= BLOCK as u64,
        "seek to frame {start}, clock at {wall}"
    );
    assert_eq!(run.recovered.len(), 1, "{:?}", run.recovered);
    let (recovered, degraded_ms, attempts) = run.recovered[0];
    assert_eq!(attempts, 1);
    assert!(recovered <= ms(4_100), "recovered at {recovered:?}");
    assert!(
        degraded_ms.abs_diff(millis(recovered - at)) <= 1,
        "{degraded_ms} ms"
    );
    // After the recovery the picture follows the audible position again.
    assert!(
        run.last_visual().abs_diff(run.audible) <= ms(20),
        "visual {:?} vs audible {:?}",
        run.last_visual(),
        run.audible
    );
    // One media cut only: the restart keeps the renderer's timeline.
    assert_eq!(run.cuts, 1);
}

/// The backend is unavailable when the stream opens, and once more on the
/// first reopen: Degraded on entry, a retry after the backoff (attempt 2),
/// then Recovered. The picture runs from the start on wall-clock time.
#[test]
fn an_unavailable_backend_degrades_then_retries() {
    let run = run(Scenario {
        starve: Vec::new(),
        opens: vec![
            Open::Fail("connection refused"),
            Open::Fail("connection refused"),
            Open::Ok,
        ],
        total: Duration::from_secs(3),
    });
    assert!(run.fault.is_none(), "{:?}", run.fault);
    let attempts: Vec<_> = run
        .degraded
        .iter()
        .map(|(at, reason, attempt, _)| (*attempt, *reason, *at))
        .collect();
    assert_eq!(attempts.len(), 2, "{attempts:?}");
    assert_eq!(
        (attempts[0].0, attempts[0].1),
        (1, DegradeReason::BackendUnavailable)
    );
    assert!(attempts[0].2 <= ms(10), "{attempts:?}");
    assert_eq!(
        (attempts[1].0, attempts[1].1),
        (2, DegradeReason::BackendUnavailable)
    );
    // The first reopen fails right away; the second waits the shared
    // reopen delay after one attempt.
    let backoff = wlr_audio::reopen::delay(1);
    let retry = attempts[1].2 - attempts[0].2;
    assert!(
        retry >= backoff && retry <= backoff + ms(20),
        "retry after {retry:?}"
    );
    assert_eq!(run.recovered.len(), 1, "{:?}", run.recovered);
    assert_eq!(run.recovered[0].2, 2);
    // No native stream yet, still one cut, and the picture runs.
    assert_eq!(run.cuts, 1);
    assert!(
        run.visual_at(900).abs_diff(ms(900)) <= ms(10),
        "{:?}",
        run.visual_at(900)
    );
    assert!(
        run.last_visual().abs_diff(run.audible) <= ms(20),
        "visual {:?} vs audible {:?}",
        run.last_visual(),
        run.audible
    );
}

/// `ATTEMPT_LIMIT` consecutive failed restarts end the actor's own recovery
/// with a fault whose reason says the attempts are exhausted; until then the
/// picture keeps running.
#[test]
fn consecutive_failed_restarts_fault_as_attempts_exhausted() {
    let run = run(Scenario {
        starve: Vec::new(),
        opens: (0..=ATTEMPT_LIMIT)
            .map(|_| Open::Fail("connection refused"))
            .collect(),
        total: Duration::from_secs(6),
    });
    let (at, fault) = run.fault.as_ref().expect("exhausted attempts fault");
    assert!(fault.contains("attempts exhausted"), "{fault}");
    // Each simulated reopen fails on the tick after its attempt begins.
    // The shared policy waits 500 ms and then 1 s from those failures.
    let second_attempt = TICK + ms(500);
    let third_attempt = second_attempt + TICK + ms(1_000);
    assert_eq!(
        run.degraded
            .iter()
            .map(|&(at, _, attempt, _)| (attempt, at))
            .collect::<Vec<_>>(),
        [(1, Duration::ZERO), (2, second_attempt), (3, third_attempt)]
    );
    assert!(run.recovered.is_empty());
    assert_eq!(*at, third_attempt + TICK, "fault at {at:?}");
    assert!(
        run.last_visual().abs_diff(*at) <= ms(10),
        "picture {:?} at the fault {at:?}",
        run.last_visual()
    );
}

/// `count` short starvations (1 s each, every `every_s` seconds from 10 s),
/// each long enough to degrade and each recovered by one reopen.
fn flapping(count: u64, every_s: u64) -> Run {
    let starve: Vec<(u64, u64)> = (0..count)
        .map(|index| {
            let from = 10_000 + index * every_s * 1_000;
            (from, from + 1_000)
        })
        .collect();
    let last = starve.last().map_or(0, |(_, to)| *to);
    run(Scenario {
        starve,
        opens: (0..=count).map(|_| Open::Ok).collect(),
        total: ms(last + 2_000),
    })
}

/// Six degraded episodes within five modelled minutes: each one recovers,
/// but the sixth entry faults as "audio flapping" (more than `FLAP_LIMIT`
/// within `FLAP_WINDOW`); the picture ran throughout.
#[test]
fn six_episodes_within_the_window_fault_as_flapping() {
    let run = flapping(FLAP_LIMIT as u64 + 1, 50);
    let (at, fault) = run.fault.clone().expect("flapping fault");
    assert!(fault.contains("audio flapping"), "{fault}");
    assert_eq!(run.degraded.len(), FLAP_LIMIT, "{:?}", run.degraded);
    assert_eq!(run.recovered.len(), FLAP_LIMIT, "{:?}", run.recovered);
    // The sixth starvation (from 260 s) faults once its hold reaches 0.5 s.
    assert!(at >= ms(260_500) && at <= ms(261_000), "fault at {at:?}");
    // Media time lags wall time only by the short holds (about 0.5 s each).
    assert!(
        run.last_visual() >= at - ms(6 * 600),
        "{:?} at {at:?}",
        run.last_visual()
    );
}

/// Five episodes within the window, or six spread wider than the window:
/// each recovers and none is a fault.
#[test]
fn five_episodes_or_sparser_ones_do_not_fault() {
    let five = flapping(FLAP_LIMIT as u64, 50);
    assert!(five.fault.is_none(), "{:?}", five.fault);
    assert_eq!(five.degraded.len(), FLAP_LIMIT);
    assert_eq!(five.recovered.len(), FLAP_LIMIT);
    // 61 s apart: the first entry leaves the 300 s window before the sixth.
    let sparse = flapping(FLAP_LIMIT as u64 + 1, 61);
    assert!(sparse.fault.is_none(), "{:?}", sparse.fault);
    assert_eq!(sparse.degraded.len(), FLAP_LIMIT + 1);
    assert_eq!(sparse.recovered.len(), FLAP_LIMIT + 1);
    assert!(
        sparse.last_visual().abs_diff(sparse.audible) <= ms(20),
        "visual {:?} vs audible {:?}",
        sparse.last_visual(),
        sparse.audible
    );
}
