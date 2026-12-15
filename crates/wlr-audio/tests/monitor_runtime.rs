//! Monitor lifecycle tests against fixtures in the gate's isolated Pulse server.

use std::{
    thread,
    time::{Duration, Instant},
};
use wlr_audio::test_support::{self, OwnedModule, OwnedNullSink, pactl};
use wlr_audio::{MonitorCapture, MonitorTarget, SpectrumSnapshot, SpectrumState};

fn until(
    capture: &MonitorCapture,
    predicate: impl Fn(&SpectrumSnapshot) -> bool,
) -> SpectrumSnapshot {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let snapshot = capture.snapshot(Instant::now());
        if predicate(&snapshot) {
            return snapshot;
        }
        assert!(
            Instant::now() < deadline,
            "monitor timeout: {snapshot:?}, {:?}",
            capture.failure_reason()
        );
        thread::sleep(Duration::from_millis(5));
    }
}
fn zero(snapshot: &SpectrumSnapshot) {
    assert_eq!(snapshot.left, [0.; 64]);
    assert_eq!(snapshot.right, [0.; 64]);
    assert_eq!(snapshot.rms, [0.; 2]);
    assert_eq!(snapshot.peak, [0.; 2]);
}
#[test]
#[ignore = "needs the gate's isolated Pulse server (PULSE_SERVER) for its own sink and source"]
fn owned_monitor_disconnect_reconnect_and_input_rejection() {
    let server = test_support::server().expect("the gate's Pulse server");
    let default_sink = pactl(&server, &["get-default-sink"]).expect("pactl");
    let default_source = pactl(&server, &["get-default-source"]).expect("pactl");
    let mut sink = OwnedNullSink::create(format!("wlr_audio_test_monitor_{}", std::process::id()))
        .expect("create owned sink");
    let mut capture = MonitorCapture::new(MonitorTarget::Sink(sink.name.clone())).unwrap();
    let initial = until(&capture, |s| s.state == SpectrumState::Fresh);
    zero(&initial);
    sink.unload().expect("unload owned sink");
    let loss_started = Instant::now();
    let unavailable = until(&capture, |s| {
        s.state == SpectrumState::Unavailable && capture.failure_reason().is_some()
    });
    zero(&unavailable);
    let loss_ms = loss_started.elapsed().as_millis();
    let advanced = until(&capture, |s| s.generation > initial.generation);
    zero(&advanced);
    sink.load().expect("reload owned sink");
    let recovery_started = Instant::now();
    let recovered = until(&capture, |s| {
        s.state == SpectrumState::Fresh && s.generation > initial.generation
    });
    zero(&recovered);
    assert!(capture.failure_reason().is_none());
    let recovery_ms = recovery_started.elapsed().as_millis();
    let stop_started = Instant::now();
    capture.stop().unwrap();
    let stop_ms = stop_started.elapsed().as_millis();
    assert!(stop_ms <= 500, "stop took {stop_ms} ms");
    assert_eq!(
        capture.snapshot(Instant::now()).state,
        SpectrumState::Stopped
    );
    // Expose the sink's silent monitor as a regular source for the rejection path.
    // The server picks the source's name (pipewire-pulse prefixes `output.`), so the
    // test takes the one source the module added and checks it is not a monitor.
    let source_names = || -> Vec<String> {
        pactl(&server, &["list", "short", "sources"])
            .expect("pactl")
            .lines()
            .filter_map(|line| line.split('\t').nth(1).map(str::to_owned))
            .collect()
    };
    let before = source_names();
    let input = OwnedModule::load(&[
        "load-module",
        "module-virtual-source",
        &format!("source_name={}_input", sink.name),
        &format!("master={}.monitor", sink.name),
    ])
    .expect("load virtual source");
    let deadline = Instant::now() + Duration::from_secs(5);
    let input_name = loop {
        let added: Vec<String> = source_names()
            .into_iter()
            .filter(|name| !before.contains(name))
            .collect();
        match added.as_slice() {
            [name] => break name.clone(),
            [] => {
                assert!(Instant::now() < deadline, "virtual source never appeared");
                thread::sleep(Duration::from_millis(20));
            }
            many => panic!("virtual source module added several sources: {many:?}"),
        }
    };
    let sources = pactl(&server, &["list", "sources"]).expect("pactl");
    let input_is_monitor = sources
        .split("Source #")
        .find(|block| {
            block
                .lines()
                .any(|line| line.trim() == format!("Name: {input_name}"))
        })
        .map(|block| {
            !block
                .lines()
                .any(|line| line.trim() == "Monitor of Sink: n/a")
        });
    assert_eq!(
        input_is_monitor,
        Some(false),
        "test input {input_name} must be listed as a non-monitor source"
    );
    let mut rejected = MonitorCapture::new(MonitorTarget::MonitorSource(input_name)).unwrap();
    let rejection = until(&rejected, |s| {
        s.state == SpectrumState::Unavailable && rejected.failure_reason().is_some()
    });
    zero(&rejection);
    assert!(
        rejected
            .failure_reason()
            .unwrap()
            .contains("source is not an output monitor")
    );
    rejected.stop().unwrap();
    input.unload().expect("unload virtual source");
    sink.unload().expect("unload owned sink");
    assert_eq!(
        pactl(&server, &["get-default-sink"]).expect("pactl"),
        default_sink
    );
    assert_eq!(
        pactl(&server, &["get-default-source"]).expect("pactl"),
        default_source
    );
    let artifact = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../artifacts/audio/monitor-reconnect-runtime.json");
    std::fs::create_dir_all(artifact.parent().unwrap()).unwrap();
    std::fs::write(artifact, format!("{{\"initial_generation\":{},\"recovered_generation\":{},\"loss_ms\":{loss_ms},\"recovery_ms\":{recovery_ms},\"stop_ms\":{stop_ms},\"non_monitor_input_rejected_before_capture\":true,\"defaults_unchanged\":true}}\n", initial.generation, recovered.generation)).unwrap();
}
/// Source-outputs (record streams) currently attached to `source`, by `pactl` short listing.
fn record_streams_on(source: &str) -> usize {
    let server = test_support::server().expect("the gate's Pulse server");
    let index = pactl(&server, &["list", "short", "sources"])
        .expect("pactl")
        .lines()
        .find(|line| line.split('\t').nth(1) == Some(source))
        .and_then(|line| line.split('\t').next().map(str::to_owned))
        .expect("owned monitor source listed");
    pactl(&server, &["list", "short", "source-outputs"])
        .expect("pactl")
        .lines()
        .filter(|line| line.split('\t').nth(1) == Some(index.as_str()))
        .count()
}
#[test]
#[ignore = "needs the gate's isolated Pulse server (PULSE_SERVER) for its own null sink"]
fn owned_monitor_pause_releases_stream_and_resume_returns_fresh_data() {
    let mut sink = OwnedNullSink::create(format!("wlr_audio_test_pause_{}", std::process::id()))
        .expect("create owned sink");
    let monitor = format!("{}.monitor", sink.name);
    let mut capture = MonitorCapture::new(MonitorTarget::Sink(sink.name.clone())).unwrap();
    let initial = until(&capture, |s| s.state == SpectrumState::Fresh);
    // pipewire-pulse stalls new client connections for several seconds shortly
    // after a null sink appears (observed with plain `pactl info`, independent of
    // this crate). Let it settle so the resume reconnect measures this code.
    thread::sleep(Duration::from_secs(10));
    assert_eq!(capture.snapshot(Instant::now()).state, SpectrumState::Fresh);
    assert_eq!(record_streams_on(&monitor), 1);
    capture.set_paused(true);
    let paused = until(&capture, |s| s.state == SpectrumState::Unavailable);
    zero(&paused);
    let deadline = Instant::now() + Duration::from_secs(2);
    while record_streams_on(&monitor) != 0 {
        assert!(Instant::now() < deadline, "paused capture kept its stream");
        thread::sleep(Duration::from_millis(20));
    }
    thread::sleep(Duration::from_millis(1200));
    let still = capture.snapshot(Instant::now());
    assert_eq!(still.state, SpectrumState::Unavailable);
    assert_eq!(
        still.generation, paused.generation,
        "no reconnects while paused"
    );
    let resumed_at = Instant::now();
    capture.set_paused(false);
    let resumed = until(&capture, |s| {
        s.state == SpectrumState::Fresh && s.generation > initial.generation
    });
    zero(&resumed);
    assert!(capture.failure_reason().is_none());
    let resume_ms = resumed_at.elapsed().as_millis();
    let stop_started = Instant::now();
    capture.stop().unwrap();
    let stop_ms = stop_started.elapsed().as_millis();
    assert!(stop_ms <= 500, "stop took {stop_ms} ms");
    sink.unload().expect("unload owned sink");
    eprintln!("pause/resume runtime: resume_to_fresh_ms={resume_ms} stop_ms={stop_ms}");
}
