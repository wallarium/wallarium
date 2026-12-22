//! Real-sink probe of the hosted media clock publication path: actual managed
//! output actor, actual Pulse playback, the renderer-side datagram endpoint and
//! the renderer `MediaClock` freshness check, sampled far faster than any frame.
use super::{
    Command, Event, Gain, Output, Recipe, SERVICE_BOUND, SourceKey, Start,
    clock::{MediaClock, monotonic_ns},
    ipc::{Identity, MAX_PACKET, Snapshot, Writer},
};
use anyhow::{Context, Result, ensure};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
/// Explicit playback group: the project's own group may be owned by a live
/// wallpaper, and the native group fence would (rightly) refuse to open.
const PROBE_GROUP: &str = "wlr-audio-probe";

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

#[derive(Default)]
struct Stats {
    samples: u64,
    sample_faults: u64,
    max_age_ns: u64,
    ages_over_100ms: u64,
    max_publication_gap_ns: u64,
    max_arrival_age_ns: u64,
    /// Largest advance of the renderer clock from a pause request to the resume.
    max_pause_advance: Duration,
    publications: u64,
    first_fault: Option<String>,
}

#[test]
#[ignore = "requires WLR_AUDIO_TEST_SINK (owned null sink), WLR_CLOCK_PROBE_PROJECT and an isolated XDG_RUNTIME_DIR"]
fn hosted_clock_stays_fresh_on_a_real_sink_through_pause_cycles() -> Result<()> {
    let sink = std::env::var("WLR_AUDIO_TEST_SINK").context("owned test sink required")?;
    ensure!(sink.starts_with("wlr_audio_test_"), "refuse non-test sink");
    let project = PathBuf::from(
        std::env::var_os("WLR_CLOCK_PROBE_PROJECT").context("WLR_CLOCK_PROBE_PROJECT required")?,
    );
    let assets = std::env::var_os("WLR_CLOCK_PROBE_ASSETS").map(PathBuf::from);
    let seconds = env_u64("WLR_CLOCK_PROBE_SECS", 60);
    let pause_every = env_u64("WLR_CLOCK_PROBE_PAUSE_MS", 0);
    let load = env_u64("WLR_CLOCK_PROBE_LOAD_THREADS", 0);

    let resolved = crate::project_selection::resolve(&project, &BTreeMap::new())?;
    let key = SourceKey::new(1, 1)?;
    let identity = Identity::new(1, TOKEN)?;
    let (clock, socket) = Writer::pair(identity)?;
    socket.set_nonblocking(true)?;
    let mut output = Output::spawn(
        Start {
            key,
            gain: Gain::new(0.3, false)?,
            recipe: Recipe { assets, resolved },
            group: crate::audio::GroupPolicy::new(&project, Some(PROBE_GROUP))?.client(),
            sink: Some(sink),
            clock,
            rate: wlr_audio::tempo::RATE_ONE,
            muted: false,
            layers: None,
        },
        // Nothing waits on actor events here; the probe polls the clock.
        crate::wake::Waker::new()?,
    )?;

    let stop_load = Arc::new(AtomicBool::new(false));
    let loaders: Vec<_> = (0..load)
        .map(|_| {
            let stop = Arc::clone(&stop_load);
            thread::spawn(move || {
                let mut x = 0_u64;
                while !stop.load(Ordering::Relaxed) {
                    x = std::hint::black_box(
                        x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1),
                    );
                }
            })
        })
        .collect();

    let mut renderer = MediaClock::default();
    let mut stats = Stats::default();
    let mut bytes = [0_u8; MAX_PACKET + 1];
    let mut latest_at = 0_u64;
    let mut latest_arrival = 0_u64;
    // A stopped clock is published at the slower paused period.
    let mut latest_running = false;
    let mut paused_position = Duration::ZERO;
    // (arrival, ordinal, at, running) of every datagram, for gap forensics.
    let mut arrivals: std::collections::VecDeque<(u64, u64, u64, bool)> =
        std::collections::VecDeque::new();
    let mut resends = 0_u64;
    let mut presented = false;
    let mut paused = false;
    let mut toggled = Instant::now();
    let started = Instant::now();
    let mut result = Ok(());
    while started.elapsed() < Duration::from_secs(seconds) {
        while let Some(event) = output.event() {
            match event {
                Event::InitialReady(request) if !presented => {
                    output
                        .command(Command::InitialPresented(request))
                        .map_err(|_| anyhow::anyhow!("command queue full"))?;
                    presented = true;
                }
                Event::Fault(fault) => {
                    result = Err(anyhow::anyhow!("output fault: {fault}"));
                }
                _ => {}
            }
        }
        if result.is_err() {
            break;
        }
        if pause_every != 0 && toggled.elapsed() >= Duration::from_millis(pause_every) {
            let position = renderer.sample(monotonic_ns()?)?;
            if paused {
                stats.max_pause_advance = stats
                    .max_pause_advance
                    .max(position.saturating_sub(paused_position));
            }
            paused_position = position;
            paused = !paused;
            toggled = Instant::now();
            output
                .command(Command::Pause(paused))
                .map_err(|_| anyhow::anyhow!("command queue full"))?;
        }
        loop {
            match socket.recv(&mut bytes) {
                Ok(count) => {
                    let snapshot = Snapshot::parse(&bytes[..count], identity)?;
                    let now = monotonic_ns()?;
                    if let Some(observation) = snapshot.clock {
                        arrivals.push_back((
                            now,
                            snapshot.ordinal,
                            observation.at,
                            observation.running,
                        ));
                        if arrivals.len() > 8 {
                            arrivals.pop_front();
                        }
                        resends += u64::from(observation.at == latest_at);
                    }
                    if let Some(observation) = snapshot.clock
                        && observation.at != latest_at
                    {
                        if latest_arrival != 0 && latest_running {
                            let gap = now - latest_arrival;
                            stats.max_publication_gap_ns = stats.max_publication_gap_ns.max(gap);
                            if gap > 80_000_000 {
                                let base = arrivals.front().map_or(0, |a| a.0);
                                eprintln!(
                                    "clock-gap t={:.3}s gap_ms={:.1} recent(arrival_ms,ordinal,evidence_age_ms,running)={:?}",
                                    started.elapsed().as_secs_f64(),
                                    gap as f64 / 1e6,
                                    arrivals
                                        .iter()
                                        .map(|(t, o, at, r)| (
                                            (t - base) as f64 / 1e6,
                                            *o,
                                            (t.saturating_sub(*at)) as f64 / 1e6,
                                            *r
                                        ))
                                        .collect::<Vec<_>>()
                                );
                            }
                        }
                        stats.max_arrival_age_ns = stats
                            .max_arrival_age_ns
                            .max(now.saturating_sub(observation.at));
                        stats.publications += 1;
                        latest_at = observation.at;
                        latest_arrival = now;
                        latest_running = observation.running;
                    }
                    renderer.apply(snapshot)?;
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) => return Err(error.into()),
            }
        }
        let now = monotonic_ns()?;
        if latest_running {
            let age = now.saturating_sub(latest_at);
            stats.max_age_ns = stats.max_age_ns.max(age);
            stats.ages_over_100ms += u64::from(age > 100_000_000);
        }
        stats.samples += 1;
        if let Err(error) = renderer.sample(now) {
            stats.sample_faults += 1;
            stats
                .first_fault
                .get_or_insert_with(|| format!("{error:#}"));
        }
        thread::sleep(Duration::from_millis(2));
    }
    stop_load.store(true, Ordering::Relaxed);
    for loader in loaders {
        let _ = loader.join();
    }
    output.stop();
    let deadline = Instant::now() + Duration::from_secs(5);
    while output.poll_join()?.is_none() {
        ensure!(Instant::now() < deadline, "output actor did not join");
        thread::sleep(Duration::from_millis(10));
    }
    eprintln!(
        "clock-probe secs={seconds} pause_ms={pause_every} load={load} samples={} resends={resends} publications={} max_age_ms={:.1} ages_over_100ms={} max_publication_gap_ms={:.1} max_arrival_age_ms={:.1} max_pause_advance_ms={:.1} sample_faults={} first_fault={:?}",
        stats.samples,
        stats.publications,
        stats.max_age_ns as f64 / 1e6,
        stats.ages_over_100ms,
        stats.max_publication_gap_ns as f64 / 1e6,
        stats.max_arrival_age_ns as f64 / 1e6,
        stats.max_pause_advance.as_secs_f64() * 1e3,
        stats.sample_faults,
        stats.first_fault,
    );
    result?;
    ensure!(
        stats.publications > 0,
        "no native clock observation arrived"
    );
    // The publisher contract alone keeps every observation inside the old,
    // strict 100 ms renderer bound; tolerance in the renderer is not needed.
    ensure!(
        stats.max_age_ns <= 2 * SERVICE_BOUND.as_nanos() as u64
            && stats.max_publication_gap_ns <= 80_000_000,
        "native clock publication gap: max age {} ms, max gap {} ms",
        stats.max_age_ns / 1_000_000,
        stats.max_publication_gap_ns / 1_000_000
    );
    ensure!(
        stats.sample_faults == 0,
        "renderer clock faulted: {:?}",
        stats.first_fault
    );
    Ok(())
}

/// Where a real-stream probe may play. An owned null sink, or the default
/// device only when the managed gain is forced to zero (silent PCM; the
/// device and other streams are never touched).
fn probe_sink() -> Result<Option<String>> {
    if std::env::var_os("WLR_AUDIO_TEST_DEFAULT_SINK_SILENT").is_some() {
        return Ok(None);
    }
    // A named real device (for example a suspended laptop speaker) with the
    // same silent-PCM guarantee: the probe never changes any sink volume.
    if let Ok(sink) = std::env::var("WLR_AUDIO_TEST_REAL_SINK_SILENT") {
        return Ok(Some(sink));
    }
    let sink = std::env::var("WLR_AUDIO_TEST_SINK").context(
        "WLR_AUDIO_TEST_SINK (owned null sink) or WLR_AUDIO_TEST_DEFAULT_SINK_SILENT required",
    )?;
    ensure!(sink.starts_with("wlr_audio_test_"), "refuse non-test sink");
    Ok(Some(sink))
}

/// Repeated cold starts of the actual actor and Pulse stream. Each start must
/// reach a running published clock and keep it for `WLR_UNDERRUN_PROBE_HOLD_MS`
/// without an actor fault or a renderer clock fault.
#[test]
#[ignore = "requires WLR_AUDIO_TEST_SINK or WLR_AUDIO_TEST_DEFAULT_SINK_SILENT, WLR_CLOCK_PROBE_PROJECT and an isolated XDG_RUNTIME_DIR"]
fn cold_starts_survive_native_startup_on_a_real_stream() -> Result<()> {
    let sink = probe_sink()?;
    let project = PathBuf::from(
        std::env::var_os("WLR_CLOCK_PROBE_PROJECT").context("WLR_CLOCK_PROBE_PROJECT required")?,
    );
    let assets = std::env::var_os("WLR_CLOCK_PROBE_ASSETS").map(PathBuf::from);
    let starts = env_u64("WLR_UNDERRUN_PROBE_STARTS", 10);
    let hold = Duration::from_millis(env_u64("WLR_UNDERRUN_PROBE_HOLD_MS", 3_000));
    let idle = Duration::from_millis(env_u64("WLR_UNDERRUN_PROBE_IDLE_MS", 0));
    let load = env_u64("WLR_CLOCK_PROBE_LOAD_THREADS", 0);
    let stop_load = Arc::new(AtomicBool::new(false));
    let loaders: Vec<_> = (0..load)
        .map(|_| {
            let stop = Arc::clone(&stop_load);
            thread::spawn(move || {
                let mut x = 0_u64;
                while !stop.load(Ordering::Relaxed) {
                    x = std::hint::black_box(
                        x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1),
                    );
                }
            })
        })
        .collect();
    let mut faults = Vec::new();
    for start in 1..=starts {
        let resolved = crate::project_selection::resolve(&project, &BTreeMap::new())?;
        let key = SourceKey::new(start, 1)?;
        let identity = Identity::new(start, TOKEN)?;
        let (clock, socket) = Writer::pair(identity)?;
        socket.set_nonblocking(true)?;
        let mut output = Output::spawn(
            Start {
                key,
                // Silent PCM: the probe may run on the user's default device.
                gain: Gain::new(0., false)?,
                recipe: Recipe {
                    assets: assets.clone(),
                    resolved,
                },
                group: crate::audio::GroupPolicy::new(&project, Some(PROBE_GROUP))?.client(),
                sink: sink.clone(),
                clock,
                rate: wlr_audio::tempo::RATE_ONE,
                muted: false,
                layers: None,
            },
            // Nothing waits on actor events here; the probe polls the clock.
            crate::wake::Waker::new()?,
        )?;
        let mut renderer = MediaClock::default();
        let mut bytes = [0_u8; MAX_PACKET + 1];
        let opened = Instant::now();
        let mut running_since: Option<Instant> = None;
        let mut fault = None;
        while running_since.is_none_or(|at| at.elapsed() < hold)
            && opened.elapsed() < hold + Duration::from_secs(10)
        {
            while let Some(event) = output.event() {
                match event {
                    Event::InitialReady(request) => output
                        .command(Command::InitialPresented(request))
                        .map_err(|_| anyhow::anyhow!("command queue full"))?,
                    Event::Fault(message) => fault = Some(message),
                    _ => {}
                }
            }
            if fault.is_some() {
                break;
            }
            loop {
                match socket.recv(&mut bytes) {
                    Ok(count) => {
                        let snapshot = Snapshot::parse(&bytes[..count], identity)?;
                        if running_since.is_none()
                            && snapshot.clock.is_some_and(|clock| clock.running)
                        {
                            running_since = Some(Instant::now());
                        }
                        renderer.apply(snapshot)?;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(error) => return Err(error.into()),
                }
            }
            if let Err(error) = renderer.sample(monotonic_ns()?) {
                fault.get_or_insert_with(|| format!("renderer clock: {error:#}"));
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        let visual = renderer.sample(monotonic_ns()?).ok();
        output.stop();
        let deadline = Instant::now() + Duration::from_secs(5);
        while output.poll_join()?.is_none() {
            ensure!(Instant::now() < deadline, "output actor did not join");
            thread::sleep(Duration::from_millis(10));
        }
        eprintln!(
            "underrun-probe start={start} running_after_ms={:?} visual={visual:?} fault={fault:?}",
            running_since.map(|at| at.duration_since(opened).as_millis()),
        );
        if running_since.is_none() && fault.is_none() {
            fault = Some("no running clock before the probe deadline".into());
        }
        if let Some(fault) = fault {
            faults.push((start, fault));
        }
        // Lets an idle real device suspend again before the next cold start.
        thread::sleep(idle);
    }
    stop_load.store(true, Ordering::Relaxed);
    for loader in loaders {
        let _ = loader.join();
    }
    eprintln!(
        "underrun-probe starts={starts} hold_ms={} faulted={}",
        hold.as_millis(),
        faults.len()
    );
    ensure!(faults.is_empty(), "faulted cold starts: {faults:?}");
    Ok(())
}
