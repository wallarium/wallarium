//! Manual real-stream regression for a native underrun: the production output
//! actor (`Running::tick`) drives an actual Pulse `Playback`; the test plays the
//! CPU producer and withholds PCM twice (right after the native start and in
//! the middle), so the server really runs dry. The renderer endpoint and
//! `MediaClock` check that the clock holds instead of running ahead and that
//! nothing faults. PCM is silent (gain 0) on every sink.
use super::super::{
    clock::{Domain, MediaClock, monotonic_ns},
    ipc::{Identity, MAX_PACKET, Snapshot},
};
use super::*;
use std::time::Duration;

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
const STARVE: Duration = Duration::from_millis(300);
/// Unique native group: never the group of a live wallpaper.
const GROUP: &str = "wlr-audio-live-underrun";
const MIDDLE: Duration = Duration::from_millis(2_000);
const TOTAL: Duration = Duration::from_millis(4_500);

fn sink() -> Option<String> {
    if let Ok(sink) = std::env::var("WLR_AUDIO_TEST_SINK") {
        assert!(sink.starts_with("wlr_audio_test_"), "refuse non-test sink");
        return Some(sink);
    }
    if let Ok(sink) = std::env::var("WLR_AUDIO_TEST_REAL_SINK_SILENT") {
        return Some(sink);
    }
    assert!(
        std::env::var_os("WLR_AUDIO_TEST_DEFAULT_SINK_SILENT").is_some(),
        "WLR_AUDIO_TEST_SINK, WLR_AUDIO_TEST_REAL_SINK_SILENT or WLR_AUDIO_TEST_DEFAULT_SINK_SILENT required"
    );
    None
}

/// The test is the producer: keep the CPU reserve at `target` frames.
fn top_up(actor: &mut Running, ordinal: &mut u64, target: usize) {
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
                samples: vec![0.; BLOCK * 2],
            })
            .expect("test producer PCM");
        assert!(matches!(admitted, Admission::Accepted));
        *ordinal += 1;
    }
}

#[test]
#[ignore = "requires WLR_AUDIO_TEST_SINK (owned null sink), WLR_AUDIO_TEST_REAL_SINK_SILENT or WLR_AUDIO_TEST_DEFAULT_SINK_SILENT, and an isolated XDG_RUNTIME_DIR"]
fn native_underrun_holds_the_clock_and_recovers_on_a_real_stream() {
    let key = SourceKey::new(1, 1).unwrap();
    let identity = Identity::new(1, TOKEN).unwrap();
    let (active_clock, socket) = Writer::pair(identity).unwrap();
    socket.set_nonblocking(true).unwrap();
    // The managed output's own native request and underrun policy.
    let playback = AudioOutput::open(
        PlaybackOptions {
            sink: sink(),
            volume: 0.,
            muted: false,
        },
        GROUP.into(),
        super::super::NATIVE_BUFFER,
        UNDERRUN_POLICY,
    )
    .unwrap();
    let generation = NonZeroU64::new(playback.snapshot().generation).unwrap();
    let (active, release) = Worker::cpu_held(key);
    let (events, event_receiver) = mpsc::sync_channel(64);
    let mut actor = Running {
        initial: key,
        initial_presented: true,
        initial_ready: true,
        active,
        candidate: None,
        retired: Vec::new(),
        path: Path::Started(Box::new(Started {
            handoff: Handoff::new(
                generation,
                Reserve::new(key, Gain::new(0., false).unwrap(), RESERVE_CAP_FRAMES).unwrap(),
            ),
            native: Some(playback),
            episode: None,
        })),
        group: crate::audio::GroupClient::cpu_held(),
        sink: None,
        started: false,
        paused: false,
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
        clock_domain: Domain::new().unwrap(),
        events: Events {
            sender: events,
            wake: crate::wake::Waker::new().unwrap(),
        },
        sound: SoundHub::default(),
        recovery: Recovery::new(Source::Held, Opener::Native),
        rate: RateControl::default(),
    };
    let mut renderer = MediaClock::default();
    let mut bytes = [0_u8; MAX_PACKET + 1];
    let mut ordinal = 0;
    let mut fault = None;
    let mut visual = Duration::ZERO;
    let mut started_at: Option<Instant> = None;
    // (window start, visual at start, visual at end) per starvation window.
    let mut windows: Vec<(Duration, Duration, Option<Duration>)> = Vec::new();
    let mut max_underruns = 0;
    let opened = Instant::now();
    while opened.elapsed() < TOTAL + Duration::from_secs(2) {
        let now = Instant::now();
        let since_start = started_at.map(|at| now - at);
        let starving =
            since_start.is_some_and(|t| t < STARVE || (MIDDLE..MIDDLE + STARVE).contains(&t));
        if let Some(t) = since_start {
            for from in [Duration::ZERO, MIDDLE] {
                if t >= from && !windows.iter().any(|w| w.0 == from) {
                    windows.push((from, visual, None));
                }
                if t >= from + STARVE
                    && let Some(window) = windows.iter_mut().find(|w| w.0 == from)
                    && window.2.is_none()
                {
                    window.2 = Some(visual);
                }
            }
            if t >= TOTAL {
                break;
            }
        }
        top_up(
            &mut actor,
            &mut ordinal,
            if starving { 0 } else { 2 * BLOCK },
        );
        if let Err(error) = actor.tick(now).and_then(|()| actor.reap_retired()) {
            fault.get_or_insert_with(|| format!("{error:#}"));
            break;
        }
        if actor.started && started_at.is_none() {
            started_at = Some(now);
        }
        if let Some(playback) = actor.path.native() {
            max_underruns = max_underruns.max(playback.snapshot().underruns);
        }
        while let Ok(event) = event_receiver.try_recv() {
            if let Event::Fault(message) = event {
                fault.get_or_insert(message);
            }
        }
        loop {
            match socket.recv(&mut bytes) {
                Ok(count) => renderer
                    .apply(Snapshot::parse(&bytes[..count], identity).unwrap())
                    .unwrap(),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) => panic!("clock endpoint: {error}"),
            }
        }
        match renderer.sample(monotonic_ns().unwrap()) {
            Ok(sampled) => {
                assert!(sampled >= visual, "visual time went backwards");
                visual = sampled;
            }
            Err(error) => {
                fault.get_or_insert_with(|| format!("renderer clock: {error:#}"));
            }
        }
        if fault.is_some() {
            break;
        }
        thread::sleep(TICK);
    }
    let running = started_at.expect("native start").elapsed();
    actor.stop();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !actor.retire().unwrap_or(true) {
        assert!(Instant::now() < deadline, "native retirement");
        thread::sleep(Duration::from_millis(5));
    }
    drop(release);
    eprintln!(
        "underrun-live fault={fault:?} underruns={max_underruns} visual={visual:?} \
         running_for={running:?} windows(from, visual_before, visual_after)={windows:?}",
    );
    assert!(fault.is_none(), "actor or renderer fault: {fault:?}");
    assert!(
        max_underruns >= 1,
        "the starvation never reached the server"
    );
    // The clock held while the server was dry: across each 300 ms window it
    // advanced by at most the native lead (100 ms) plus scheduling slack.
    for (from, before, after) in &windows {
        let after = after.expect("window completed");
        assert!(
            after - *before <= Duration::from_millis(200),
            "clock ran {:?} during the starvation window at {from:?}",
            after - *before
        );
    }
    // And it resumed afterwards, close to wall time minus the two holds.
    assert!(
        visual + 2 * STARVE >= running.saturating_sub(Duration::from_millis(400)),
        "clock did not resume: visual {visual:?} after {running:?}"
    );
}

/// Stall tolerance on a real stream: right after the native start the producer
/// stops for `WLR_UNDERRUN_SWEEP_MS` (comma-separated) and the run reports
/// whether the server ran dry. No assertion: a measurement for the report.
#[test]
#[ignore = "requires WLR_UNDERRUN_SWEEP_MS, a sink as above and an isolated XDG_RUNTIME_DIR"]
fn startup_stall_tolerance_sweep_on_a_real_stream() {
    let sweep = std::env::var("WLR_UNDERRUN_SWEEP_MS").expect("WLR_UNDERRUN_SWEEP_MS");
    for stall in sweep
        .split(',')
        .map(|ms| ms.trim().parse::<u64>().expect("stall ms"))
    {
        let stall = Duration::from_millis(stall);
        let key = SourceKey::new(1, 1).unwrap();
        let identity = Identity::new(1, TOKEN).unwrap();
        let (active_clock, _socket) = Writer::pair(identity).unwrap();
        let playback = AudioOutput::open(
            PlaybackOptions {
                sink: sink(),
                volume: 0.,
                muted: false,
            },
            GROUP.into(),
            super::super::NATIVE_BUFFER,
            UNDERRUN_POLICY,
        )
        .unwrap();
        let generation = NonZeroU64::new(playback.snapshot().generation).unwrap();
        let (active, release) = Worker::cpu_held(key);
        let (events, _event_receiver) = mpsc::sync_channel(64);
        let mut actor = Running {
            initial: key,
            initial_presented: true,
            initial_ready: true,
            active,
            candidate: None,
            retired: Vec::new(),
            path: Path::Started(Box::new(Started {
                handoff: Handoff::new(
                    generation,
                    Reserve::new(key, Gain::new(0., false).unwrap(), RESERVE_CAP_FRAMES).unwrap(),
                ),
                native: Some(playback),
                episode: None,
            })),
            group: crate::audio::GroupClient::cpu_held(),
            sink: None,
            started: false,
            paused: false,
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
            clock_domain: Domain::new().unwrap(),
            events: Events {
                sender: events,
                wake: crate::wake::Waker::new().unwrap(),
            },
            sound: SoundHub::default(),
            recovery: Recovery::new(Source::Held, Opener::Native),
            rate: RateControl::default(),
        };
        let mut ordinal = 0;
        let mut started_at: Option<Instant> = None;
        let mut fault = None;
        let mut underruns = 0;
        let opened = Instant::now();
        while opened.elapsed() < Duration::from_secs(4) {
            let now = Instant::now();
            let since = started_at.map(|at| now - at);
            if since.is_some_and(|t| t >= stall + Duration::from_millis(700)) {
                break;
            }
            let starving = since.is_some_and(|t| t < stall);
            top_up(
                &mut actor,
                &mut ordinal,
                if starving { 0 } else { 2 * BLOCK },
            );
            if let Err(error) = actor.tick(now) {
                fault = Some(format!("{error:#}"));
                break;
            }
            if actor.started && started_at.is_none() {
                started_at = Some(now);
            }
            if let Some(playback) = actor.path.native() {
                underruns = underruns.max(playback.snapshot().underruns);
            }
            thread::sleep(TICK);
        }
        actor.stop();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !actor.retire().unwrap_or(true) {
            assert!(Instant::now() < deadline, "native retirement");
            thread::sleep(Duration::from_millis(5));
        }
        drop(release);
        eprintln!(
            "stall-sweep stall_ms={} underruns={underruns} fault={fault:?}",
            stall.as_millis()
        );
    }
}
