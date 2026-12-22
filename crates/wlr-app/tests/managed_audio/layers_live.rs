//! Real-sink probe of the layer mixer: actual output actor, actual producer
//! worker with FFmpeg decoders, actual Pulse stream on an owned null sink.
//! The test is the renderer: it sends script states over the clock socket
//! (stop, restart, volume, pause, resume on every layer) and checks that the
//! hosted media clock stays fresh and nothing faults while the mix changes.
use super::{
    Command, Event, Gain, Output, Recipe, SERVICE_BOUND, SourceKey, Start,
    clock::{MediaClock, monotonic_ns},
    ipc::{Identity, MAX_PACKET, Snapshot, Writer},
    sound_ipc::{self, LayerUpdate},
};
use anyhow::{Context, Result, ensure};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::atomic::AtomicBool,
    thread,
    time::{Duration, Instant},
};
use wlr_script::{SoundPlayState, SoundState};

const TOKEN: &str = "0123456789abcdef0123456789abcdef";

#[test]
#[ignore = "requires WLR_AUDIO_TEST_SINK (owned null sink), WLR_LAYERS_PROBE_PROJECT (a scene with a playlist or script-controlled sound layer) and an isolated XDG_RUNTIME_DIR"]
fn layer_commands_keep_the_hosted_clock_fresh_on_a_real_sink() -> Result<()> {
    let sink = std::env::var("WLR_AUDIO_TEST_SINK").context("owned test sink required")?;
    ensure!(sink.starts_with("wlr_audio_test_"), "refuse non-test sink");
    let project = PathBuf::from(
        std::env::var_os("WLR_LAYERS_PROBE_PROJECT")
            .context("WLR_LAYERS_PROBE_PROJECT required")?,
    );
    let assets = std::env::var_os("WLR_CLOCK_PROBE_ASSETS").map(PathBuf::from);
    let resolved = crate::project_selection::resolve(&project, &BTreeMap::new())?;
    let layers = wlr_content::load_scene_sound_layers_from_project(
        resolved.base_root(),
        assets.as_deref(),
        resolved.project(),
        &AtomicBool::new(false),
    )?;
    ensure!(
        layers.iter().any(|layer| layer.deferred.is_some()),
        "the probe needs the layer mixer: a playlist or script-controlled layer"
    );
    let key = SourceKey::new(1, 1)?;
    let identity = Identity::new(1, TOKEN)?;
    let (clock, socket) = Writer::pair(identity)?;
    socket.set_nonblocking(true)?;
    let mut output = Output::spawn(
        Start {
            key,
            gain: Gain::new(0.3, false)?,
            recipe: Recipe { assets, resolved },
            group: crate::audio::GroupPolicy::new(&project, None)?.client(),
            sink: Some(sink),
            clock,
            rate: wlr_audio::tempo::RATE_ONE,
            muted: false,
            layers: None,
        },
        // Nothing waits on actor events here; the probe polls the clock.
        crate::wake::Waker::new()?,
    )?;

    // Script timeline per layer, seconds after the start: (at, state, volume, starts).
    let script = [
        (2.0, SoundPlayState::Stopped, 1.0, 0),
        (3.0, SoundPlayState::Playing, 1.0, 1),
        (4.0, SoundPlayState::Playing, 0.3, 1),
        (5.0, SoundPlayState::Paused, 0.3, 1),
        (6.0, SoundPlayState::Playing, 0.3, 1),
        (7.0, SoundPlayState::Playing, 0.3, 2),
    ];
    let mut next = 0;
    let mut renderer = MediaClock::default();
    let mut bytes = [0_u8; MAX_PACKET + 1];
    let mut presented = false;
    let mut latest_at = 0_u64;
    let mut max_age_ns = 0_u64;
    let mut publications = 0_u64;
    let mut not_running_after_start = 0_u64;
    let mut sample_faults = 0_u64;
    let mut ended_reports = 0_u64;
    let started = Instant::now();
    let mut result = Ok(());
    while started.elapsed() < Duration::from_secs(9) {
        while let Some(event) = output.event() {
            match event {
                Event::InitialReady(request) if !presented => {
                    output
                        .command(Command::InitialPresented(request))
                        .map_err(|_| anyhow::anyhow!("command queue full"))?;
                    presented = true;
                }
                Event::Fault(fault) => result = Err(anyhow::anyhow!("output fault: {fault}")),
                _ => {}
            }
        }
        if result.is_err() {
            break;
        }
        if let Some(&(at, state, volume, starts)) = script.get(next)
            && started.elapsed() >= Duration::from_secs_f64(at)
        {
            for layer in &layers {
                let update = LayerUpdate {
                    layer: layer.id,
                    state: SoundState {
                        state,
                        volume,
                        starts,
                    },
                };
                sound_ipc::send(&socket, &sound_ipc::encode_update(identity, &update)?)?;
            }
            next += 1;
        }
        loop {
            match socket.recv(&mut bytes) {
                Ok(count) => {
                    if sound_ipc::parse_ended(&bytes[..count], identity)?.is_some() {
                        ended_reports += 1;
                        continue;
                    }
                    let snapshot = Snapshot::parse(&bytes[..count], identity)?;
                    if let Some(observation) = snapshot.clock
                        && observation.at != latest_at
                    {
                        latest_at = observation.at;
                        publications += 1;
                        if started.elapsed() > Duration::from_secs(1) && !observation.running {
                            not_running_after_start += 1;
                        }
                    }
                    renderer.apply(snapshot)?;
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) => return Err(error.into()),
            }
        }
        let now = monotonic_ns()?;
        if latest_at != 0 {
            max_age_ns = max_age_ns.max(now.saturating_sub(latest_at));
        }
        if renderer.sample(now).is_err() {
            sample_faults += 1;
        }
        thread::sleep(Duration::from_millis(2));
    }
    output.stop();
    let deadline = Instant::now() + Duration::from_secs(5);
    while output.poll_join()?.is_none() {
        ensure!(Instant::now() < deadline, "output actor did not join");
        thread::sleep(Duration::from_millis(10));
    }
    eprintln!(
        "layers-probe layers={} publications={publications} max_age_ms={:.1} \
         not_running_after_start={not_running_after_start} sample_faults={sample_faults} \
         ended_reports={ended_reports}",
        layers.len(),
        max_age_ns as f64 / 1e6,
    );
    result?;
    ensure!(publications > 100, "too few clock publications");
    ensure!(
        max_age_ns <= 2 * SERVICE_BOUND.as_nanos() as u64,
        "clock older than 100 ms: {} ms",
        max_age_ns / 1_000_000
    );
    ensure!(
        not_running_after_start == 0,
        "native hold (underrun) while layers changed"
    );
    ensure!(sample_faults == 0, "renderer clock faulted");
    Ok(())
}
